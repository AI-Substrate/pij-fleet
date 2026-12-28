"""Bring lost project leads back once, after a detected mass loss. Off unless armed.

Never stops a process, never restarts tmux or the daemon, never starts a fresh conversation.
Every outside effect goes through the injected surfaces, so tests use fakes only.
"""

import json
import re

from mass_loss_outbox import SEAT, Alert

SETTLE_MS = 120_000
LIMIT_MS = 1_800_000
DAY_MS = 86_400_000
DAILY_CAP = 3
CAPPED = f"daily cap of {DAILY_CAP} automatic recoveries in 24 hours reached"
GIVE_UP_MS = 1_800_000
PROOF_MS = 900_000
LATE_MS = 86_400_000
SPACING_S = 2
BIND_S = 90
FIRST_PROJECT = "outpost"
ROOM = 3700
RETRY_MS = 300_000
NOT_OURS = ("another recovery intent is open for this seat, or the watcher has no record of its own; "
            "left untouched, check Desk's intents")

MESSAGE = (
    "[fleet watcher] The fleet lost many seats at once (incident {incident}). Your seat was revived "
    "with its own conversation and model; anything it was running is gone. Never use `pkill -f` or "
    "any pattern kill: end only processes you started, by exact PID. Check your own workers and "
    "decide what to restart. To confirm you are back, run: "
    "pij report now 'back {incident}' '<your next step>'. Do not reply to this sender."
)


class Refused(Exception):
    """The daemon refused a revive before it created a pane."""


def unfinished(results):
    """Still worth watching: a stuck lead, or one that is back with our own intent open."""
    return any(r["status"] == "stuck" or (r["status"] == "back" and r.get("intent") not in (None, NOT_OURS))
               for r in results.values())


def limit_reason(db, now_ms, reset_ms):
    """Why no recovery may start now, or None."""
    def started_since(since):
        return db.execute(
            "SELECT COUNT(*) FROM mass_loss_recovery WHERE started_ms>?", (since,)).fetchone()[0]

    # A reset dated in the future would switch the cap off until then.
    if started_since(max(now_ms - DAY_MS, reset_ms if reset_ms <= now_ms else 0)) >= DAILY_CAP:
        return CAPPED
    if started_since(now_ms - LIMIT_MS):
        return "limit of one recovery per 30 minutes"
    return None


def prepare(db):
    db.execute(
        "CREATE TABLE IF NOT EXISTS mass_loss_recovery (incident TEXT PRIMARY KEY, "
        "detected_ms INTEGER NOT NULL, started_ms INTEGER, state TEXT NOT NULL, body TEXT NOT NULL)"
    )


def arm(db, incident, now_ms, leads):
    """Queue a recovery inside the caller's transaction, with the pre-loss lead list."""
    db.execute(
        "INSERT OR IGNORE INTO mass_loss_recovery VALUES (?,?,NULL,'pending',?)",
        (incident, now_ms, json.dumps({"leads": leads, "results": {}})),
    )


def ordered(leads):
    return sorted(leads, key=lambda lead: (
        bool(lead.get("extra")), lead["project"] != FIRST_PROJECT, lead["project"], lead["seat"]))


def running(processes, pid, started):
    return type(pid) is int and pid in processes and processes[pid][1] == started


def matches(lead, row):
    return (row["harness"], row["harness_session"], row["model"]) == (lead["harness"], lead["session"], lead["model"])


def returned(lead, surfaces):
    """True only if a new live process holds the saved harness, conversation and model."""
    try:
        row = surfaces.row(lead["seat"])
        return (
            row["tombstoned_at"] is None and matches(lead, row)
            and (row["pid"], row["proc_start"]) != (lead["pid"], lead["proc_start"])
            and running(surfaces.processes(), row["pid"], row["proc_start"])
        )
    except Exception:
        return False


def open_intent(lease, seat):
    """Desk's own message, with its clear command, while this seat's intent is unresolved."""
    try:
        lease.check_intent(seat)
    except Exception as error:
        return str(error) or "recovery intent unresolved"
    return None


