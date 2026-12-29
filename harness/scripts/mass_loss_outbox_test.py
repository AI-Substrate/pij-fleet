import sqlite3
import threading
import unittest

from mass_loss_outbox import Alert, Outbox, Rejected, RetryAfter, TEST_INCIDENT, TEST_TEXT


class FakeTransport:
    def __init__(self, fail=False):
        self.fail = fail
        self.sent = []

    def send(self, alert, *, repeat):
        self.sent.append((alert, repeat))
        if self.fail:
            raise OSError("offline")
        return "receipt"


class OutboxTests(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.outbox = Outbox(self.db)
        self.alert = Alert("incident-1", "detected", ("pij-test-seat",))

    def tearDown(self):
        self.db.close()

    def test_channels_retry_independently_and_persist_receipts(self):
        self.outbox.enqueue(self.alert)
        self.outbox.enqueue(self.alert)
        outpost, telegram = FakeTransport(True), FakeTransport()
        channels = {"outpost": outpost, "telegram": telegram}
        self.outbox.flush(1000, channels, dry_run=True)
        self.assertEqual((outpost.sent, telegram.sent), ([], []))
        self.outbox.flush(1000, channels, dry_run=False)
        rows = self.db.execute(
            "SELECT channel, state, receipt FROM mass_loss_alerts ORDER BY channel"
        ).fetchall()
        self.assertEqual(rows, [("outpost", "pending", None), ("telegram", "accepted", "receipt")])
        outpost.fail = False
        self.outbox.flush(60_999, channels, dry_run=False)
        self.assertEqual(len(outpost.sent), 1)
        self.outbox.flush(61_000, channels, dry_run=False)
        self.assertEqual((len(outpost.sent), len(telegram.sent)), (2, 1))
        self.assertEqual(outpost.sent[-1], (self.alert, True))
        self.assertIn("repeat Fleet incident-1", self.alert.text(repeat=True))

    def test_cannot_reuse_key_with_different_content(self):
        self.outbox.enqueue(self.alert)
        with self.assertRaises(ValueError):
            self.outbox.enqueue(Alert("incident-1", "detected", ("pij-other-seat",)))
        self.outbox.enqueue(Alert("incident-1", "outcome", ()))

    def test_seat_text_is_restricted(self):
        with self.assertRaises(ValueError):
            Alert("incident-1", "detected", ("pij-a\nsecret",))

    def test_failed_channels_keep_slow_retry_after_two_hours(self):
        self.outbox.enqueue(self.alert, now_ms=0)
        outpost, telegram = FakeTransport(True), FakeTransport(True)
        channels = {"outpost": outpost, "telegram": telegram}
        for at in (0, 60_000, 240_000, 600_000):
            self.outbox.flush(at, channels, dry_run=False)
        self.assertEqual(len(telegram.sent), 4)
        self.assertFalse(telegram.sent[0][1])
        self.assertTrue(all(repeat for _, repeat in telegram.sent[1:]))
        self.assertEqual(
            self.db.execute("SELECT state FROM mass_loss_alerts ORDER BY channel").fetchall(),
            [("pending",), ("pending",)],
        )
        self.outbox.flush(7_200_000, channels, dry_run=False)
        self.assertEqual(
            self.db.execute("SELECT state FROM mass_loss_alerts ORDER BY channel").fetchall(),
            [("pending",), ("pending",)],
        )
        self.assertEqual(self.db.execute(
            "SELECT DISTINCT next_attempt_ms FROM mass_loss_alerts"
        ).fetchall(), [(9_000_000,)])
        self.outbox.flush(86_400_000, channels, dry_run=False)
        self.assertEqual(self.db.execute(
            "SELECT DISTINCT state FROM mass_loss_alerts"
        ).fetchall(), [("pending",)])

    def test_definite_rejection_does_not_retry_and_retry_after_is_honoured(self):
        class FakeError:
            def __init__(self, error):
                self.error = error

            def send(self, alert, *, repeat):
                raise self.error

        self.outbox.enqueue(self.alert)
        self.outbox.flush(
            1000, {"outpost": FakeError(Rejected()), "telegram": FakeError(RetryAfter(500_000))},
            dry_run=False,
        )
        rows = self.db.execute(
            "SELECT channel,state,next_attempt_ms FROM mass_loss_alerts ORDER BY channel"
        ).fetchall()
        self.assertEqual(rows, [("outpost", "rejected", 1000), ("telegram", "pending", 501_000)])

    def test_test_request_is_rate_limited_and_does_not_touch_loss_state(self):
        self.db.execute("CREATE TABLE mass_loss_state (body TEXT)")
        self.db.execute("INSERT INTO mass_loss_state VALUES ('baseline-and-brake')")
        self.db.commit()
        self.assertTrue(self.outbox.enqueue_test(1000))
        self.assertFalse(Outbox(self.db).enqueue_test(3_600_999))
        self.assertEqual(self.db.execute("SELECT body FROM mass_loss_state").fetchone()[0], "baseline-and-brake")
        channels = {"outpost": FakeTransport(), "telegram": FakeTransport()}
        self.outbox.flush(1000, channels, dry_run=False)
        alert = channels["outpost"].sent[0][0]
        self.assertEqual((alert.incident, alert.stage, alert.text(repeat=False)),
                         (TEST_INCIDENT, "test", TEST_TEXT))
        self.assertEqual(self.outbox.test_status(), {
            "requested_at_ms": 1000, "channels": {"outpost": "accepted", "telegram": "accepted"}
        })
        self.assertTrue(self.outbox.enqueue_test(3_601_000))

    def test_test_alert_never_retries_and_records_each_channel(self):
        self.assertTrue(self.outbox.enqueue_test(1000))
        outpost, telegram = FakeTransport(True), FakeTransport()
        channels = {"outpost": outpost, "telegram": telegram}
        self.outbox.flush(1000, channels, dry_run=False)
        self.outbox.flush(500_000, channels, dry_run=False)
        self.assertEqual((len(outpost.sent), len(telegram.sent)), (1, 1))
        self.assertEqual(self.outbox.test_status()["channels"],
                         {"outpost": "exhausted", "telegram": "accepted"})

    def test_interrupted_test_delivery_is_not_sent_a_second_time(self):
        self.assertTrue(self.outbox.enqueue_test(1000))
        self.db.execute("UPDATE mass_loss_alerts SET state='inflight' WHERE stage='test'")
        self.db.commit()
        channels = {"outpost": FakeTransport(), "telegram": FakeTransport()}
        self.outbox.flush(2000, channels, dry_run=False)
        self.assertEqual((channels["outpost"].sent, channels["telegram"].sent), ([], []))
        self.assertEqual(self.outbox.test_status()["channels"],
                         {"outpost": "inflight", "telegram": "inflight"})
        self.assertFalse(self.outbox.enqueue_test(2000))
        self.assertTrue(self.outbox.enqueue_test(3_601_000))

    def test_real_alerts_enter_both_workers_before_test_alerts(self):
        self.assertTrue(self.outbox.enqueue_test(1000))
        self.outbox.enqueue(self.alert, now_ms=1000)
        barrier = threading.Barrier(2)
        order = []

        class Transport:
            def send(self, alert, *, repeat):
                order.append(alert.stage)
                if alert.stage != "test":
                    barrier.wait(timeout=2)
                return "receipt"

        self.outbox.flush(1000, {"outpost": Transport(), "telegram": Transport()}, dry_run=False)
        self.assertEqual(order[:2], ["detected", "detected"])
        self.assertEqual(order.count("test"), 2)

    def test_restart_loss_text_describes_unconfirmed_seats(self):
        text = Alert("incident-2", "detected", ("pij-test-seat",), after_restart=True).text(repeat=False)
        self.assertIn("not confirmed back", text)


if __name__ == "__main__":
    unittest.main()
