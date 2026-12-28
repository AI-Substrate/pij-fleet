import json
import datetime
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from types import SimpleNamespace

from mass_loss_io import write_heartbeat
from mass_loss_monitor import Monitor
from mass_loss_observer import Observation, observe
from mass_loss_outbox import TEST_TEXT
from mass_loss_runner import run_pass
from mass_loss_transports import Outpost, Telegram
from mass_loss_transports_test import Response

START = int(datetime.datetime(2026, 12, 28, 1, tzinfo=datetime.timezone.utc)
            .astimezone().strftime("%Y%m%d%H%M%S"))


class EndToEndTests(unittest.TestCase):
    def test_test_alert_uses_real_queue_and_adapters_with_fake_http(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "mass-loss").mkdir()
            header = root / "header"
            header.write_text("X-Fake: test")
            credentials = root / "credentials"
            credentials.write_text("TELEGRAM_BOT_TOKEN=fake\nTELEGRAM_CHAT_ID=123\n")
            calls = []

            def http(request, timeout):
                body = json.loads(request.data)
                calls.append((request.full_url, body))
                if "telegram" in request.full_url:
                    return Response(200, {"ok": True, "result": {"message_id": 42}})
                return Response(201, {"ok": True, "data": {"id": body["key"]}})

            with closing(sqlite3.connect(root / "watcher.sqlite")) as db:
                monitor = Monitor(db)
                self.assertTrue(monitor.outbox.enqueue_test(1000))
                transports = {"outpost": Outpost(header, http), "telegram": Telegram(credentials, http)}
                run_pass(
                    monitor=monitor,
                    observer=lambda: Observation(frozenset({"pij-test-0"}), {}, (), (), True),
                    health=lambda: True, hold=lambda _: (None, False),
                    heartbeat=lambda boot, at, result: write_heartbeat(
                        root, boot, at, result, monitor.outbox.test_status()
                    ),
                    transports=transports, now_ms=2000, boot_id="123", dry_run=False,
                )
                self.assertEqual(len(calls), 2)
                self.assertTrue(all(body["text"] == TEST_TEXT for _, body in calls))
                self.assertEqual(next(body["title"] for url, body in calls if "telegram" not in url),
                                 "TEST fleet watcher")
                self.assertEqual(json.loads((root / "mass-loss/heartbeat.json").read_text())
                                 ["test_alert"]["channels"],
                                 {"outpost": "accepted", "telegram": "accepted"})

    def test_loss_observed_from_fake_store_to_both_fake_http_channels(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "mass-loss").mkdir()
            source = root / "source.sqlite"
            with closing(sqlite3.connect(source)) as db, db:
                db.executescript("""
                    CREATE TABLE seats (id, harness, pane, pid, proc_start, harness_session, model, tombstoned_at);
                    CREATE TABLE projects (slug, prime_id);
                    CREATE TABLE spine_events (seq,seat,at,kind,payload);
                    INSERT INTO projects VALUES ('project','pij-test-99');
                """)
                db.executemany(
                    "INSERT INTO seats VALUES (?,?,?,?,?,?,?,NULL)",
                    [(f"pij-test-{i}", "copilot", f"%{i}", 1000+i,
                      START, "resume", "model") for i in range(100)],
                )
            header = root / "header"
            header.write_text("X-Fake: test")
            credentials = root / "credentials"
            credentials.write_text("TELEGRAM_BOT_TOKEN=fake\nTELEGRAM_CHAT_ID=123\n")
            calls = []
            gone = set()

            def http(request, timeout):
                body = json.loads(request.data)
                calls.append((request.full_url, body))
                if "telegram" in request.full_url:
                    return Response(200, {"ok": True, "result": {"message_id": 42}})
                return Response(201, {"ok": True, "data": {"id": body["key"]}})

            def system(args, **kwargs):
                if args[0] == "/bin/ps":
                    lines = ["1 0 Mon Dec 28 00:00:00 2026"]
                    lines += [f"{1000+i} 1 Mon Dec 28 01:00:00 2026" for i in range(100) if i not in gone]
                    return SimpleNamespace(stdout="\n".join(lines))
                return SimpleNamespace(stdout="\n".join(f"%{i} {1000+i}" for i in range(100) if i not in gone))

            with closing(sqlite3.connect(root / "watcher.sqlite")) as db:
                monitor = Monitor(db)
                transports = {"outpost": Outpost(header, http), "telegram": Telegram(credentials, http)}

                def check(at):
                    return run_pass(
                        monitor=monitor, observer=lambda: observe(source, "/fake/tmux", at, system),
                        health=lambda: True, hold=lambda _: (None, False),
                        heartbeat=lambda boot, now, result: write_heartbeat(root, boot, now, result),
                        transports=transports, now_ms=at, boot_id="123", dry_run=False,
                    )

                self.assertEqual(check(1000), "ok")
                with closing(sqlite3.connect(source)) as data, data:
                    data.executemany("UPDATE seats SET tombstoned_at=2000 WHERE id=?",
                                     [(f"pij-test-{i}",) for i in range(53)])
                    data.executemany(
                        "INSERT INTO spine_events VALUES (?,?,?,?,?)",
                        [(i, f"pij-test-{i}", 2000, "seat.tombstone", '{"reason":"observed-dead"}')
                         for i in range(53)],
                    )
                gone.update(range(53))
                self.assertEqual(check(3000), "ok")
                self.assertEqual(len(calls), 2)
                self.assertTrue(any("53 seats" in body["text"] for _, body in calls))
                self.assertEqual(json.loads((root / "mass-loss/heartbeat.json").read_text())["result"], "ok")