def verdict(lead, surfaces, lease, *, what_if=False):
    """Return (action, reason, row): action is 'revive', 'running' or 'skip'."""
    row = surfaces.row(lead["seat"])
    if row is None:
        return "skip", "no registry record", None
    alive = row["tombstoned_at"] is None and running(surfaces.processes(), row["pid"], row["proc_start"])
    if alive and not what_if:
        return "running", "already running", row
    # Designations may have moved since the list was saved; unreadable means launch nothing.
    try:
        designations = surfaces.designations()
    except Exception as error:
        return "skip", f"project designations unreadable ({type(error).__name__}), so nothing is launched", row
    if lead.get("extra"):
        listed, problem = listed_extras(surfaces)
        if lead["seat"] not in listed:
            return "skip", problem or "no longer in the extra list", row
    elif (all(prime != lead["seat"] for _, prime in designations)
          and lead["seat"] not in listed_extras(surfaces)[0]):
        successor = dict(designations).get(lead["project"])
        return "skip", f"replaced as lead by {successor}" if successor else "no longer a lead", row
    if lead["harness"] == "claude":
        return "skip", "Claude-harness lead: a cold resume is a full-price re-read, Vaughan's choice", row
    if row["tombstoned_at"] is not None and row["tombstone_reason"] != "observed-dead":
        return "skip", f"retired on purpose ({str(row['tombstone_reason'])[:60]})", row
    missing = [name for name in ("session", "model", "pid", "proc_start", "tmux_session") if not lead.get(name)]
    if missing:
        return "skip", f"saved record incomplete ({', '.join(missing)})", row
    if row["harness_session"] != lead["session"]:
        return "skip", "its conversation changed after the snapshot", row
    if not matches(lead, row):
        return "skip", "its harness or model changed after the snapshot", row
    if lease is not None:
        try:
            lease.check_intent(lead["seat"])
        except Exception as error:
            if getattr(error, "code", None) == "inflight":
                return "skip", f"unresolved recovery intent from this boot: {error}", row
            return "skip", f"recovery intent unreadable ({error})", row
    if not alive:
        try:
            surfaces.check_recoverable(lead, row)
        except Exception as error:
            return "skip", str(error)[:120] or "not proven dead", row
    return "revive", "running now; shown as if lost" if alive else "", row


def labels(designations, seat, fallback):
    """Every project this seat is prime of, the one it is ordered by first."""
    names = [project for project, prime in designations if prime == seat]
    return ", ".join(sorted(names, key=lambda name: name != fallback)) or fallback


def absent_reason(row):
    """Why a designated prime is not in the saved list. Naming only: nobody is added to it."""
    if row is None:
        return "no registry record"
    if row["tombstoned_at"] is not None:
        if row["tombstone_reason"] != "observed-dead":
            return f"retired on purpose ({str(row['tombstone_reason'])[:60]})"
        return "not in the saved list: already down (observed-dead)"
    missing = [name for name in ("harness", "harness_session", "model", "pid", "proc_start") if not row.get(name)]
    if missing:
        return f"not in the saved list: record incomplete ({', '.join(missing)})"
    return "not in the saved list: not verified as running when it was saved"


def listed_extras(surfaces):
    try:
        return list(dict.fromkeys(surfaces.extras())), None
    except Exception as error:
        return [], f"extra list unreadable ({str(error)[:100] or type(error).__name__})"


def uncovered(leads, wanted, surfaces):
    """(name, seat, model, reason) for every (name, seat) wanted that the saved list does not cover."""
    saved = {lead["seat"] for lead in leads}
    missing = []
    for name, seat in wanted:
        if seat in saved:
            continue
        try:
            row = surfaces.row(seat)
            reason = absent_reason(row)
        except Exception as error:
            row, reason = None, f"registry unreadable ({type(error).__name__})"
        missing.append((name, seat, (row or {}).get("model"), reason))
    return missing


def unsaved_extras(leads, designations, surfaces):
    """Listed extras the saved list does not cover; a listed prime is already named as a lead."""
    listed, problem = listed_extras(surfaces)
    primes = {seat for _, seat in designations}
    return uncovered(leads, [("extra", seat) for seat in listed if seat not in primes], surfaces), problem


def designated(surfaces):
    try:
        return surfaces.designations(), None
    except Exception as error:
        return [], f"project designations unreadable ({type(error).__name__}); some projects may be unnamed"


