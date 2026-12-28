import sqlite3
import json
import runpy
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path

from mass_loss_detector import Death, Lead
from mass_loss_control import handle_test, open_control, submit_test
from mass_loss_io import write_heartbeat
from mass_loss_monitor import Monitor
from mass_loss_observer import Observation
from mass_loss_runner import run_pass
from mass_loss_watch import _boot_ids, _hold
from types import SimpleNamespace
from unittest.mock import patch


class FakeTransport:
    def __init__(self):
        self.sent = []

    def send(self, alert, *, repeat):
        self.sent.append((alert, repeat))
        return "accepted-1"


class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.monitor = Monitor(self.db)
        self.ids = frozenset(f"pij-test-{n}" for n in range(100))
        self.leads = (Lead("pij-test-0", "project", "copilot", "resume", "model"),)
        self.channels = {"outpost": FakeTransport(), "telegram": FakeTransport()}
        self.beats = []

    def tearDown(self):
        self.db.close()

    def run_sample(self, at, sample, dry_run=False, health=lambda: True, hold=lambda _: (None, False)):
        return run_pass(
            monitor=self.monitor, observer=lambda: sample, health=health, hold=hold,
            heartbeat=lambda *args: self.beats.append(args), transports=self.channels,
            now_ms=at, boot_id="123", dry_run=dry_run,
        )

    def test_loss_runs_end_to_end_and_both_channels_accept(self):
        self.run_sample(1000, Observation(self.ids, {}, (), self.leads, True))
        deaths = tuple(Death(f"pij-test-{i}", 2000, "observed-dead") for i in range(53))
        self.run_sample(3000, Observation(self.ids, {}, deaths, self.leads, True))
        self.assertEqual(len(self.channels["outpost"].sent), 1)
        self.assertEqual(len(self.channels["telegram"].sent), 1)
        self.assertEqual(self.channels["outpost"].sent[0][0], self.channels["telegram"].sent[0][0])
        self.assertEqual(len(self.channels["telegram"].sent[0][0].seats), 53)
        self.assertEqual(self.beats[-1], ("123", 3000, "ok"))

    def test_dry_run_never_sends_and_failed_observation_alerts(self):
        sample = Observation(frozenset(), {}, (), (), False)
        self.assertEqual(self.run_sample(1000, sample, dry_run=True), "degraded")
        self.assertEqual(self.channels["telegram"].sent, [])
        self.assertEqual(self.run_sample(2000, sample), "degraded")
        self.assertEqual(len(self.channels["telegram"].sent), 1)

    def test_healthy_dry_run_does_not_claim_alerting_is_healthy(self):
        sample = Observation(self.ids, {}, (), self.leads, True)
        self.assertEqual(self.run_sample(1000, sample, dry_run=True), "degraded")
        self.assertEqual(self.beats[-1], ("123", 1000, "degraded"))
        self.assertEqual(self.channels["telegram"].sent, [])

    def test_daemon_down_alerts_after_three_minutes(self):
        sample = Observation(self.ids, {}, (), self.leads, True)
        self.assertEqual(self.run_sample(1000, sample, health=lambda: False), "degraded")
        self.run_sample(61_000, sample, health=lambda: False)
        self.assertEqual(self.channels["telegram"].sent, [])
        self.run_sample(181_000, sample, health=lambda: False)
        self.assertEqual(self.channels["telegram"].sent[0][0].stage, "uncertain")

    def test_separate_daemon_outages_alert_again_after_recovery(self):
        sample = Observation(self.ids, {}, (), self.leads, True)
        self.run_sample(1000, sample, health=lambda: False)
        self.run_sample(61_000, sample, health=lambda: False)
        self.run_sample(181_000, sample, health=lambda: False)
        self.run_sample(182_000, sample)
        self.run_sample(183_000, sample, health=lambda: False)
        self.run_sample(243_000, sample, health=lambda: False)
        self.run_sample(363_000, sample, health=lambda: False)
        alerts = [alert for alert, _ in self.channels["telegram"].sent]
        self.assertEqual([alert.stage for alert in alerts], ["uncertain", "outcome", "uncertain"])
        self.assertNotEqual(alerts[0].incident, alerts[2].incident)

    def test_valid_hold_suppresses_mass_alert(self):
        sample = Observation(self.ids, {}, (), self.leads, True)
        self.run_sample(1000, sample)
        events = tuple(Death(f"pij-test-{i}", 2000, "observed-dead") for i in range(10))
        self.run_sample(3000, Observation(self.ids, {}, events, self.leads, True),
                        hold=lambda _: (5000, False, 1000))
        self.assertEqual(self.channels["outpost"].sent, [])

    def test_hold_requires_complete_desk_marker(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            marker = root / "restart.hold"
            marker.write_text(json.dumps({"expires_at": 10}))
            self.assertEqual(_hold(root, 1000), (None, True))
            marker.write_text(json.dumps({"owner_pid": 42, "created_at": 1, "expires_at": 10}))
            self.assertEqual(_hold(root, 2000), (10_000, False, 1000))
            self.assertEqual(_hold(root, 10_000), (None, True))

    def test_boot_ids_keep_heartbeat_time_and_reboot_uuid_separate(self):
        result = SimpleNamespace(stdout="{ sec = 1234, usec = 0 }\nABCDEF01-1234-5678-90AB-CDEF01234567\n")
        with patch("mass_loss_watch.subprocess.run", return_value=result) as probe:
            self.assertEqual(_boot_ids(), ("1234", "abcdef01-1234-5678-90ab-cdef01234567"))
        self.assertEqual(len(probe.call_args.args[0]), 4)

    def test_control_rejects_dry_run_and_queues_only_in_alert_mode(self):
        class FakeOutbox:
            def __init__(self):
                self.times = []

            def enqueue_test(self, now):
                self.times.append(now)
                return True

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "control.sock"
            server = open_control(path)
            box = FakeOutbox()
            try:
                for dry in (True, False):
                    thread = threading.Thread(target=lambda: (
                        server.setblocking(True), handle_test(server, box, dry, 1234)
                    ))
                    thread.start()
                    if dry:
                        with self.assertRaisesRegex(ValueError, "dry-run"):
                            submit_test(path)
                    else:
                        self.assertEqual(submit_test(path), "queued")
                    thread.join(timeout=2)
                    self.assertFalse(thread.is_alive())
                self.assertEqual(box.times, [1234])
            finally:
                server.close()
            with self.assertRaises(OSError):
                submit_test(path)

    def test_running_control_queues_to_real_outbox_only(self):
        db = sqlite3.connect(":memory:", check_same_thread=False)
        monitor = Monitor(db)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "control.sock"
            server = open_control(path)
            server.setblocking(True)
            thread = threading.Thread(target=handle_test, args=(server, monitor.outbox, False, 1234))
            try:
                thread.start()
                self.assertEqual(submit_test(path), "queued")
                thread.join(timeout=2)
                self.assertFalse(thread.is_alive())
                self.assertEqual(monitor.outbox.test_status(), {
                    "requested_at_ms": 1234,
                    "channels": {"outpost": "pending", "telegram": "pending"},
                })
                self.assertIsNone(monitor._load())
                self.assertEqual(self.channels["outpost"].sent, [])
                self.assertEqual(self.channels["telegram"].sent, [])
            finally:
                server.close()
                db.close()

    def test_heartbeat_records_each_test_channel_after_flush(self):
        sample = Observation(self.ids, {}, (), self.leads, True)
        self.assertTrue(self.monitor.outbox.enqueue_test(1000))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "mass-loss").mkdir()
            run_pass(
                monitor=self.monitor, observer=lambda: sample, health=lambda: True,
                hold=lambda _: (None, False),
                heartbeat=lambda boot, at, result: write_heartbeat(
                    root, boot, at, result, self.monitor.outbox.test_status()
                ),
                transports=self.channels, now_ms=2000, boot_id="123", dry_run=False,
            )
            heartbeat = json.loads((root / "mass-loss/heartbeat.json").read_text())
            self.assertEqual(heartbeat["test_alert"]["channels"],
                             {"outpost": "accepted", "telegram": "accepted"})
            self.assertEqual(heartbeat["test_alert"]["requested_at_ms"], 1000)

    def test_old_python_refuses_before_importing_watcher_modules(self):
        path = Path(__file__).with_name("mass_loss_watch.py")
        stderr = StringIO()
        with patch.object(sys, "version_info", (3, 9, 6)), redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as result:
                runpy.run_path(str(path))
        self.assertEqual(str(result.exception), "fleet watcher requires Python 3.10 or newer")

    def test_test_command_refusals_do_not_claim_the_watcher_stopped(self):
        from mass_loss_watch import main

        cases = (
            (ValueError("test alerts are refused in dry-run"), "test alerts are refused in dry-run"),
            (ValueError("test alert rate limited"), "test alert rate limited"),
            (OSError("missing"), "no running watcher to ask"),
            (TimeoutError("timeout"), "may still be queued"),
        )
        for error, expected in cases:
            with self.subTest(error=error), patch.object(sys, "argv", ["watcher", "--test-alert"]):
                with patch("mass_loss_watch.submit_test", side_effect=error):
                    with self.assertRaises(SystemExit) as result:
                        main()
                self.assertIn(expected, str(result.exception))
                self.assertNotIn("watcher stopped", str(result.exception))

    def test_failed_tests_stay_red_until_a_later_test_is_accepted(self):
        class Offline:
            def send(self, alert, *, repeat):
                raise OSError("offline")

        sample = Observation(self.ids, {}, (), self.leads, True)
        self.channels = {"outpost": Offline(), "telegram": Offline()}
        self.assertTrue(self.monitor.outbox.enqueue_test(1000))
        self.assertEqual(self.run_sample(1000, sample), "degraded")
        self.assertEqual(self.run_sample(7_201_000, sample), "error")
        self.assertTrue(self.monitor.outbox.enqueue_test(7_202_000))
        self.assertEqual(self.run_sample(7_202_000, sample), "error")
        self.assertTrue(self.monitor.outbox.enqueue_test(10_802_000))
        self.channels = {"outpost": FakeTransport(), "telegram": Offline()}
        self.assertEqual(self.run_sample(10_802_000, sample), "degraded")
        self.assertIsNone(self.db.execute("SELECT since_ms FROM mass_loss_test_unconfirmed").fetchone())
