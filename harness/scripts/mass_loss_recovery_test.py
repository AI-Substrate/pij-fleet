import json
import sqlite3
import unittest
from contextlib import contextmanager

from mass_loss_detector import Death, Lead
from mass_loss_monitor import Monitor
from mass_loss_outbox import Alert, Outbox
from mass_loss_recovery import Recovery, Refused, arm, plan_lines, prepare

INCIDENT = "incident-1"


def lead(seat, project, harness="copilot", **changes):
    return {"seat": seat, "project": project, "harness": harness, "session": f"session-{seat}",
            "model": "model", "pid": 10, "proc_start": 100, "tmux_session": "work", "window": seat,
            **changes}


class Blocked(Exception):
    def __init__(self, code, **intent):
        super().__init__(code)
        self.code = code
        self.__dict__.update(intent)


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
            raise Blocked("inflight", session=self.fake.sessions.get(seat),
                          token=self.fake.tokens.get(seat, "someone-elses"))

    def start_if_absent(self):
        self.fake.started += 1
        self.fake.tmux = True

    def begin_intent(self, seat, session, owner):
        self.fake.intents[seat] = "open"
        if seat in self.fake.begin_fails:
            raise OSError("directory fsync")
        self.fake.tokens[seat] = f"{seat}-token-{len(self.fake.revived)}"
        return self.fake.tokens[seat]

    def finish_intent(self, seat, token, outcome):
        if seat in self.fake.finish_fails:
            raise OSError("disk")
        if token != self.fake.tokens[seat]:
            raise Blocked("intent-invalid")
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
        self.projects = [(item["project"], item["seat"]) for item in leads if not item.get("extra")]
        self.listed = [item["seat"] for item in leads if item.get("extra")]
        self.begin_fails = set()
        self.cap_reset, self.slow = 0, set()
        self.tokens, self.on_lock = {}, None

    def cap_reset_ms(self):
        return self.cap_reset

    def cap_reset_hint(self):
        return "touch reset-file"

    def extras(self):
        return self.listed

    def designations(self):
        return self.projects

    def now_ms(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds * 1000

    @contextmanager
    def lock(self):
        if self.on_lock:
            self.on_lock()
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
        if seat not in self.slow:
            self.register(seat)

    def register(self, seat):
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
        self.assertIn("skipped 1: b pij-b (watcher restarted before its attempt). back 1: a pij-a",
                      self.alerts()[0])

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
        crashed.tokens["pij-crash"] = "crash-token"
        crashed.finish_fails.add("pij-crash")
        crashed.reports.add("pij-crash")
        with self.db:
            arm(self.db, "incident-2", crashed.now, leads[1:])
            body = {"leads": leads[1:], "results": {
                "pij-crash": {"status": "attempting", "reason": "", "intent": "intent may be open",
                              "token": "crash-token"}}}
            self.db.execute("UPDATE mass_loss_recovery SET state='launching',started_ms=?,body=? "
                            "WHERE incident='incident-2'", (crashed.now, json.dumps(body)))
        Recovery(self.db, self.outbox, crashed, dry_run=False).tick()
        self.assertIn("back 1: b pij-crash (inflight)", self.alerts()[-1])

        for number, saved in enumerate(({"token": "mine"}, {}), 3):
            other = Fake(leads[1:])
            other.intents["pij-crash"] = "open"
            other.tokens["pij-crash"] = "a-later-attempt"
            result = {"status": "attempting", "reason": "", "intent": "intent may be open", **saved}
            recovery = Recovery(self.db, self.outbox, other, dry_run=False)
            body = {"leads": leads[1:], "results": {"pij-crash": result}}
            recovery._recheck_intents(body)
            self.assertIn("left untouched", result["intent"], number)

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
        self.assertEqual(lines[4:], ["Extras:", "none"])
        self.assertIn("1. outpost, wedding pij-o ", lines[0])
        self.assertIn("closed pij-closed model=m -> skipped: retired on purpose (owner-close)", lines[1])
        self.assertIn("gone pij-gone model=unknown -> skipped: no registry record", lines[2])
        self.assertIn("record incomplete (model)", lines[3])
        fake, recovery = self.begin(leads, fake=fake)
        fake.reports.add("pij-o")
        recovery.tick()
        self.assertEqual(fake.revived, ["pij-o"])
        self.assertTrue(self.alerts()[0].startswith("skipped 3: closed pij-closed"), self.alerts()[0])
        self.assertIn("back 1: outpost, wedding pij-o", self.alerts()[0])

    def test_intent_saved_by_a_failing_begin_is_still_named_and_nothing_is_revived(self):
        leads = [lead("pij-a", "a")]
        fake = Fake(leads)
        fake.begin_fails.add("pij-a")
        self.begin(leads, fake=fake)
        self.assertEqual(fake.revived, [])
        self.assertIn("skipped 1: a pij-a (directory fsync; inflight)", self.alerts()[0])

    def test_extras_return_after_leads_and_their_parent_is_told(self):
        leads = [lead("pij-x", "extra", extra=True, parent="pij-a"),
                 lead("pij-gone", "extra", extra=True, parent="pij-a"), lead("pij-a", "alpha")]
        fake = Fake(leads)
        fake.listed = ["pij-x", "pij-x", "pij-typo", "pij-a"]
        lines = plan_lines(leads, fake, None)
        self.assertEqual(lines[1], "Extras:")
        self.assertIn("-> skipped: no longer in the extra list", lines[2])
        self.assertIn("extra pij-x ", lines[3])
        self.assertEqual(lines[4], "3. extra pij-typo model=unknown -> skipped: no registry record")
        self.assertEqual(lines[5], "4. extra pij-a -> already counted as a lead above")
        fake, recovery = self.begin(leads, fake=fake)
        self.assertEqual(fake.revived, ["pij-a", "pij-x"])
        messages = {seat: text for seat, _, text in fake.sent}
        self.assertIn("already bringing back pij-x: do not revive", messages["pij-a"])
        self.assertNotIn("already bringing back", messages["pij-x"])
        fake.reports = {"pij-a", "pij-x"}
        recovery.tick()
        self.assertIn("back 2: alpha pij-a, extra pij-x", self.alerts()[0])
        self.assertIn("extra pij-typo (no registry record)", self.alerts()[0])

    def test_one_broken_incident_is_alerted_once_and_the_next_loss_still_runs(self):
        fake, recovery = self.begin([lead("pij-a", "a")])
        fake.projects.append(("b", "pij-b"))
        prove = recovery._prove

        def broken(incident, started, body):
            if incident == INCIDENT:
                raise ValueError("bad record")
            prove(incident, started, body)

        recovery._prove = broken
        fake.now += 1_800_000
        with self.db:
            arm(self.db, "incident-2", fake.now, [lead("pij-b", "b")])
        fake.now += 120_000
        fake.rows["pij-b"] = {**fake.rows["pij-a"], "harness_session": "session-pij-b",
                              "pid": 10, "proc_start": 100, "tombstoned_at": 1}
        for _ in range(5):
            with self.assertRaises(ValueError):
                recovery.tick()
        self.assertEqual(fake.revived, ["pij-a", "pij-b"])
        failing = [text for text in self.alerts() if "lead recovery is failing (ValueError: bad record)" in text]
        self.assertEqual(len(failing), 1)

    def test_a_name_outside_the_alert_grammar_cannot_stop_the_report(self):
        fake, recovery = self.begin([lead("Old_Seat", "a")])
        fake.reports.add("Old_Seat")
        recovery.tick()
        self.assertIn("back 1: a Old_Seat", self.alerts()[0])

    def test_a_lead_that_registers_late_has_its_intent_closed(self):
        leads = [lead("pij-a", "a")]
        fake = Fake(leads)
        fake.slow.add("pij-a")
        fake, recovery = self.begin(leads, fake=fake)
        self.assertEqual(fake.intents, {"pij-a": "open"})
        fake.register("pij-a")
        fake.reports.add("pij-a")
        recovery.tick()
        self.assertEqual(fake.intents, {"pij-a": "bound"})
        self.assertTrue(self.alerts()[0].startswith("back 1: a pij-a"))
        self.assertNotIn("inflight", self.alerts()[0])

    def test_a_crash_while_merging_two_losses_keeps_both_sets_of_leads(self):
        leads = [lead("pij-a", "a"), lead("pij-b", "b")]
        fake = Fake(leads)
        with self.db:
            arm(self.db, INCIDENT, fake.now, leads[:1])
            arm(self.db, "incident-2", fake.now, leads[1:])
        fake.now += 120_000
        recovery = Recovery(self.db, self.outbox, fake, dry_run=False)
        save = recovery._save

        def crash(incident, state, body, **more):
            save(incident, state, body, **more)
            if state == "merged":
                raise OSError("power")

        recovery._save = crash
        with self.assertRaises(OSError):
            recovery.tick()
        Recovery(self.db, self.outbox, fake, dry_run=False).tick()
        self.assertEqual(fake.revived, ["pij-a", "pij-b"])

    def test_fourth_recovery_in_a_day_only_alerts_until_reset(self):
        leads = [lead("pij-a", "a")]
        for number in range(1, 6):
            fake = Fake(leads)
            fake.now = number * 3_600_000
            if number == 5:
                fake.cap_reset = fake.now
            self.begin(leads, fake=fake, incident=f"incident-{number}")
            self.assertEqual(fake.revived, [] if number == 4 else ["pij-a"], number)
            if number == 4:
                self.assertIn("daily cap of 3", self.alerts()[-1])
                self.assertIn("touch reset-file", self.alerts()[-1])

    def test_loss_alert_asks_not_to_reopen_only_while_leads_are_coming_back(self):
        def detected(armed, started=0, lost_lead=0):
            db = sqlite3.connect(":memory:")
            self.addCleanup(db.close)
            monitor = Monitor(db, arm_recovery=armed)
            for number in range(started):
                db.execute("INSERT INTO mass_loss_recovery VALUES (?,1,2000,'done','{}')", (str(number),))
            ids = frozenset(f"pij-test-{n}" for n in range(20))
            leads = (Lead(f"pij-test-{lost_lead}", "p", "copilot", "s", "m", 10, 100, "work", "w"),)
            monitor.check(now_ms=1000, alive=ids, absent={}, deaths=(), leads=leads, complete=True)
            deaths = tuple(Death(f"pij-test-{i}", 2000, "observed-dead") for i in range(10))
            monitor.check(now_ms=3000, alive=ids - {d.seat for d in deaths}, absent={}, deaths=deaths,
                          leads=(), complete=True)
            sent = []
            transport = type("T", (), {"send": lambda _, alert, repeat: sent.append(alert.text(repeat=repeat)) or "ok"})()
            monitor.outbox.flush(3000, {"telegram": transport, "outpost": transport}, dry_run=False)
            return sent[0]

        wording = "Please don't reopen them by hand until the next message."
        self.assertIn(wording, detected(True))
        self.assertNotIn("reopen", detected(False))
        self.assertNotIn("reopen", detected(True, started=3))
        self.assertNotIn("reopen", detected(True, lost_lead=15), "only workers were lost")

    def test_a_late_lead_never_closes_an_intent_it_did_not_open(self):
        def late(number, meddle):
            leads = [lead("pij-a", "a")]
            fake = Fake(leads)
            fake.slow.add("pij-a")
            fake, recovery = self.begin(leads, fake=fake, incident=f"incident-{number}")
            fake.register("pij-a")
            fake.reports.add("pij-a")
            meddle(fake)
            recovery.tick()
            self.assertEqual(fake.intents, {"pij-a": "open"}, number)
            self.db.execute("DELETE FROM mass_loss_recovery")

        late(1, lambda fake: fake.tokens.update({"pij-a": "a-newer-incident"}))
        self.assertIn("left untouched", self.alerts()[-1])

        def vanishes_before_the_lock(fake):
            fake.on_lock = fake.live.clear

        late(2, vanishes_before_the_lock)

    def test_a_returned_lead_does_not_take_the_lock_every_tick(self):
        def locks_after_report(meddle, minutes):
            leads = [lead("pij-a", "a")]
            fake = Fake(leads)
            fake.slow.add("pij-a")
            fake, recovery = self.begin(leads, fake=fake, incident=f"incident-{meddle.__name__}")
            fake.register("pij-a")
            fake.reports.add("pij-a")
            meddle(fake)
            taken = []
            fake.on_lock = lambda: taken.append(fake.now)
            for _ in range(minutes * 6):
                recovery.tick()
                fake.now += 10_000
            self.db.execute("DELETE FROM mass_loss_recovery")
            return len(taken)

        def not_ours(fake):
            fake.tokens["pij-a"] = "a-newer-incident"

        def cannot_close(fake):
            fake.finish_fails.add("pij-a")

        self.assertEqual(locks_after_report(not_ours, 20), 1)
        self.assertEqual(locks_after_report(cannot_close, 20), 4)

    def test_a_long_report_names_every_stuck_lead(self):
        leads = [lead(f"pij-lead-{n:02}", f"project-{n:02}") for n in range(80)]
        fake = Fake(leads)
        fake, recovery = self.begin(leads, fake=fake)
        fake.reports = {item["seat"] for item in leads[:10]}
        fake.now += 900_000
        recovery.tick()
        sent = []
        transport = type("T", (), {"send": lambda _, alert, repeat: sent.append(alert.text(repeat=repeat)) or "ok"})()
        self.outbox.flush(fake.now, {"telegram": transport, "outpost": transport}, dry_run=False)
        self.assertLessEqual(len(sent[0]), 3900)
        for item in leads:
            self.assertIn(item["seat"], sent[0])
        self.assertIn("STUCK 70: ", sent[0])
        self.assertTrue(any("full report" in line for line in self.log))

        huge = Alert("incident-huge", "recovery", tuple(f"pij-seat-{n:03}" for n in range(400)),
                     detail="STUCK 400: " + ", ".join(f"pij-seat-{n:03}" for n in range(400)))
        text = huge.text(repeat=False)
        self.assertLessEqual(len(text), 3900)
        named = sum(1 for seat in huge.seats if seat in text)
        self.assertTrue(text.endswith(f", and {400 - named} more seats: see the watcher log"))

    def test_a_reset_dated_in_the_future_does_not_switch_the_cap_off(self):
        leads = [lead("pij-a", "a")]
        for number in range(1, 5):
            fake = Fake(leads)
            fake.now = number * 3_600_000
            fake.cap_reset = 10 ** 12
            self.begin(leads, fake=fake, incident=f"incident-{number}")
        self.assertEqual(fake.revived, [])
        self.assertIn("daily cap of 3", self.alerts()[-1])

    def lost_after(self, leads_then, designated):
        """pij-test-0 was lead, then the designations moved while it ran, then ten seats died."""
        monitor = Monitor(self.db, arm_recovery=True)
        ids = frozenset(f"pij-test-{n}" for n in range(20))
        former = Lead("pij-test-0", "p", "copilot", "s", "m", 10, 100, "work", "w")
        monitor.check(now_ms=1000, alive=ids, absent={}, deaths=(), leads=(former,), complete=True,
                      designated=frozenset({former.seat}))
        monitor.check(now_ms=2000, alive=ids, absent={}, deaths=(), leads=leads_then, complete=True,
                      designated=designated)
        deaths = tuple(Death(f"pij-test-{i}", 3000, "observed-dead") for i in range(10))
        monitor.check(now_ms=4000, alive=ids - {d.seat for d in deaths}, absent={}, deaths=deaths,
                      leads=(), complete=True, designated=designated)
        body = json.loads(self.db.execute("SELECT body FROM mass_loss_recovery").fetchone()[0])
        return [item["seat"] for item in body["leads"]]

    def test_a_demoted_seat_is_neither_kept_nor_revived(self):
        self.assertEqual(self.lost_after((), frozenset()), [])

    def test_a_lead_replaced_by_a_live_successor_leaves_the_list(self):
        successor = Lead("pij-test-1", "p", "copilot", "s2", "m", 11, 100, "work", "w2")
        self.assertEqual(self.lost_after((successor,), frozenset({successor.seat})), ["pij-test-1"])

    def test_a_lead_replaced_by_an_offline_successor_leaves_the_list(self):
        self.assertEqual(self.lost_after((), frozenset({"pij-offline"})), [])

    def test_designations_unreadable_at_launch_time_launch_nothing_and_say_so(self):
        leads = [lead("pij-a", "a"), lead("pij-x", "x", extra=True)]
        fake = Fake(leads)
        fake.listed = ["pij-x"]

        def unreadable():
            raise OSError("locked")

        fake.designations = unreadable
        self.begin(leads, fake=fake)
        self.assertEqual(fake.revived, [])
        state, body = self.job()
        for seat in ("pij-a", "pij-x"):
            self.assertEqual(body["results"][seat]["reason"],
                             "project designations unreadable (OSError), so nothing is launched")
        self.assertIn("designations unreadable", self.alerts()[0])

    def test_a_seat_demoted_while_down_is_named_and_not_revived_unless_listed_extra(self):
        leads = [lead("pij-former", "a"), lead("pij-kept", "b"), lead("pij-gone", "c")]
        fake = Fake(leads)
        fake.projects = [("a", "pij-successor")]
        fake.listed = ["pij-kept"]
        self.begin(leads, fake=fake)
        self.assertEqual(fake.revived, ["pij-kept"])
        state, body = self.job()
        self.assertEqual(body["results"]["pij-former"]["reason"], "replaced as lead by pij-successor")
        self.assertEqual(body["results"]["pij-gone"]["reason"], "no longer a lead")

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
