import json
import sqlite3
import unittest
from contextlib import contextmanager

from mass_loss_detector import Death, Lead
from mass_loss_monitor import Monitor
from mass_loss_outbox import Outbox
from mass_loss_recovery import Recovery, Refused, arm, plan_lines, prepare

INCIDENT = "incident-1"


def lead(seat, project, harness="copilot", **changes):
    return {"seat": seat, "project": project, "harness": harness, "session": f"session-{seat}",
            "model": "model", "pid": 10, "proc_start": 100, "tmux_session": "work", "window": seat,
            **changes}


class Blocked(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


class Lease:
    def __init__(self, fake):
        self.fake = fake

    def check_clear(self):
        if self.fake.held:
            raise Blocked("held")
        return self.fake.warnings

    def validate_intents(self):
        pass

    def check_intent(self, seat):
        if seat in self.fake.inflight or self.fake.intents.get(seat) == "open":
            raise Blocked("inflight")

    def start_if_absent(self):
        self.fake.started += 1
        self.fake.tmux = True

    def begin_intent(self, seat, session, owner):
        self.fake.intents[seat] = "open"
        return seat

    def finish_intent(self, seat, token, outcome):
        if seat in self.fake.finish_fails:
            raise OSError("disk")
        self.fake.intents[seat] = outcome


class Fake:
    """Every outside effect, in memory. Time moves only when the engine sleeps."""

    def __init__(self, leads):
        self.now = 1_000_000
        self.rows = {item["seat"]: {"harness": item["harness"], "harness_session": item["session"],
                                    "model": "model", "pid": item["pid"],
                                    "proc_start": item["proc_start"], "tombstoned_at": 1,
                                    "tombstone_reason": "observed-dead"} for item in leads}
        self.warnings, self.finish_fails = [], set()
        self.live = {}
        self.sessions = {item["seat"]: item["session"] for item in leads}
        self.held = False
        self.inflight, self.intents, self.failures, self.vetoes = set(), {}, {}, {}
        self.revived, self.sent, self.reports = [], [], set()
        self.tmux, self.started = True, 0
        self.projects = [(item["project"], item["seat"]) for item in leads]

    def designations(self):
        return self.projects

    def now_ms(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds * 1000

    @contextmanager
    def lock(self):
        yield Lease(self)

    def healthy(self):
        return True

    def row(self, seat):
        return self.rows.get(seat)

    def processes(self):
        return self.live

    def check_recoverable(self, item, row):
        if item["seat"] in self.vetoes:
            raise ValueError(self.vetoes[item["seat"]])

    def tmux_running(self):
        return self.tmux

    def ensure_session(self, name):
        pass

    def revive(self, seat, session, window):
        self.revived.append(seat)
        if seat in self.failures:
            raise self.failures[seat]
        pid = 1000 + len(self.revived)
        self.rows[seat] = {**self.rows[seat], "pid": pid, "proc_start": pid, "tombstoned_at": None}
        self.live[pid] = (1, pid, "copilot")

    def send(self, seat, msg_id, text):
        self.sent.append((seat, msg_id, text))

    def reported(self, seat, incident, since_ms):
        return seat in self.reports


class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.outbox = Outbox(self.db)
        prepare(self.db)

    def tearDown(self):
        self.db.close()

    def begin(self, leads, *, dry_run=False, incident=INCIDENT, fake=None):
        fake = fake or Fake(leads)
        with self.db:
            arm(self.db, incident, fake.now, leads)
        self.log = []
        recovery = Recovery(self.db, self.outbox, fake, dry_run=dry_run, log=self.log.append)
        recovery.tick()
        self.assertEqual(fake.revived, [], "nothing launches before the settle time")
        fake.now += 120_000
        recovery.tick()
        return fake, recovery

    def job(self, incident=INCIDENT):
        state, body = self.db.execute(
            "SELECT state,body FROM mass_loss_recovery WHERE incident=?", (incident,)).fetchone()
        return state, json.loads(body)

    def alerts(self, stage="recovery"):
        return [row[0] for row in self.db.execute(
            "SELECT detail FROM mass_loss_alerts WHERE stage=? AND channel='telegram' ORDER BY rowid", (stage,))]

    def test_leads_return_outpost_first_and_count_only_after_a_turn(self):
        leads = [lead("pij-b", "beta"), lead("pij-a", "alpha"), lead("pij-o", "outpost")]
        fake, recovery = self.begin(leads)
        self.assertEqual(fake.revived, ["pij-o", "pij-a", "pij-b"])
        self.assertEqual(set(fake.intents.values()), {"bound"})
        self.assertEqual([seat for seat, _, _ in fake.sent], fake.revived)
        self.assertIn("pkill -f", fake.sent[0][2])
        self.assertIn("your own workers", fake.sent[0][2])
        self.assertEqual(self.alerts(), [], "a running process is not yet proof")
        fake.reports = {"pij-o", "pij-a", "pij-b"}
        recovery.tick()
        self.assertIn("back 3: outpost pij-o, alpha pij-a, beta pij-b", self.alerts()[0])
        self.assertEqual(self.job()[0], "done")

    def test_silent_lead_is_stuck_at_15_minutes_then_reported_late_once(self):
        fake, recovery = self.begin([lead("pij-a", "alpha")])
        fake.now += 890_000
        recovery.tick()
        self.assertEqual(self.alerts(), [])
        fake.now += 10_000
        recovery.tick()
        self.assertIn("STUCK 1: alpha pij-a (no turn within 15 minutes", self.alerts()[0])
        fake.reports.add("pij-a")
        recovery.tick()
        recovery.tick()
        self.assertEqual(self.alerts("late"), ["late, now back: alpha pij-a"])
        self.assertEqual(len(fake.sent), 1)

    def test_seats_that_must_not_be_revived_are_skipped_by_name(self):
        leads = [lead("pij-claude", "a", "claude"), lead("pij-retired", "b"), lead("pij-inflight", "c"),
                 lead("pij-veto", "d"), lead("pij-moved", "e"), lead("pij-running", "f"),
                 lead("pij-thin", "g", model=None)]
        fake = Fake(leads)
        fake.rows["pij-retired"]["tombstone_reason"] = "retired"
        fake.inflight.add("pij-inflight")
        fake.vetoes["pij-veto"] = "saved PID reuse unconfirmed"
        fake.rows["pij-moved"]["harness_session"] = "another"
        fake.rows["pij-running"]["tombstoned_at"] = None
        fake.live[10] = (1, 100, "copilot")
        self.begin(leads, fake=fake)
        self.assertEqual(fake.revived, [])
        self.assertEqual(fake.intents, {})
        detail = self.alerts()[0]
        for expected in ("pij-claude (Claude-harness", "pij-retired (retired on purpose",
                         "pij-inflight (unresolved recovery intent", "pij-veto (saved PID reuse unconfirmed)",
                         "pij-moved (its conversation changed", "pij-thin (saved record incomplete (model))",
                         "already running, not touched 1: f pij-running"):
            self.assertIn(expected, detail)

    def test_one_attempt_each_refused_closes_intent_uncertain_leaves_it_open(self):
        leads = [lead("pij-no", "a"), lead("pij-maybe", "b")]
        fake = Fake(leads)
        fake.failures = {"pij-no": Refused("E-RS-REVIVE-X"), "pij-maybe": OSError("timeout")}
        fake, recovery = self.begin(leads, fake=fake)
        self.assertEqual(fake.intents, {"pij-no": "refused", "pij-maybe": "open"})
        recovery.tick()
        Recovery(self.db, self.outbox, fake, dry_run=False).tick()
        self.assertEqual(fake.revived, ["pij-no", "pij-maybe"])

    def test_restart_during_launch_never_attempts_again(self):
        leads = [lead("pij-a", "a"), lead("pij-b", "b")]
        fake = Fake(leads)
        with self.db:
            arm(self.db, INCIDENT, fake.now, leads)
            body = {"leads": leads, "results": {"pij-a": {"status": "attempting", "reason": ""}}}
            self.db.execute("UPDATE mass_loss_recovery SET state='launching',body=?", (json.dumps(body),))
        fake.reports.add("pij-a")
        fake.rows["pij-a"].update(tombstoned_at=None, pid=50, proc_start=50)
        fake.live[50] = (1, 50, "copilot")
        Recovery(self.db, self.outbox, fake, dry_run=False).tick()
        self.assertEqual(fake.revived, [])
        self.assertIn("back 1: a pij-a. skipped 1: b pij-b (watcher restarted", self.alerts()[0])

    def test_second_loss_within_30_minutes_is_named_not_revived(self):
        fake, recovery = self.begin([lead("pij-a", "a")])
        self.begin([lead("pij-b", "b")], incident="incident-2", fake=Fake([lead("pij-b", "b")]))
        self.assertIn("no leads revived: limit of one recovery per 30 minutes", self.alerts()[-1])

    def test_hold_waits_without_launching_then_gives_up(self):
        leads = [lead("pij-a", "a")]
        fake = Fake(leads)
        fake.held = True
        fake, recovery = self.begin(leads, fake=fake)
        self.assertEqual(self.job()[0], "pending")
        fake.now += 1_800_000
        recovery.tick()
        fake.held = False
        recovery.tick()
        self.assertEqual(fake.revived, [])
        self.assertEqual(len(self.alerts()), 1)

    def test_changed_model_or_harness_is_not_revived(self):
        leads = [lead("pij-model", "a"), lead("pij-harness", "b")]
        fake = Fake(leads)
        fake.rows["pij-model"]["model"] = "other"
        fake.rows["pij-harness"]["harness"] = "codex"
        self.begin(leads, fake=fake)
        self.assertEqual(fake.revived, [])
        self.assertEqual(self.alerts()[0].count("its harness or model changed"), 2)

    def test_report_from_a_seat_that_no_longer_matches_is_not_back(self):
        fake, recovery = self.begin([lead("pij-a", "a")])
        fake.rows["pij-a"]["model"] = "other"
        fake.reports.add("pij-a")
        recovery.tick()
        self.assertEqual(self.alerts(), [])
        fake.now += 900_000
        recovery.tick()
        self.assertIn("STUCK 1: a pij-a (reported, but the running seat does not match", self.alerts()[0])

    def test_unresolved_intent_is_named_even_when_the_lead_reports_back(self):
        leads = [lead("pij-finish", "a"), lead("pij-crash", "b")]
        fake = Fake(leads)
        fake.finish_fails.add("pij-finish")
        fake.warnings = ["hold-expired"]
        fake, recovery = self.begin(leads[:1], fake=fake)
        fake.reports.add("pij-finish")
        recovery.tick()
        self.assertIn("back 1: a pij-finish (inflight)", self.alerts()[0])
        self.assertIn("Desk warnings: hold-expired", self.alerts()[0])

        crashed = Fake(leads[1:])
        crashed.rows["pij-crash"].update(tombstoned_at=None, pid=50, proc_start=50)
        crashed.live[50] = (1, 50, "copilot")
        crashed.intents["pij-crash"] = "open"
        crashed.reports.add("pij-crash")
        with self.db:
            arm(self.db, "incident-2", crashed.now, leads[1:])
            body = {"leads": leads[1:], "results": {
                "pij-crash": {"status": "attempting", "reason": "", "intent": "intent may be open"}}}
            self.db.execute("UPDATE mass_loss_recovery SET state='launching',body=? WHERE incident='incident-2'",
                            (json.dumps(body),))
        Recovery(self.db, self.outbox, crashed, dry_run=False).tick()
        self.assertIn("back 1: b pij-crash (inflight)", self.alerts()[-1])

    def test_missing_tmux_is_started_once_before_launching(self):
        leads = [lead("pij-a", "a"), lead("pij-b", "b")]
        fake = Fake(leads)
        fake.tmux = False
        self.begin(leads, fake=fake)
        self.assertEqual(fake.started, 1)
        self.assertEqual(len(fake.revived), 2)

    def test_dry_run_and_plan_name_everything_and_launch_nothing(self):
        leads = [lead("pij-c", "c", "claude"), lead("pij-o", "outpost")]
        fake, _ = self.begin(leads, dry_run=True)
        self.assertEqual((fake.revived, fake.sent, fake.intents), ([], [], {}))
        self.assertIn("pij-o copilot model=model conversation=session-pij-o tmux=work:pij-o -> would return",
                      self.log[0])
        self.assertIn("-> skipped: Claude-harness", self.log[1])
        for row in fake.rows.values():
            row["tombstoned_at"] = None
        fake.live[10] = (1, 100, "copilot")
        self.assertIn("-> would return", plan_lines(leads, fake, None, what_if=True)[0])

    def test_every_designated_project_is_named_even_without_a_saved_lead(self):
        leads = [lead("pij-o", "outpost")]
        fake = Fake(leads)
        fake.projects = [("closed", "pij-closed"), ("gone", "pij-gone"), ("outpost", "pij-o"),
                         ("thin", "pij-thin"), ("wedding", "pij-o")]
        fake.rows["pij-closed"] = {"tombstoned_at": 1, "tombstone_reason": "owner-close", "model": "m"}
        fake.rows["pij-thin"] = {"tombstoned_at": None, "harness": "copilot", "harness_session": "s",
                                 "model": None, "pid": 1, "proc_start": 1}
        lines = plan_lines(leads, fake, None)
        self.assertEqual(len(lines), 4)
        self.assertIn("1. outpost, wedding pij-o ", lines[0])
        self.assertIn("closed pij-closed model=m -> skipped: retired on purpose (owner-close)", lines[1])
        self.assertIn("gone pij-gone model=unknown -> skipped: no registry record", lines[2])
        self.assertIn("record incomplete (model)", lines[3])
        fake, recovery = self.begin(leads, fake=fake)
        fake.reports.add("pij-o")
        recovery.tick()
        self.assertEqual(fake.revived, ["pij-o"])
        self.assertIn("back 1: outpost, wedding pij-o. skipped 3: closed pij-closed", self.alerts()[0])

    def test_armed_monitor_keeps_the_pre_loss_leads_with_the_detected_alert(self):
        monitor = Monitor(self.db, arm_recovery=True)
        ids = frozenset(f"pij-test-{n}" for n in range(20))
        leads = (Lead("pij-test-0", "p", "copilot", "s", "m", 10, 100, "work", "w"),)
        monitor.check(now_ms=1000, alive=ids, absent={}, deaths=(), leads=leads, complete=True)
        deaths = tuple(Death(f"pij-test-{i}", 2000, "observed-dead") for i in range(10))
        monitor.check(now_ms=3000, alive=ids - {d.seat for d in deaths}, absent={}, deaths=deaths,
                      leads=(), complete=True)
        state, body = self.db.execute("SELECT state,body FROM mass_loss_recovery").fetchone()
        self.assertEqual(state, "pending")
        self.assertEqual([item["window"] for item in json.loads(body)["leads"]], ["w"])


if __name__ == "__main__":
    unittest.main()
