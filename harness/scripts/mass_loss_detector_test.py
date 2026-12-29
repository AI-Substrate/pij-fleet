import unittest

from mass_loss_detector import (
    AbsenceObservation,
    Death,
    Decision,
    Detection,
    Lead,
    confirmed_absences,
    detect,
    notify,
    refresh_leads,
)


class DetectorTests(unittest.TestCase):
    def run_detection(self, seconds, baseline_size, **kwargs):
        deaths = tuple(
            Death(f"seat-{index}", 1_000_000 + second * 1000, "observed-dead")
            for index, second in enumerate(seconds)
        )
        return detect(
            now_ms=1_030_000,
            baseline=frozenset(f"seat-{index}" for index in range(baseline_size)),
            deaths=deaths,
            evidence_complete=True,
            **kwargs,
        )

    def test_december_26_observed_timestamps(self):
        seconds = [0] * 4 + [2] * 23 + [3] + [4] * 13 + [5] + [18] * 7 + [20] * 4
        result = self.run_detection(seconds, 100)
        self.assertEqual(result.decision, Decision.MASS_LOSS)
        self.assertEqual(len(result.seats), 53)

    def test_december_28_observed_timestamps(self):
        result = self.run_detection([0] * 29 + [5] * 16, 100)
        self.assertEqual(result.decision, Decision.MASS_LOSS)
        self.assertEqual(len(result.seats), 45)

    def test_percentage_requires_five_and_twenty_percent(self):
        self.assertEqual(self.run_detection([0] * 4, 10).decision, Decision.CLEAR)
        self.assertEqual(self.run_detection([0] * 5, 25).decision, Decision.MASS_LOSS)
        self.assertEqual(self.run_detection([0] * 5, 26).decision, Decision.CLEAR)

    def test_burst_between_checks_is_not_lost_at_window_boundary(self):
        events = tuple(Death(f"seat-{i}", 1_000 + i * 5_000, "observed-dead") for i in range(10))
        result = detect(now_ms=110_000, baseline=frozenset(f"seat-{i}" for i in range(100)),
                        deaths=events, evidence_complete=True)
        self.assertEqual(result.decision, Decision.MASS_LOSS)

    def test_explicit_close_and_duplicate_events_do_not_count(self):
        events = tuple(Death("seat-0", 1_000, "observed-dead") for _ in range(10))
        events += tuple(Death(f"seat-{i}", 1_000, "owner-close") for i in range(1, 10))
        result = detect(
            now_ms=2_000,
            baseline=frozenset(f"seat-{i}" for i in range(10)),
            deaths=events,
            evidence_complete=True,
        )
        self.assertEqual(result.decision, Decision.CLEAR)

    def test_unknown_alerts_and_active_hold_suppresses(self):
        args = dict(now_ms=2_000, baseline=None, deaths=(), evidence_complete=False)
        result = detect(**args)
        self.assertEqual(result.decision, Decision.UNCERTAIN)
        self.assertTrue(result.alert)
        self.assertEqual(detect(**args, hold_until_ms=2_001).decision, Decision.HOLD)
        self.assertEqual(detect(**args, hold_until_ms=2_000).decision, Decision.UNCERTAIN)

    def test_quiet_period_replays_retirements_and_owner_close(self):
        events = tuple(
            Death(f"seat-{index}", 1_000_000 + second * 1000, reason)
            for index, (second, reason) in enumerate(
                [(0, "revive-observed-dead"), (3, "revive-observed-dead"),
                 (7, "revive-observed-dead"), (10, "revive-observed-dead"),
                 (13, "revive-observed-dead"), (12_002, "owner-close")]
            )
        )
        baseline = frozenset(f"seat-{index}" for index in range(10))
        for event in events:
            self.assertEqual(
                detect(now_ms=event.at_ms, baseline=baseline, deaths=tuple(
                    item for item in events if item.at_ms <= event.at_ms
                ), evidence_complete=True).decision,
                Decision.CLEAR,
            )

    def test_last_good_leads_not_shrunk_without_intent(self):
        lead = Lead("seat-1", "project", "copilot", "session", "model")
        other = Lead("seat-2", "other", "copilot", "session", "model")
        snapshot = refresh_leads(None, (lead, other), now_ms=1, evidence_complete=True)
        with self.assertRaises(ValueError):
            refresh_leads(snapshot, (lead,), now_ms=2, evidence_complete=True)
        with self.assertRaises(ValueError):
            refresh_leads(snapshot, (lead, other), now_ms=2, evidence_complete=False)
        after = refresh_leads(snapshot, (lead,), now_ms=2, evidence_complete=True,
                              intentionally_retired=frozenset({"seat-2"}))
        self.assertEqual(after.leads, (lead,))

    def test_dry_run_never_notifies(self):
        class FakeNotifier:
            def __init__(self):
                self.messages = []

            def send(self, detection):
                self.messages.append(detection)

        notifier = FakeNotifier()
        alert = Detection(Decision.MASS_LOSS, ("seat-1",), True)
        notify(alert, notifier, dry_run=True)
        self.assertEqual(notifier.messages, [])
        notify(alert, notifier, dry_run=False)
        self.assertEqual(notifier.messages, [alert])

    def test_absence_requires_two_ordered_complete_observations(self):
        first = AbsenceObservation(1000, {"seat-1": (1, 11, "%1"), "seat-2": (2, 22, "%2")}, True)
        second = AbsenceObservation(2000, {"seat-2": (2, 22, "%2")}, True)
        self.assertEqual(confirmed_absences(first, second), (Death("seat-2", 2000, "observed-dead"),))
        with self.assertRaises(ValueError):
            confirmed_absences(first, AbsenceObservation(1000, {}, True))
        with self.assertRaises(ValueError):
            confirmed_absences(first, AbsenceObservation(2000, {}, False))
        changed = AbsenceObservation(2000, {"seat-2": (2, 23, "%2")}, True)
        self.assertEqual(confirmed_absences(first, changed), ())


if __name__ == "__main__":
    unittest.main()