def plan_lines(leads, surfaces, lease, *, what_if=False):
    designations, problem = designated(surfaces)
    lines, extra_lines = [], []

    def saved_line(target, lead):
        action, reason, row = verdict(lead, surfaces, lease, what_if=what_if)
        model = (row or {}).get("model") or lead.get("model")
        place = f"{lead.get('tmux_session')}:{lead.get('window')}"
        outcome = ("would return" + (f" ({reason})" if reason else "") if action == "revive"
                   else f"skipped: {reason}")
        target.append(
            f"{len(target) + 1}. {labels(designations, lead['seat'], lead['project'])} {lead['seat']} "
            f"{lead['harness']} model={model} conversation={lead.get('session')} tmux={place} -> {outcome}"
        )

    def unsaved_line(target, name, seat, model, reason):
        target.append(f"{len(target) + 1}. {name} {seat} model={model or 'unknown'} -> skipped: {reason}")

    for lead in ordered(leads):
        saved_line(extra_lines if lead.get("extra") else lines, lead)
    for missing in uncovered(leads, designations, surfaces):
        unsaved_line(lines, *missing)
    unsaved, extra_problem = unsaved_extras(leads, designations, surfaces)
    for missing in unsaved:
        unsaved_line(extra_lines, *missing)
    for seat in listed_extras(surfaces)[0]:
        if any(prime == seat for _, prime in designations):
            extra_lines.append(f"{len(extra_lines) + 1}. extra {seat} -> already counted as a lead above")
    lines = lines or ["no designated projects and no recorded leads"]
    lines += ["Extras:", *(extra_lines or ["none"])]
    lines += [note for note in (problem, extra_problem) if note]
    return lines


