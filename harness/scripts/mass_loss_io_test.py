import json
import os
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

from mass_loss_io import read_deaths, write_heartbeat


class IoTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        (self.root / "mass-loss").mkdir()
        self.database = self.root / "fake.sqlite"
        with closing(sqlite3.connect(self.database)) as db, db:
            db.execute("CREATE TABLE spine_events (seq INTEGER, seat TEXT, at INTEGER, kind TEXT, payload TEXT)")

    def tearDown(self):
        self.temporary.cleanup()

    def test_read_only_window_and_malformed_evidence(self):
        with closing(sqlite3.connect(self.database)) as db, db:
            db.executemany(
                "INSERT INTO spine_events VALUES (?, ?, ?, ?, ?)",
                [(1, "seat-1", 100, "seat.tombstone", '{"reason":"observed-dead"}'),
                 (2, "seat-2", 101, "seat.tombstone", '{"reason":"owner-close"}')],
            )
        events = read_deaths(self.database, 100, 101)
        self.assertEqual([(event.seat, event.reason) for event in events], [("seat-2", "owner-close")])
        with closing(sqlite3.connect(self.database)) as db, db:
            db.execute("INSERT INTO spine_events VALUES (3, 'seat-3', 102, 'seat.tombstone', '{')")
        with self.assertRaises(ValueError):
            read_deaths(self.database, 100, 102)

    def test_missing_database_does_not_create_it(self):
        path = self.root / "missing.sqlite"
        with self.assertRaises(sqlite3.OperationalError):
            read_deaths(path, 0, 100)
        self.assertFalse(path.exists())

    def test_heartbeat_private_and_replaced(self):
        write_heartbeat(self.root, "boot-1", 1000, "ok")
        path = self.root / "mass-loss" / "heartbeat.json"
        self.assertEqual(os.stat(path).st_mode & 0o777, 0o600)
        self.assertEqual(json.loads(path.read_text())["result"], "ok")
        write_heartbeat(self.root, "boot-1", 2000, "error")
        self.assertEqual(json.loads(path.read_text())["checked_at_ms"], 2000)
        with self.assertRaises(ValueError):
            write_heartbeat(self.root, "boot-1", 3000, "success")
