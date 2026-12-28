"""Regression scenarios from the first independent watcher review."""

import contextlib
import datetime
import io
import inspect
import json
import sqlite3
import tempfile
import unittest
import urllib.error
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from mass_loss_monitor import Monitor
from mass_loss_observer import observe
from mass_loss_outbox import Alert, Outbox
from mass_loss_runner import run_pass
from mass_loss_transports import Outpost, Telegram

START = int(datetime.datetime(2026, 12, 28, 1, tzinfo=datetime.timezone.utc)
            .astimezone().strftime("%Y%m%d%H%M%S"))


class Transport:
    def __init__(self, fail=False):
        self.fail = fail
        self.sent = []

    def send(self, alert, *, repeat):
        self.sent.append(alert)
        if self.fail:
            raise OSError("offline")
        return "receipt"


class World:
    def __init__(self, count=100, primes=(0,)):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = Path(self.tmp.name) / "registry.sqlite"
        self.registry = sqlite3.connect(self.path)
        self.registry.executescript("""
            CREATE TABLE seats(id,harness,pane,pid,proc_start,harness_session,model,tombstoned_at);
            CREATE TABLE projects(slug,prime_id);
            CREATE TABLE spine_events(seq INTEGER PRIMARY KEY,seat,at,kind,payload);
        """)
        self.proc, self.panes = set(), set()
        self.add(range(count))
        self.registry.executemany("INSERT INTO projects VALUES (?,?)",
                                  [(f"project-{i}", f"pij-test-{i}") for i in primes])
        self.registry.commit()
        self.db = sqlite3.connect(":memory:")
        self.monitor = Monitor(self.db)
        self.outpost, self.telegram = Transport(), Transport()
        self.tmux, self.up, self.hold, self.boot = True, True, (None, False), "boot-1"
        self.ps_start = "Mon Dec 28 01:00:00 2026"
        self.ps_local_start = None
        self.unreadable = set()
        self.boot_session = "session-1"
        self.beats = []

    def close(self):
        self.db.close()
        self.registry.close()
        self.tmp.cleanup()

    def add(self, ids):
        for i in ids:
            self.registry.execute("INSERT INTO seats VALUES (?,?,?,?,?,?,?,NULL)",
                                  (f"pij-test-{i}", "copilot", f"%{i}", 1000+i,
                                   START, "session", "model"))
            self.proc.add(i)
            self.panes.add(i)
        self.registry.commit()

    def system(self, args, **kwargs):
        if args[0] == "/bin/ps":
            started = self.ps_start
            if kwargs.get("env", {}).get("TZ") != "UTC":
                started = self.ps_local_start or datetime.datetime.strptime(
                    self.ps_start, "%a %b %d %H:%M:%S %Y"
                ).replace(tzinfo=datetime.timezone.utc).astimezone().strftime("%a %b %d %H:%M:%S %Y")
            processes = [f"{1000+i} {5000+i} {'?' if i in self.unreadable else started}" for i in self.proc]
            parents = [f"{5000+i} 1 Mon Dec 28 00:59:00 2026" for i in self.panes]
            return SimpleNamespace(stdout="\n".join(["1 0 Mon Dec 28 00:00:00 2026"] + processes + parents))
        if not self.tmux:
            raise RuntimeError("no server")
        return SimpleNamespace(stdout="\n".join(f"%{i} {5000+i}" for i in self.panes))

    def tomb(self, ids, seconds, reason="observed-dead", *, remove_panes=True):
        ids = list(ids)
        self.proc.difference_update(ids)
        if remove_panes:
            self.panes.difference_update(ids)
        for i in ids:
            self.registry.execute("UPDATE seats SET tombstoned_at=? WHERE id=?",
                                  (seconds * 1000, f"pij-test-{i}"))
            self.registry.execute("INSERT INTO spine_events(seat,at,kind,payload) VALUES(?,?,?,?)",
                                  (f"pij-test-{i}", seconds * 1000, "seat.tombstone",
                                   json.dumps({"reason": reason})))
        self.registry.commit()

    def tick(self, seconds):
        now = seconds * 1000
        observer_options = {}
        if "since_ms" in inspect.signature(observe).parameters:
            observer_options["since_ms"] = self.monitor.event_since(now)
        if "known_identities" in inspect.signature(observe).parameters:
            observer_options["known_identities"] = self.monitor.identities()
        runner_options = {}
        if "reboot_id" in inspect.signature(run_pass).parameters:
            runner_options["reboot_id"] = self.boot_session
        return run_pass(
            monitor=self.monitor,
            observer=lambda: observe(self.path, "/fake/tmux", now, self.system, **observer_options),
            health=lambda: self.up,
            hold=lambda _: self.hold if "reboot_id" in runner_options else self.hold[:2],
            heartbeat=lambda *args: self.beats.append(args),
            transports={"outpost": self.outpost, "telegram": self.telegram},
            now_ms=now, boot_id=self.boot, dry_run=False, **runner_options,
        )

    def detected(self):
        return [alert for alert in self.outpost.sent if alert.stage == "detected"]

    def first_detected(self):
        alerts = self.detected()
        if not alerts:
            raise AssertionError("expected a mass-loss alert")
        return alerts[0]


