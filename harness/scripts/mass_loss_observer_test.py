import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from types import SimpleNamespace

from mass_loss_observer import observe


class ObserverTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.db = Path(self.tmp.name) / "pij.sqlite"
        with closing(sqlite3.connect(self.db)) as db, db:
            db.executescript("""
                CREATE TABLE seats (id, harness, pane, pid, proc_start, harness_session, model, tombstoned_at);
                CREATE TABLE projects (slug, prime_id);
                CREATE TABLE spine_events (seq,seat,at,kind,payload);
                INSERT INTO seats VALUES ('pij-test-seat','copilot','%1',11,20261228010000,'session','model',NULL);
                INSERT INTO projects VALUES ('project','pij-test-seat');
            """)

    def tearDown(self):
        self.tmp.cleanup()

    @staticmethod
    def runner(args, **kwargs):
        if args[0] == "/bin/ps":
            return SimpleNamespace(stdout="10 1 Mon Dec 28 00:59:59 2026\n11 10 Mon Dec 28 01:00:00 2026\n")
        return SimpleNamespace(stdout="%1 10\n")

    def test_reads_process_and_pane_once_for_all_seats(self):
        calls = []

        def runner(args, **kwargs):
            calls.append(args)
            return self.runner(args, **kwargs)

        observed = observe(self.db, "/fake/tmux", 1000, runner)
        self.assertEqual(len(calls), 2)
        self.assertEqual(observed.alive, frozenset({"pij-test-seat"}))
        self.assertTrue(observed.complete)
        self.assertEqual(observed.leads[0].seat, "pij-test-seat")

    def test_process_missing_with_pane_is_individual_absence(self):
        def runner(args, **kwargs):
            if args[0] == "/bin/ps":
                return SimpleNamespace(stdout="10 1 Mon Dec 28 00:59:59 2026\n")
            return SimpleNamespace(stdout="%1 10\n")

        observed = observe(self.db, "/fake/tmux", 1000, runner)
        self.assertTrue(observed.complete)
        self.assertEqual(observed.absent["pij-test-seat"], (11, 20261228010000, "%1"))

    def test_process_and_pane_both_absent(self):
        def runner(args, **kwargs):
            if args[0] == "/bin/ps":
                return SimpleNamespace(stdout="10 1 Mon Dec 28 00:59:59 2026\n")
            return SimpleNamespace(stdout="")

        observed = observe(self.db, "/fake/tmux", 1000, runner)
        self.assertEqual(observed.absent["pij-test-seat"], (11, 20261228010000, "%1"))

    def test_bound_paneless_seat_is_live_not_permanent_unknown(self):
        with closing(sqlite3.connect(self.db)) as db, db:
            db.execute("UPDATE seats SET pane=NULL")
        observed = observe(self.db, "/fake/tmux", 1000, self.runner)
        self.assertTrue(observed.complete)
        self.assertIn("pij-test-seat", observed.alive)
