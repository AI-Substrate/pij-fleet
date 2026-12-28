import sqlite3
import unittest

from mass_loss_outbox import Alert, Outbox, Rejected, RetryAfter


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


if __name__ == "__main__":
    unittest.main()
