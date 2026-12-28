"""Alert-only monitor state machine, independent of OS and transport adapters."""

import json
import sqlite3
import uuid

from mass_loss_detector import (
    AbsenceObservation,
    Death,
    Decision,
    Lead,
    LeadSnapshot,
    confirmed_absences,
    detect,
    refresh_leads,
)
from mass_loss_outbox import Alert, Outbox


class Monitor:
    def __init__(self, db: sqlite3.Connection):
        self.db = db
        self.outbox = Outbox(db)
        db.execute("CREATE TABLE IF NOT EXISTS mass_loss_state (id INTEGER PRIMARY KEY CHECK(id=1), body TEXT NOT NULL)")
        db.execute("CREATE TABLE IF NOT EXISTS mass_loss_faults (component TEXT PRIMARY KEY, incident TEXT NOT NULL)")
        db.commit()

    def fault(self, component, active, now_ms):
        with self.db:
            row = self.db.execute(
                "SELECT incident FROM mass_loss_faults WHERE component=?", (component,)
            ).fetchone()
            if active:
                incident = row[0] if row else f"{component}-{uuid.uuid4().hex[:12]}"
                self.db.execute(
                    "INSERT OR IGNORE INTO mass_loss_faults VALUES (?,?)", (component, incident)
                )
                self.outbox._enqueue(Alert(incident, "uncertain", ()), now_ms=now_ms)
            elif row:
                self.outbox._enqueue(Alert(row[0], "outcome", ()), now_ms=now_ms)
                self.db.execute("DELETE FROM mass_loss_faults WHERE component=?", (component,))

    def _load(self):
        row = self.db.execute("SELECT body FROM mass_loss_state WHERE id=1").fetchone()
        return json.loads(row[0]) if row else None

    def _save(self, state, *, alert=None, now_ms=0):
        with self.db:
            self.db.execute(
                "INSERT INTO mass_loss_state VALUES (1, ?) "
                "ON CONFLICT(id) DO UPDATE SET body=excluded.body",
                (json.dumps(state, separators=(",", ":")),),
            )
            if alert is not None:
                self.outbox._enqueue(alert, now_ms=now_ms)

    def check(
        self, *, now_ms, alive, absent, deaths, leads, complete, hold_until_ms=None
    ):
        """One check; observations must already have been independently verified."""
        state = self._load()
        if hold_until_ms is not None and hold_until_ms > now_ms:
            if state is not None:
                state["hold_cutoff"] = max(state.get("hold_cutoff", 0), hold_until_ms)
                state["held"] = True
                state["prior_absent"] = {}
                state["deaths"] = []
                self._save(state)
            return Decision.HOLD
        if state is None:
            snapshot = None
            if complete and alive:
                try:
                    snapshot = refresh_leads(None, leads, now_ms=now_ms, evidence_complete=True)
                except ValueError:
                    pass
            state = {
                "at": now_ms,
                "baseline": sorted(alive) if snapshot else [],
                "leads": [vars(lead) for lead in snapshot.leads] if snapshot else [],
                "prior_absent": {},
                "deaths": [],
                "hold_cutoff": 0,
                "held": False,
                "baseline_at": now_ms,
                "incident": None if snapshot else {
                    "id": uuid.uuid4().hex[:12], "seats": [], "kind": "uncertain",
                },
            }
            if state["incident"]:
                self._save(state, alert=Alert(state["incident"]["id"], "uncertain", ()), now_ms=now_ms)
                return Decision.UNCERTAIN
            self._save(state)
            return Decision.CLEAR
        if state.get("held"):
            early_end = now_ms < state["hold_cutoff"]
            state["hold_cutoff"] = min(state["hold_cutoff"], now_ms)
            state["held"] = False
            if early_end:
                complete = False
        if not state["baseline"] and complete and alive:
            try:
                snapshot = refresh_leads(None, leads, now_ms=now_ms, evidence_complete=True)
            except ValueError:
                pass
            else:
                state["at"] = now_ms
                state["baseline_at"] = now_ms
                state["baseline"] = sorted(alive)
                state["leads"] = [vars(lead) for lead in snapshot.leads]
                incident = state["incident"]
                state["incident"] = None
                self._save(
                    state,
                    alert=Alert(incident["id"], "outcome", ()) if incident else None,
                    now_ms=now_ms,
                )
                return Decision.CLEAR
        if now_ms < state["at"]:
            complete = False

        prior = AbsenceObservation(
            state["at"],
            {seat: tuple(identity) for seat, identity in state["prior_absent"].items()},
            True,
        )
        current = AbsenceObservation(now_ms, absent, complete)
        stored = [Death(**event) for event in state["deaths"]]
        if complete and now_ms > state["at"]:
            stored.extend(confirmed_absences(prior, current))
            stored.extend(
                death for death in deaths
                if death.at_ms > max(state.get("hold_cutoff", 0), state["baseline_at"])
            )
        stored = [death for death in stored if now_ms - 300_000 < death.at_ms <= now_ms]
        unique = {(death.seat, death.at_ms, death.reason): death for death in stored}
        result = detect(
            now_ms=now_ms,
            baseline=frozenset(state["baseline"]),
            deaths=tuple(unique.values()),
            evidence_complete=complete,
        )
        if complete:
            state["at"] = now_ms
            state["prior_absent"] = {seat: list(identity) for seat, identity in absent.items()}
            state["deaths"] = [vars(death) for death in unique.values()]
            if result.decision == Decision.CLEAR and not absent and not stored:
                previous = LeadSnapshot(
                    state["at"], tuple(Lead(**lead) for lead in state["leads"])
                )
                try:
                    refreshed = refresh_leads(previous, leads, now_ms=now_ms, evidence_complete=True)
                    state["leads"] = [vars(lead) for lead in refreshed.leads]
                    state["baseline"] = sorted(alive)
                    state["baseline_at"] = now_ms
                except ValueError:
                    result = type(result)(Decision.UNCERTAIN, alert=True)
        alert = None
        if result.decision == Decision.MASS_LOSS and (
            state["incident"] is None or state["incident"]["kind"] != "mass-loss"
        ):
            state["incident"] = {
                "id": uuid.uuid4().hex[:12], "seats": list(result.seats), "kind": "mass-loss",
            }
        elif result.decision == Decision.UNCERTAIN and state["incident"] is None:
            state["incident"] = {"id": uuid.uuid4().hex[:12], "seats": [], "kind": "uncertain"}
        elif (
            result.decision == Decision.CLEAR
            and state["incident"] is not None
            and not absent
            and not stored
        ):
            incident = state["incident"]
            alert = Alert(incident["id"], "outcome", tuple(incident["seats"]))
            state["incident"] = None
        incident = state["incident"]
        if incident:
            alert = Alert(incident["id"], "uncertain" if incident["kind"] == "uncertain" else "detected",
                          tuple(incident["seats"]))
        self._save(state, alert=alert, now_ms=now_ms)
        return result.decision