class ReviewRegressionTests(unittest.TestCase):
    def world(self, **kwargs):
        world = World(**kwargs)
        self.addCleanup(world.close)
        return world

    def assert_loss(self, alert, ids):
        self.assertEqual(set(alert.seats), {f"pij-test-{i}" for i in ids})

    def test_00_tombstones_with_surviving_panes(self):
        w = self.world()
        w.tick(60)
        w.tomb(range(1, 46), 90, remove_panes=False)
        w.tick(120)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_01_stopped_processes_with_surviving_panes(self):
        w = self.world()
        w.tick(60)
        w.proc.difference_update(range(1, 46))
        w.tick(120)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_02_single_transient_restart_is_quiet(self):
        w = self.world()
        w.tick(60)
        w.proc.remove(5)
        w.tick(120)
        w.proc.add(5)
        w.tick(180)
        self.assertEqual(w.outpost.sent, [])

    def test_rapid_repeated_observations_do_not_confirm_absence(self):
        w = self.world()
        w.tick(60)
        w.proc.difference_update(range(1, 46))
        w.tick(120)
        w.tick(121)
        self.assertEqual(w.detected(), [])
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_03_ambiguous_seat_does_not_hide_tombstones(self):
        w = self.world()
        w.tick(60)
        w.proc.remove(99)
        w.tick(120)
        w.tomb(range(1, 46), 150, remove_panes=False)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_04_closed_prime_does_not_freeze_baseline(self):
        w = self.world(primes=(0, 1))
        w.tick(60)
        w.tomb([1], 90, "owner-close")
        for second in (120, 480, 900, 3600):
            w.tick(second)
        self.assertEqual(w.outpost.sent, [])
        w.tomb(range(2, 47), 3610)
        w.tick(3660)
        self.assert_loss(w.first_detected(), range(2, 47))

    def test_05_separate_losses_alert_when_first_prime_stays_down(self):
        w = self.world()
        w.tick(60)
        w.tomb(range(30), 90)
        w.tick(120)
        w.tick(600)
        w.tick(3600)
        w.tomb(range(30, 75), 3610)
        w.tick(3660)
        alerts = w.detected()
        self.assertEqual(len(alerts), 2)
        self.assertNotEqual(alerts[0].incident, alerts[1].incident)
        self.assert_loss(alerts[0], range(30))
        self.assert_loss(alerts[1], range(30, 75))
        snapshots = w.monitor._load().get("loss_snapshots", {})
        self.assertIn(alerts[0].incident, snapshots)
        self.assertEqual(snapshots[alerts[0].incident][0]["seat"], "pij-test-0")
        self.assertEqual(snapshots[alerts[0].incident][0]["session"], "session")

    def test_loss_snapshot_survives_all_registry_rows_being_removed(self):
        w = self.world(primes=(0, 1))
        w.tick(60)
        w.tomb(range(100), 90)
        w.registry.execute("DELETE FROM seats")
        w.registry.commit()
        w.tick(120)
        alert = w.first_detected()
        snapshots = w.monitor._load().get("loss_snapshots", {})
        self.assertIn(alert.incident, snapshots)
        snapshot = snapshots[alert.incident]
        self.assertEqual({lead["seat"] for lead in snapshot}, {"pij-test-0", "pij-test-1"})
        self.assertTrue(all(lead["session"] == "session" for lead in snapshot))

    def test_removed_rows_without_tombstones_use_persisted_identities(self):
        w = self.world(primes=(0, 1))
        w.tick(60)
        w.proc.difference_update(range(100))
        w.panes.difference_update(range(100))
        w.registry.execute("DELETE FROM seats")
        w.registry.commit()
        w.tick(120)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(100))
        snapshots = w.monitor._load().get("loss_snapshots", {})
        self.assertIn(w.first_detected().incident, snapshots)
        snapshot = snapshots[w.first_detected().incident]
        self.assertEqual({lead["seat"] for lead in snapshot}, {"pij-test-0", "pij-test-1"})

    def test_06_long_gap_replays_loss_at_original_time(self):
        w = self.world()
        w.tick(60)
        w.tomb(range(1, 54), 90)
        w.tick(700)
        self.assert_loss(w.first_detected(), range(1, 54))
        self.assertEqual(getattr(w.first_detected(), "occurred_at_ms", None), 90_000)

    def test_long_gap_replays_two_losses_using_each_periods_baseline(self):
        w = self.world()
        w.tick(60)
        w.tomb(range(70), 90)
        w.tomb(range(70, 76), 3610)
        w.tick(3700)
        self.assertEqual(len(w.detected()), 2)
        self.assert_loss(w.first_detected(), range(70))
        self.assert_loss(w.detected()[1], range(70, 76))

    def test_07_tmux_down_never_claims_loss_cleared(self):
        w = self.world()
        w.tick(60)
        w.tmux = False
        w.tomb(range(1, 54), 90)
        for second in (120, 300, 420):
            w.tick(second)
        w.tmux = True
        w.tick(480)
        self.assertEqual(len(w.detected()), 1)
        self.assert_loss(w.first_detected(), range(1, 54))
        self.assertFalse(any(alert.stage == "outcome" for alert in w.outpost.sent))

    def test_08_one_daemon_probe_failure_is_quiet(self):
        w = self.world()
        w.tick(60)
        w.up = False
        w.tick(120)
        w.up = True
        w.tick(180)
        self.assertEqual(w.outpost.sent, [])

    def test_09_small_fleet_below_threshold_does_not_raise_mass_alert(self):
        w = self.world(count=4)
        w.tick(60)
        w.tomb(range(4), 90)
        w.tick(120)
        self.assertEqual(w.detected(), [])

    def test_10_prime_redesignation_is_quiet(self):
        w = self.world(primes=(0, 1))
        w.tick(60)
        w.registry.execute("UPDATE projects SET prime_id='pij-test-2' WHERE slug='project-1'")
        w.registry.commit()
        w.tick(120)
        w.tick(900)
        self.assertEqual(w.outpost.sent, [])

    def test_11_slow_loss_below_window_threshold_is_quiet(self):
        w = self.world()
        w.tick(60)
        for i in range(10):
            w.tomb(range(1 + i * 4, 5 + i * 4), 90 + i * 300)
            w.tick(120 + i * 300)
        self.assertEqual(w.detected(), [])

    def test_12_missing_processes_and_panes_with_no_tombstones(self):
        w = self.world()
        w.tick(60)
        w.proc.difference_update(range(1, 46))
        w.panes.difference_update(range(1, 46))
        w.tick(120)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_13_unbound_seat_does_not_hide_loss(self):
        w = self.world()
        w.tick(60)
        w.registry.execute("UPDATE seats SET pid=NULL,proc_start=NULL WHERE id='pij-test-99'")
        w.registry.commit()
        w.tick(120)
        w.tomb(range(1, 46), 150)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_unreadable_process_start_does_not_hide_other_losses(self):
        w = self.world()
        w.tick(60)
        w.unreadable.add(99)
        w.tick(120)
        w.tomb(range(1, 46), 150)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_14_excessive_hold_is_invalid_and_does_not_suppress_loss(self):
        w = self.world()
        w.tick(60)
        w.hold = (10**12, False)
        w.tomb(range(1, 54), 90)
        w.tick(120)
        self.assert_loss(w.first_detected(), range(1, 54))
        self.assertTrue(any(alert.incident.startswith("hold-") for alert in w.outpost.sent))

    def test_15_pre_hold_loss_is_not_erased(self):
        w = self.world()
        w.tick(60)
        w.tomb(range(1, 46), 110)
        w.hold = (300_000, False, 115_000)
        w.tick(120)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_16_new_seats_after_prime_close_remain_in_baseline(self):
        w = self.world(primes=(0, 1))
        w.tick(60)
        w.tomb([1], 90, "owner-close")
        w.tick(480)
        w.add(range(200, 245))
        w.tick(900)
        w.tomb(range(200, 245), 950)
        w.tick(960)
        self.assert_loss(w.first_detected(), range(200, 245))

    def test_17_store_error_alerts_without_leaking_details(self):
        w = self.world()
        w.tick(60)
        with patch("mass_loss_observer.sqlite3.connect", side_effect=sqlite3.OperationalError("locked")):
            w.tick(120)
        w.registry.execute("ALTER TABLE seats RENAME COLUMN pid TO pid2")
        w.tick(180)
        self.assertTrue(any(alert.stage == "uncertain" for alert in w.outpost.sent))

    def test_18_undelivered_alert_retries_slowly_without_secrets(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "credentials").write_text("TELEGRAM_BOT_TOKEN=FAKESECRET\nTELEGRAM_CHAT_ID=77\n")
            (root / "header").write_text("X-Fake: FAKEHEADER")
            db = sqlite3.connect(":memory:")
            self.addCleanup(db.close)
            outbox = Outbox(db)
            outbox.enqueue(Alert("incident", "detected", ("pij-test-1",)))

            def failing(request, timeout):
                raise urllib.error.URLError("failure " + request.full_url)

            transports = {"telegram": Telegram(root / "credentials", failing),
                          "outpost": Outpost(root / "header", failing)}
            output = io.StringIO()
            with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                for minute in range(0, 60 * 25):
                    outbox.flush(minute * 60_000, transports, dry_run=False)
            self.assertNotIn("FAKESECRET", "".join(db.iterdump()) + output.getvalue())
            self.assertNotIn("FAKEHEADER", "".join(db.iterdump()) + output.getvalue())
            self.assertEqual(db.execute("SELECT DISTINCT state FROM mass_loss_alerts").fetchall(), [("pending",)])
            outbox.flush(100_000_000, {"telegram": Transport(), "outpost": Transport()}, dry_run=False)
            self.assertEqual(db.execute("SELECT DISTINCT state FROM mass_loss_alerts").fetchall(), [("accepted",)])

    def test_19_channels_are_independent(self):
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        outbox = Outbox(db)
        outbox.enqueue(Alert("incident", "detected", ()))
        outbox.flush(0, {"telegram": Transport(fail=True), "outpost": Transport()}, dry_run=False)
        self.assertEqual(db.execute("SELECT channel,state FROM mass_loss_alerts ORDER BY channel").fetchall(),
                         [("outpost", "accepted"), ("telegram", "pending")])

    def test_undelivered_alert_stays_red_after_two_hours(self):
        w = self.world()
        w.outpost.fail = True
        w.telegram.fail = True
        w.tick(60)
        w.tomb(range(1, 54), 90)
        w.tick(120)
        w.tick(7_320)
        self.assertEqual(w.beats[-1][-1], "error")

    def test_reboot_labels_the_loss_without_claiming_recovery(self):
        w = self.world()
        w.tick(60)
        w.boot = "boot-2"
        w.boot_session = "session-2"
        w.tmux = False
        w.proc.difference_update(range(1, 54))
        w.tick(120)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 54))
        self.assertIn("seats down after a restart", w.first_detected().text(repeat=False))

    def test_calendar_shift_does_not_claim_a_reboot(self):
        w = self.world()
        w.tick(60)
        w.boot = "shifted-clock"
        w.tomb(range(1, 54), 90)
        w.tick(120)
        self.assertNotIn("after a restart", w.first_detected().text(repeat=False))

    def test_three_failed_health_probes_span_three_minutes_and_hold_resets_them(self):
        w = self.world()
        w.tick(60)
        w.up = False
        for second in (120, 180, 240):
            w.tick(second)
        self.assertFalse(any(alert.incident.startswith("daemon-") for alert in w.outpost.sent))
        w.hold = (400_000, False, 250_000)
        w.tick(300)
        w.hold = (None, False)
        for second in (420, 480, 600):
            w.tick(second)
        self.assertEqual(sum(alert.incident.startswith("daemon-") for alert in w.outpost.sent), 1)

    def test_loss_inside_hold_alerts_after_grace_on_clear_drop_or_expiry(self):
        for end in (180, 300, 360):
            with self.subTest(end=end):
                w = self.world()
                w.tick(60)
                w.hold = (300_000, False, 80_000)
                w.tomb(range(1, 54), 90)
                w.tick(120)
                self.assertEqual(w.detected(), [])
                w.hold = (None, False)
                w.tick(end)
                w.tick(end + 299)
                self.assertEqual(w.detected(), [])
                w.tick(end + 300)
                self.assertEqual(len(w.detected()), 1)
                self.assert_loss(w.first_detected(), range(1, 54))
                self.assertIn("after a restart", w.first_detected().text(repeat=False))
                w.tick(end + 600)
                self.assertEqual(len(w.detected()), 1)

    def test_hold_loss_without_tombstones_is_detected_after_grace(self):
        w = self.world()
        w.tick(60)
        w.hold = (300_000, False, 80_000)
        w.proc.difference_update(range(1, 54))
        w.panes.difference_update(range(1, 54))
        w.tick(120)
        w.hold = (None, False)
        w.tick(180)
        w.tick(480)
        self.assert_loss(w.first_detected(), range(1, 54))

    def test_post_hold_unknown_seat_is_not_named_as_confirmed_missing(self):
        w = self.world()
        w.tick(60)
        w.hold = (300_000, False, 80_000)
        w.tomb(range(1, 54), 90)
        w.tick(120)
        w.registry.execute(
            "UPDATE seats SET tombstoned_at=NULL,pid=NULL,proc_start=NULL WHERE id='pij-test-1'"
        )
        w.registry.commit()
        w.hold = (None, False)
        w.tick(180)
        w.tick(480)
        self.assert_loss(w.first_detected(), range(2, 54))

    def test_post_hold_unregistered_seats_are_reported_after_fifteen_minutes(self):
        w = self.world()
        w.tick(60)
        w.hold = (300_000, False, 80_000)
        w.tomb(range(1, 54), 90)
        w.tick(120)
        w.registry.execute(
            "UPDATE seats SET tombstoned_at=NULL,pid=NULL,proc_start=NULL "
            "WHERE id!='pij-test-0' AND tombstoned_at IS NOT NULL"
        )
        w.registry.commit()
        w.hold = (None, False)
        w.tick(180)
        w.tick(1079)
        self.assertEqual(w.detected(), [])
        w.tick(1080)
        self.assert_loss(w.first_detected(), range(1, 54))
        w.tick(1140)
        self.assertEqual(len(w.detected()), 1)

    def test_repeated_holds_cannot_hide_a_loss_past_forty_five_minutes(self):
        w = self.world()
        w.tick(60)
        w.hold = (1_000_000, False, 100_000)
        w.tomb(range(1, 54), 110)
        w.tick(120)
        w.hold = (1_900_000, False, 1_000_000)
        w.tick(1020)
        w.hold = (2_800_000, False, 1_900_000)
        w.tick(1920)
        w.hold = (3_700_000, False, 2_800_000)
        w.tick(2809)
        self.assertEqual(w.detected(), [])
        w.tick(2810)
        self.assert_loss(w.first_detected(), range(1, 54))
        w.tick(2870)
        self.assertEqual(len(w.detected()), 1)

    def test_successful_restart_never_pages_while_held(self):
        w = self.world()
        w.tick(60)
        w.hold = (300_000, False, 80_000)
        w.tmux = False
        w.tick(120)
        self.assertEqual(w.outpost.sent, [])
        self.assertEqual(w.beats[-1][-1], "ok")
        w.tmux = True
        w.hold = (None, False)
        w.tick(180)
        w.tick(480)
        self.assertEqual(w.outpost.sent, [])

    def test_single_post_hold_death_does_not_trigger_mass_loss(self):
        w = self.world()
        w.tick(60)
        w.hold = (300_000, False, 80_000)
        w.tomb([1], 90)
        w.tick(120)
        w.hold = (None, False)
        w.tick(180)
        w.tick(480)
        self.assertEqual(w.detected(), [])

    def test_timezone_change_preserves_utc_identity_and_does_not_hide_loss(self):
        w = self.world()
        w.tick(60)
        w.ps_local_start = "Mon Dec 28 12:00:00 2026"
        with patch("mass_loss_observer._local_start", return_value=START + 1000000, create=True):
            w.tick(120)
            self.assertEqual(w.outpost.sent, [])
            w.tomb(range(1, 46), 150)
            w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_dst_change_preserves_utc_identity_and_does_not_hide_process_loss(self):
        w = self.world()
        w.tick(60)
        w.ps_local_start = "Mon Dec 28 02:00:00 2026"
        with patch("mass_loss_observer._local_start", return_value=START - 10000, create=True):
            w.tick(120)
            self.assertEqual(w.outpost.sent, [])
            w.proc.difference_update(range(1, 46))
            w.panes.difference_update(range(1, 46))
            w.tick(180)
            w.tick(240)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_recycled_pid_and_tombstone_count_the_original_seats_as_lost(self):
        w = self.world()
        w.tick(60)
        w.tomb(range(1, 46), 90)
        w.proc.update(range(1, 46))
        w.ps_start = "Mon Dec 28 02:00:00 2026"
        w.tick(120)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_recycled_pid_with_missing_pane_is_independent_loss_evidence(self):
        w = self.world()
        w.tick(60)
        w.panes.difference_update(range(1, 46))
        w.ps_start = "Mon Dec 28 02:00:00 2026"
        w.tick(120)
        w.tick(180)
        self.assert_loss(w.first_detected(), range(1, 46))

    def test_one_failed_observation_does_not_send_or_clear_an_alert(self):
        w = self.world()
        w.tick(60)
        with patch("mass_loss_observer.sqlite3.connect", side_effect=sqlite3.OperationalError("locked")):
            w.tick(120)
        w.tick(180)
        self.assertEqual(w.outpost.sent, [])

    def test_expired_unknown_seats_do_not_hide_percentage_threshold(self):
        w = self.world(count=125)
        w.tick(60)
        w.registry.execute("UPDATE seats SET pid=NULL,proc_start=NULL WHERE pid>=1025")
        w.registry.commit()
        for second in (120, 180, 240):
            w.tick(second)
        w.tomb(range(5), 250)
        w.tick(300)
        self.assert_loss(w.first_detected(), range(5))
