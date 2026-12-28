import sqlite3
import unittest

from mass_loss_detector import Death, Decision, Lead
from mass_loss_monitor import Monitor


class MonitorTests(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.monitor = Monitor(self.db)
        self.ids = frozenset(f"pij-test-{n}" for n in range(20))
        self.leads = (Lead("pij-test-0", "project", "copilot", "resume", "model"),)

    def tearDown(self):
        self.db.close()

    def check(self, now, **changes):
        sample = dict(now_ms=now, alive=self.ids, absent={}, deaths=(),
                      leads=self.leads, complete=True)
        sample.update(changes)
        return self.monitor.check(**sample)

    def test_loss_persists_one_alert_key_after_restarting_monitor(self):
        self.assertEqual(self.check(1000), Decision.CLEAR)
        events = tuple(Death(f"pij-test-{i}", 2000, "observed-dead") for i in range(10))
        self.assertEqual(self.check(3000, deaths=events), Decision.MASS_LOSS)
        self.monitor = Monitor(self.db)
        self.assertEqual(self.check(4000, deaths=events), Decision.MASS_LOSS)
        self.assertEqual(
            self.db.execute("SELECT COUNT(DISTINCT incident) FROM mass_loss_alerts").fetchone()[0], 1
        )

    def test_initial_unknown_queues_alert_then_can_bootstrap(self):
        self.assertEqual(self.check(1000, complete=False), Decision.UNCERTAIN)
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM mass_loss_alerts").fetchone()[0], 2)
        self.assertEqual(self.check(2000), Decision.CLEAR)

    def test_incident_and_alert_rollback_together_on_queue_failure(self):
        self.db.execute(
            "CREATE TRIGGER fail_alert BEFORE INSERT ON mass_loss_alerts "
            "BEGIN SELECT RAISE(ABORT, 'queue failure'); END"
        )
        with self.assertRaises(sqlite3.IntegrityError):
            self.check(1000, complete=False)
        self.assertIsNone(self.monitor._load())

    def test_planned_hold_suppresses_events_in_its_window(self):
        self.assertEqual(self.check(1000), Decision.CLEAR)
        self.assertEqual(self.check(2000, hold_until_ms=5000), Decision.HOLD)
        events = tuple(Death(f"pij-test-{i}", 3000, "observed-dead") for i in range(10))
        self.assertEqual(self.check(6000, deaths=events), Decision.CLEAR)
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM mass_loss_alerts").fetchone()[0], 0)

    def test_a_transient_missing_process_does_not_count(self):
        self.assertEqual(self.check(1000), Decision.CLEAR)
        absent = {f"pij-test-{i}": (i + 1, i + 10, f"%{i}") for i in range(10)}
        self.assertEqual(self.check(2000, absent=absent), Decision.CLEAR)
        self.assertEqual(self.check(3000, absent={}), Decision.CLEAR)
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM mass_loss_alerts").fetchone()[0], 0)

    def test_new_incident_after_resolution_has_new_key_and_prior_outcome(self):
        self.assertEqual(self.check(1000), Decision.CLEAR)
        first = tuple(Death(f"pij-test-{i}", 2000, "observed-dead") for i in range(10))
        self.assertEqual(self.check(3000, deaths=first), Decision.MASS_LOSS)
        self.assertEqual(self.check(400_000), Decision.CLEAR)
        second = tuple(Death(f"pij-test-{i}", 401_000, "observed-dead") for i in range(10))
        self.assertEqual(self.check(402_000, deaths=second), Decision.MASS_LOSS)
        self.assertEqual(
            self.db.execute("SELECT COUNT(DISTINCT incident) FROM mass_loss_alerts").fetchone()[0], 2
        )
        self.assertEqual(
            self.db.execute("SELECT COUNT(*) FROM mass_loss_alerts WHERE stage='outcome'").fetchone()[0], 2
        )