class Recovery:
    def __init__(self, db, outbox, surfaces, *, dry_run, log=lambda _: None):
        self.db = db
        self.outbox = outbox
        self.surfaces = surfaces
        self.dry_run = dry_run
        self.log = log
        self.failing = 0
        prepare(db)
        db.commit()

    def _rows(self, state):
        return [
            (incident, detected, started, json.loads(body)) for incident, detected, started, body in
            self.db.execute(
                "SELECT incident,detected_ms,started_ms,body FROM mass_loss_recovery "
                "WHERE state=? ORDER BY detected_ms,rowid", (state,)
            ).fetchall()
        ]

    def _save(self, incident, state, body, *, started=None, alerts=(), now_ms=0):
        with self.db:
            self.db.execute(
                "UPDATE mass_loss_recovery SET state=?,body=?,started_ms=COALESCE(?,started_ms) "
                "WHERE incident=?", (state, json.dumps(body), started, incident),
            )
            for alert in alerts:
                self.outbox._enqueue(alert, now_ms=now_ms)

    def tick(self):
        """Run every step even if one fails; a failure that repeats is alerted once."""
        failures = []
        for step in (lambda: self._each("launching", self._resume),
                     lambda: self._each("proving", self._prove),
                     lambda: self._each("reported", self._late), self._begin):
            try:
                step()
            except Exception as error:
                failures.append(error)
        if not failures:
            self.failing = 0
            return
        self.failing += 1
        if self.failing == 3:
            now = self.surfaces.now_ms()
            self.outbox.enqueue(Alert(
                f"recovery-failing-{now}", "recovery", (),
                detail=f"lead recovery is failing ({type(failures[0]).__name__}: {str(failures[0])[:200]}); "
                       "some leads may not be back or reported",
            ), now_ms=now)
        raise failures[0]

    def _each(self, state, step):
        """One broken incident must not hide the ones after it."""
        failure = None
        for incident, _, started, body in self._rows(state):
            try:
                step(incident, started, body)
            except Exception as error:
                failure = failure or error
        if failure:
            raise failure

    def _resume(self, incident, started, body):
        """A launching row seen here was interrupted: its attempts are spent."""
        for lead in body["leads"]:
            result = body["results"].get(lead["seat"])
            if result is None:
                body["results"][lead["seat"]] = {
                    "status": "skipped", "reason": "watcher restarted before its attempt"}
            elif result["status"] == "attempting":
                result.update(status="launched", reason="watcher restarted mid-launch; unverified")
        self._recheck_intents(body)
        self._save(incident, "proving", body)

    def _recheck_intents(self, body):
        """After a restart, name intents Desk still holds; keep the note if Desk cannot be asked."""
        flagged = [(seat, result) for seat, result in body["results"].items() if result.get("intent")]
        if not flagged:
            return
        sessions = {lead["seat"]: lead["session"] for lead in body["leads"]}
        try:
            with self.surfaces.lock() as lease:
                for seat, result in flagged:
                    result["intent"] = open_intent(lease, seat)
                    # Time has passed: the open intent may now be a later attempt's.
                    try:
                        lease.check_intent(seat)
                    except Exception as error:
                        if (getattr(error, "code", None) == "inflight"
                                and (error.token, error.session) != (result.get("token"), sessions.get(seat))):
                            result["intent"] = NOT_OURS
        except Exception as error:
            self.log(f"recovery intents not rechecked: {error}")

    def _begin(self):
        pending = self._rows("pending")
        if not pending or self.surfaces.now_ms() - pending[0][1] < SETTLE_MS:
            return
        incident, detected, _, body = pending[0]
        merged = {lead["seat"]: lead for lead in body["leads"]}
        for other, _, _, more in pending[1:]:
            merged.update({lead["seat"]: lead for lead in more["leads"]})
        body["leads"] = ordered(merged.values())
        # Widen this incident before retiring the others: a crash in between must lose no lead.
        self._save(incident, "pending", body)
        for other, _, _, more in pending[1:]:
            self._save(other, "merged", more)
        if self.dry_run:
            self._dry_run(incident, body)
            return
        now = self.surfaces.now_ms()
        # A job left over from a long watcher outage is stale: people have moved on.
        if now - detected >= GIVE_UP_MS:
            self._abandon(incident, body, "not started within 30 minutes of detection")
            return
        limit = limit_reason(self.db, now, self.surfaces.cap_reset_ms())
        if limit:
            if limit == CAPPED:
                limit += f". No more until 24 hours pass, or reset with: {self.surfaces.cap_reset_hint()}"
            self._abandon(incident, body, limit)
            return
        if not body["leads"]:
            self._abandon(incident, body, "no recorded leads")
            return
        try:
            with self.surfaces.lock() as lease:
                body["warnings"] = list(lease.check_clear() or [])
                for warning in body["warnings"]:
                    self.log(f"recovery {incident} Desk warning: {warning}")
                lease.validate_intents()
                if not self.surfaces.healthy():
                    raise RuntimeError("the pij daemon is not answering")
                self._launch(incident, body, lease)
        except Exception as error:
            state = self.db.execute(
                "SELECT state FROM mass_loss_recovery WHERE incident=?", (incident,)).fetchone()[0]
            if state != "pending":
                raise
            self.log(f"recovery {incident} waiting: {error}")
            if self.surfaces.now_ms() - detected >= GIVE_UP_MS:
                self._abandon(incident, body, f"blocked for 30 minutes: {str(error)[:120]}")
            return
        for incident, _, started, body in self._rows("proving"):
            self._prove(incident, started, body)

    def _dry_run(self, incident, body):
        try:
            with self.surfaces.lock() as lease:
                lines = plan_lines(body["leads"], self.surfaces, lease)
        except Exception as error:
            lines = [f"intents not checked ({error})", *plan_lines(body["leads"], self.surfaces, None)]
        for line in lines:
            self.log(f"recovery {incident} dry-run: {line}")
        self._save(incident, "done", body)

    def _abandon(self, incident, body, reason):
        for lead in body["leads"]:
            body["results"][lead["seat"]] = {"status": "skipped", "reason": reason}
        self._finish(incident, body, note=reason)

    def _launch(self, incident, body, lease):
        results = body["results"]
        started = self.surfaces.now_ms()
        self._save(incident, "launching", body, started=started)
        chosen = []
        for lead in body["leads"]:
            try:
                action, reason, row = verdict(lead, self.surfaces, lease)
            except Exception as error:
                action, reason, row = "skip", f"could not be checked ({str(error)[:100]})", None
            if action == "revive":
                chosen.append((lead, row))
            else:
                results[lead["seat"]] = {"status": "running" if action == "running" else "skipped",
                                         "reason": reason}
        blocked = None
        if chosen:
            try:
                if not self.surfaces.tmux_running():
                    lease.start_if_absent()
            except Exception as error:
                blocked = f"tmux is gone and could not be started ({str(error)[:100]})"
        launched = []
        for lead, row in chosen:
            seat = lead["seat"]
            if blocked:
                results[seat] = {"status": "skipped", "reason": blocked}
                continue
            try:
                # Re-read just before the attempt: a person or Desk may have acted since.
                action, reason, row = verdict(lead, self.surfaces, lease)
                if action != "revive":
                    results[seat] = {"status": "running" if action == "running" else "skipped",
                                     "reason": reason}
                    continue
                # Desk's guards again: nothing is changed if a hold or pending restart appeared.
                lease.check_clear()
                self.surfaces.ensure_session(lead["tmux_session"])
                # Recorded before Desk is asked, so a crash in between cannot hide an intent.
                results[seat] = {"status": "attempting", "reason": "", "intent": "intent may be open"}
                self._save(incident, "launching", body)
                token = lease.begin_intent(seat, lead["session"], "fleet-watch recovery")
                results[seat]["token"] = token
                self._save(incident, "launching", body)
            except Exception as error:
                # Desk can save the intent and still fail, so ask rather than assume none.
                results[seat] = {"status": "skipped", "reason": str(error)[:120],
                                 "intent": open_intent(lease, seat)}
                continue
            try:
                self.surfaces.revive(seat, lead["tmux_session"], lead.get("window"))
                results[seat].update(status="launched")
                launched.append((lead, token))
            except Refused as error:
                results[seat].update(status="skipped", reason=f"daemon refused: {str(error)[:120]}")
                self._close_intent(lease, seat, token, "refused", results[seat])
            except Exception as error:
                results[seat].update(status="launched",
                                     reason=f"revive outcome uncertain ({type(error).__name__})")
                launched.append((lead, token))
            self._save(incident, "launching", body)
            self.surfaces.sleep(SPACING_S)
        self._verify(lease, launched, results)
        for seat, result in results.items():
            if result.get("intent"):
                result["intent"] = open_intent(lease, seat)
        self._save(incident, "proving", body)

    def _close_intent(self, lease, seat, token, outcome, result):
        try:
            lease.finish_intent(seat, token, outcome)
        except Exception as error:
            self.log(f"recovery intent for {seat} left open: {error}")
        else:
            result["intent"] = None

    def _verify(self, lease, launched, results):
        waiting = list(launched)
        deadline = self.surfaces.now_ms() + BIND_S * 1000
        while waiting:
            for item in list(waiting):
                lead, token = item
                if returned(lead, self.surfaces):
                    result = results[lead["seat"]]
                    self._close_intent(lease, lead["seat"], token, "bound", result)
                    result["reason"] = ""
                    waiting.remove(item)
            if not waiting or self.surfaces.now_ms() >= deadline:
                break
            self.surfaces.sleep(3)
        for lead, _ in waiting:
            results[lead["seat"]]["reason"] = results[lead["seat"]]["reason"] or "new process not verified"

    def _reported(self, seat, incident, since):
        try:
            return self.surfaces.reported(seat, incident, since)
        except Exception as error:
            self.log(f"recovery report check failed: {type(error).__name__}")
            return False

    def _prove(self, incident, started, body):
        results = body["results"]
        for seat, result in results.items():
            if result["status"] == "launched" and not result.get("sent_ms"):
                text = MESSAGE.format(incident=incident)
                children = [
                    lead["seat"] for lead in body["leads"]
                    if lead.get("extra") and lead.get("parent") == seat
                    and (results[lead["seat"]]["status"] != "skipped" or results[lead["seat"]].get("intent"))
                ]
                if children:
                    text += (f" The watcher is already bringing back {', '.join(children)}: "
                             "do not revive or respawn them yourself.")
                try:
                    self.surfaces.send(seat, f"fleet-watch-{incident}-{seat}", text)
                    result["sent_ms"] = self.surfaces.now_ms()
                    self._save(incident, "proving", body)
                except Exception as error:
                    self.log(f"recovery message to {seat} not accepted: {type(error).__name__}")
        now = self.surfaces.now_ms()
        waiting = False
        leads = {lead["seat"]: lead for lead in body["leads"]}
        for seat, result in results.items():
            if result["status"] != "launched":
                continue
            reported = self._reported(seat, incident, started)
            if reported and returned(leads[seat], self.surfaces):
                result["status"] = "back"
                self._reconcile(leads[seat], result)
            elif now - (result.get("sent_ms") or started) >= PROOF_MS:
                if reported:
                    why = "reported, but the running seat does not match its saved harness, conversation or model"
                elif result.get("sent_ms"):
                    why = "no turn within 15 minutes of the message"
                else:
                    why = "the message was never accepted"
                result.update(status="stuck", reason="; ".join(filter(None, (result["reason"], why))))
            else:
                waiting = True
        if waiting:
            self._save(incident, "proving", body)
        else:
            self._finish(incident, body)

    def _reconcile(self, lead, result):
        """A lead that proved itself after the bind wait: close its intent so it can be recovered again."""
        if not result.get("intent"):
            return
        result["tried_ms"] = self.surfaces.now_ms()
        seat = lead["seat"]
        try:
            with self.surfaces.lock() as lease:
                lease.check_clear()
                lease.validate_intents()
                try:
                    lease.check_intent(seat)
                except Exception as error:
                    if getattr(error, "code", None) != "inflight":
                        raise
                    # A later incident may hold this seat now; only our own token may be closed.
                    if (error.token, error.session) != (result.get("token"), lead["session"]):
                        result["intent"] = NOT_OURS
                        return
                    if not returned(lead, self.surfaces):
                        return
                    lease.finish_intent(seat, error.token, "bound")
            result["intent"] = None
        except Exception as error:
            self.log(f"recovery intent for {seat} left open: {error}")

    def _finish(self, incident, body, *, note=None):
        results = body["results"]
        designations, problem = designated(self.surfaces)
        unsaved, extra_problem = unsaved_extras(body["leads"], designations, self.surfaces)
        uncovered_names = [*uncovered(body["leads"], designations, self.surfaces), *unsaved]
        extra_notes = [text for text in (problem, extra_problem) if text]

        def build(reasons):
            return self._groups(body, designations, uncovered_names, note, extra_notes, reasons)

        detail = build(True)
        if len(detail) > ROOM:
            # Every name matters more than any reason; the reasons stay in the log.
            self.log(f"recovery {incident} full report: {detail}")
            detail = f"{build(False)}. Reasons are in the watcher log"
        # A name outside the alert grammar stays in the text, so it cannot stop the whole alert.
        alert = Alert(incident, "recovery", tuple(sorted(
            lead["seat"] for lead in body["leads"] if SEAT.fullmatch(lead["seat"]))), detail=detail)
        self._save(incident, "reported" if unfinished(results) else "done", body,
                   alerts=(alert,), now_ms=self.surfaces.now_ms())

    @staticmethod
    def _groups(body, designations, uncovered_names, note, extra_notes, reasons):
        results = body["results"]
        groups = []
        # What needs a person comes first, so a long list is only ever cut at the good news.
        for status, title in (("stuck", "STUCK"), ("skipped", "skipped"), ("back", "back"),
                              ("running", "already running, not touched")):
            names = []
            for lead in body["leads"]:
                result = results.get(lead["seat"])
                if result and result["status"] == status:
                    reason = result["reason"] if status in ("stuck", "skipped") and not note else ""
                    name = labels(designations, lead["seat"], lead["project"])
                    notes = "; ".join(filter(None, (reason, result.get("intent"))))
                    names.append(f"{name} {lead['seat']}" + (f" ({notes})" if notes and reasons else ""))
            if status == "skipped":
                names += [f"{name} {seat}" + (f" ({reason})" if reasons else "")
                          for name, seat, _, reason in uncovered_names]
            if names:
                groups.append(f"{title} {len(names)}: {', '.join(names)}")
        if note:
            groups.insert(0, f"no leads revived: {note}")
        if body.get("warnings"):
            groups.append(f"Desk warnings: {', '.join(body['warnings'])}")
        return ". ".join(groups + extra_notes) or "no recorded leads"

    def _late(self, incident, started, body):
        for lead in body["leads"]:
            seat = lead["seat"]
            result = body["results"].get(seat)
            if not result or result["status"] not in ("stuck", "back"):
                continue
            if result["status"] == "back":
                # Another attempt's intent is never ours to close; retry our own every 5 minutes.
                if (result.get("intent") not in (None, NOT_OURS)
                        and self.surfaces.now_ms() - result.get("tried_ms", 0) >= RETRY_MS
                        and returned(lead, self.surfaces)):
                    self._reconcile(lead, result)
                    self._save(incident, "reported", body)
            elif self._reported(seat, incident, started) and returned(lead, self.surfaces):
                result["status"] = "back"
                self._reconcile(lead, result)
                alert = Alert(
                    re.sub(r"[^a-zA-Z0-9_.-]", "-", f"{incident}-{seat}")[:63], "late",
                    (seat,) if SEAT.fullmatch(seat) else (),
                    detail=f"late, now back: {lead['project']} {seat}"
                    + (f" ({result['intent']})" if result.get("intent") else ""))
                self._save(incident, "reported", body, alerts=(alert,), now_ms=self.surfaces.now_ms())
        if not unfinished(body["results"]) or self.surfaces.now_ms() - started >= LATE_MS:
            self._save(incident, "done", body)
