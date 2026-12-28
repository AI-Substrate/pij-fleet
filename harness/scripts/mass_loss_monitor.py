"""Durable per-seat evidence and alert-only incident handling."""

import json
import sqlite3
import uuid
from dataclasses import replace

from mass_loss_detector import Decision
from mass_loss_outbox import Alert, Outbox
from mass_loss_recovery import arm, limit_reason, prepare

RETURNING = "Leads are being brought back now. Please don't reopen them by hand until the next message."


class Monitor:
    def __init__(self, db: sqlite3.Connection, *, arm_recovery=False):
        self.db = db
        self.arm_recovery = arm_recovery
        self.cap_reset_ms = lambda: 0
        self.outbox = Outbox(db)
        prepare(db)
        db.execute("CREATE TABLE IF NOT EXISTS mass_loss_state (id INTEGER PRIMARY KEY CHECK(id=1), body TEXT NOT NULL)")
        db.execute("CREATE TABLE IF NOT EXISTS mass_loss_faults (component TEXT PRIMARY KEY, incident TEXT NOT NULL)")
        db.execute("CREATE TABLE IF NOT EXISTS mass_loss_probes (component TEXT PRIMARY KEY, first_ms INTEGER, failures INTEGER)")
        db.commit()

    def fault(self, component, active, now_ms, *, outcome=True):
        with self.db:
            row = self.db.execute(
                "SELECT incident FROM mass_loss_faults WHERE component=?", (component,)
            ).fetchone()
            if active:
                incident = row[0] if row else f"{component}-{uuid.uuid4().hex[:12]}"
                self.db.execute("INSERT OR IGNORE INTO mass_loss_faults VALUES (?,?)", (component, incident))
                self.outbox._enqueue(Alert(incident, "uncertain", ()), now_ms=now_ms)
            elif row:
                if outcome:
                    self.outbox._enqueue(Alert(row[0], "outcome", ()), now_ms=now_ms)
                self.db.execute("DELETE FROM mass_loss_faults WHERE component=?", (component,))

    def daemon_probe(self, healthy, now_ms, *, held=False):
        if held or healthy:
            with self.db:
                self.db.execute("DELETE FROM mass_loss_probes WHERE component='daemon'")
            if healthy and not held:
                self.fault("daemon", False, now_ms)
            return
        with self.db:
            self.db.execute(
                "INSERT INTO mass_loss_probes VALUES ('daemon',?,1) "
                "ON CONFLICT(component) DO UPDATE SET failures=failures+1",
                (now_ms,),
            )
            first, count = self.db.execute(
                "SELECT first_ms,failures FROM mass_loss_probes WHERE component='daemon'"
            ).fetchone()
        if count >= 3 and now_ms - first >= 180_000:
            self.fault("daemon", True, now_ms)

    def observer_probe(self, healthy, now_ms):
        if healthy:
            with self.db:
                self.db.execute("DELETE FROM mass_loss_probes WHERE component='observer'")
            self.fault("observer", False, now_ms)
            return
        with self.db:
            self.db.execute(
                "INSERT INTO mass_loss_probes VALUES ('observer',?,1) "
                "ON CONFLICT(component) DO UPDATE SET failures=failures+1",
                (now_ms,),
            )
            first, count = self.db.execute(
                "SELECT first_ms,failures FROM mass_loss_probes WHERE component='observer'"
            ).fetchone()
        if count >= 2 and now_ms - first >= 60_000:
            self.fault("observer", True, now_ms)

    def _load(self):
        row = self.db.execute("SELECT body FROM mass_loss_state WHERE id=1").fetchone()
        return json.loads(row[0]) if row else None

    def event_since(self, now_ms):
        state = self._load()
        return state["at"] if state else now_ms

    def identities(self):
        state = self._load()
        return state.get("identities", {}) if state else {}

    def _save(self, state, *, alerts=(), now_ms=0, recover=()):
        with self.db:
            self.db.execute(
                "INSERT INTO mass_loss_state VALUES (1, ?) "
                "ON CONFLICT(id) DO UPDATE SET body=excluded.body",
                (json.dumps(state, separators=(",", ":")),),
            )
            for alert in alerts:
                self.outbox._enqueue(alert, now_ms=now_ms)
            for incident, leads in recover:
                arm(self.db, incident, now_ms, leads)

    @staticmethod
    def _batches(records):
        """Find bursts at their original timestamps, including late observations."""
        records = sorted(records, key=lambda item: (item["at"], item["seat"]))
        alerts = []
        while records:
            matched = None
            for point in sorted({item["at"] for item in records}):
                window = [item for item in records if point - 300_000 < item["at"] <= point]
                minute = {item["seat"] for item in window if point - 60_000 < item["at"]}
                seats = {item["seat"] for item in window}
                size = max((item["baseline"] for item in window), default=0)
                if len(minute) >= 10 or (len(seats) >= 5 and len(seats) * 5 >= size):
                    matched = point
                    break
            if matched is None:
                break
            source = next(item.get("source") for item in records if item["at"] == matched)
            selected = [item for item in records if matched - 300_000 < item["at"] <= matched + 60_000
                        and (item["at"] <= matched or item.get("source") == source)]
            selected_seats = {item["seat"] for item in selected}
            alerts.append(Alert(
                uuid.uuid4().hex[:12], "detected", tuple(sorted(selected_seats)),
                min(item["at"] for item in selected),
                any(item.get("after_restart", False) for item in selected),
            ))
            records = [item for item in records if item not in selected]
        return alerts, records

    def check(
        self, *, now_ms, alive, absent, deaths, leads, complete, hold_until_ms=None,
        hold_start_ms=None, boot_id=None, tmux_missing=False, unknown=frozenset(), identities=None,
        designated=None,
    ):
        state = self._load()
        if state is None:
            held = hold_until_ms is not None and hold_until_ms > now_ms
            state = {
                "at": now_ms, "baseline": sorted(alive) if complete else [], "prior_absent": {},
                "pending": [], "holds": [[hold_start_ms if hold_start_ms is not None else now_ms, hold_until_ms]] if held else [], "held": held, "boot_id": boot_id,
                "restart_pending": False, "unknown_since": {}, "loss_snapshots": {},
                "held_down": {}, "hold_ended": None,
                "leads": [vars(lead) for lead in leads],
                "identities": {seat: list(identity) for seat, identity in (identities or {}).items()
                               if seat in alive} if complete else {},
            }
            if not complete or not alive:
                alert = Alert(uuid.uuid4().hex[:12], "uncertain", ())
                self._save(state, alerts=(alert,), now_ms=now_ms)
                return Decision.UNCERTAIN
            self._save(state)
            return Decision.HOLD if held else Decision.CLEAR

        if now_ms < state["at"]:
            self.fault("clock", True, now_ms)
            return Decision.UNCERTAIN
        self.fault("clock", False, now_ms)
        baseline = set(state["baseline"])
        before = set(baseline) | set(state.get("held_down", {}))
        pending = state.get("pending", [])
        holds = state.get("holds", [])
        held = hold_until_ms is not None and hold_until_ms > now_ms
        if held:
            start = now_ms if hold_start_ms is None else hold_start_ms
            if not holds or holds[-1][1] <= state["at"]:
                holds.append([start, hold_until_ms])
            else:
                holds[-1] = [min(holds[-1][0], start), max(holds[-1][1], hold_until_ms)]
        elif state.get("held") and holds:
            holds[-1][1] = min(holds[-1][1], now_ms)
        state["held"] = held
        if boot_id and state.get("boot_id") and boot_id != state["boot_id"]:
            state["restart_pending"] = True
        if boot_id:
            state["boot_id"] = boot_id
        old_unknown = state.get("unknown_since", {})
        unknown_since = {seat: old_unknown.get(seat, now_ms) for seat in set(unknown) - set(alive)}
        lead_cache = {lead["seat"]: lead for lead in state.get("leads", [])}
        # The saved list follows the designations: it is only kept as it was when they were not read.
        current = {lead.seat for lead in leads}
        for seat, lead in list(lead_cache.items()):
            if lead.get("extra"):
                stale = seat in alive and seat not in current
            else:
                stale = complete and designated is not None and seat not in designated
            if stale:
                del lead_cache[seat]
        for lead in leads:
            old = lead_cache.get(lead.seat)
            # The same process briefly showing no model or conversation keeps what was recorded.
            if (old and not (lead.session and lead.model) and old.get("session") and old.get("model")
                    and (old.get("pid"), old.get("proc_start")) == (lead.pid, lead.proc_start)
                    and old.get("extra", False) == lead.extra):
                continue
            lead_cache[lead.seat] = vars(lead)

        def in_hold(at):
            return any(start <= at < end for start, end in holds)

        previous = state.get("prior_absent", {})
        held_down = state.get("held_down", {})
        for seat in alive:
            held_down.pop(seat, None)
        current = {}
        facts = []
        for seat, identity in absent.items():
            identity = list(identity)
            previous_seat = previous.get(seat)
            if held and seat in baseline:
                held_down.setdefault(seat, {"at": now_ms, "confirmed": False})
            if (previous_seat and previous_seat["identity"] == identity
                    and now_ms - previous_seat["at"] >= 60_000):
                facts.append((now_ms, seat, "observed-dead", "absence"))
            current[seat] = {"identity": identity, "at": previous_seat["at"] if previous_seat and previous_seat["identity"] == identity else now_ms}
        facts.extend((death.at_ms, death.seat, death.reason, "tombstone") for death in deaths
                     if state["at"] < death.at_ms <= now_ms)
        newly_dead = set()
        for at, seat, reason, source in sorted(facts):
            if seat not in baseline:
                continue
            if reason == "observed-dead" and (in_hold(at) or seat in held_down):
                if seat not in alive:
                    prior = held_down.setdefault(seat, {"at": at, "confirmed": False})
                    prior["at"] = min(prior["at"], at)
                    prior["confirmed"] = True
                continue
            if reason == "observed-dead":
                expired_unknown = {name for name, since in unknown_since.items() if at - since >= 120_000}
                recent = sum(1 for item in pending if at - 300_000 < item["at"] <= at)
                pending.append({
                    "seat": seat, "at": at, "baseline": len(baseline - expired_unknown) + recent,
                    "after_restart": state.get("restart_pending", False),
                    "source": source,
                })
                newly_dead.add(seat)
            elif reason != "observed-dead":
                lead_cache.pop(seat, None)
                held_down.pop(seat, None)
            baseline.remove(seat)
        if held or not held_down:
            state["hold_ended"] = None
        elif state.get("hold_ended") is None:
            state["hold_ended"] = now_ms
        since_hold = now_ms - state["hold_ended"] if state["hold_ended"] is not None else 0
        for seat, evidence in list(held_down.items()):
            confirmed = evidence["confirmed"] and seat not in unknown
            # Still unproven long after the hold, or across repeated holds, is a loss.
            if not (since_hold >= (300_000 if confirmed else 900_000)
                    or now_ms - evidence["at"] >= 2_700_000):
                continue
            pending.append({
                "seat": seat, "at": evidence["at"], "baseline": len(baseline),
                "after_restart": True, "source": "hold",
            })
            newly_dead.add(seat)
            baseline.discard(seat)
            del held_down[seat]
        state["held_down"] = held_down
        if complete:
            baseline.update(set(alive) - newly_dead)
        alerts, pending = self._batches(pending)
        recover = []
        if alerts:
            state["restart_pending"] = False
            snapshots = state.setdefault("loss_snapshots", {})
            for index, alert in enumerate(alerts):
                snapshots[alert.incident] = [lead_cache[seat] for seat in alert.seats if seat in lead_cache]
                if self.arm_recovery:
                    # Every lead not yet counted as lost, so one that drops a moment later is not missed.
                    wanted = before | set(alert.seats)
                    lost = [lead for seat, lead in lead_cache.items() if seat in wanted]
                    recover.append((alert.incident, lost))
                    if snapshots[alert.incident] and limit_reason(self.db, now_ms, self.cap_reset_ms()) is None:
                        alerts[index] = replace(alert, detail=RETURNING)
        pending = [item for item in pending if item["at"] > now_ms - 300_000]
        state.update({"baseline": sorted(baseline), "pending": pending})
        if complete:
            known = state.get("identities", {})
            known.update({seat: list(identity) for seat, identity in (identities or {}).items() if seat in alive})
            state.update({
                "at": now_ms,
                "prior_absent": current, "holds": [window for window in holds if window[1] > now_ms],
                "unknown_since": unknown_since,
                "leads": list(lead_cache.values()),
                "identities": {seat: identity for seat, identity in known.items() if seat in baseline},
            })
        self._save(state, alerts=alerts, now_ms=now_ms, recover=recover)
        if alerts:
            return Decision.MASS_LOSS
        if held:
            return Decision.HOLD
        return Decision.CLEAR if complete else Decision.UNCERTAIN
