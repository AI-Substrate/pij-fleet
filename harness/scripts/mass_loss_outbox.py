"""Durable alert queue; transports are injected and never depend on pij."""

import json
import re
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Protocol

SEAT = re.compile(r"pij-[a-z0-9]+(?:-[a-z0-9]+)*\Z")
KEY = re.compile(r"[a-zA-Z0-9_.-]{1,63}\Z")
CHANNELS = ("outpost", "telegram")


@dataclass(frozen=True)
class Alert:
    incident: str
    stage: str
    seats: tuple[str, ...]

    def __post_init__(self):
        if not KEY.fullmatch(self.incident):
            raise ValueError("invalid incident key")
        if self.stage not in ("detected", "outcome", "uncertain"):
            raise ValueError("invalid alert stage")
        if any(not SEAT.fullmatch(seat) for seat in self.seats):
            raise ValueError("invalid seat")
        if len(set(self.seats)) != len(self.seats):
            raise ValueError("duplicate seat")

    def text(self, *, repeat: bool):
        prefix = "repeat " if repeat else ""
        detail = {
            "detected": "mass loss detected",
            "uncertain": "monitoring evidence unavailable or invalid",
            "outcome": "alert condition cleared; recovery unverified and not attempted",
        }[self.stage]
        return f"{prefix}Fleet {self.incident} {self.stage}: {detail}; {len(self.seats)} seats: {', '.join(self.seats)}"


class Transport(Protocol):
    def send(self, alert: Alert, *, repeat: bool) -> str: ...


class Rejected(Exception):
    """A definite rejection that must not be retried."""


class RetryAfter(Exception):
    def __init__(self, milliseconds: int):
        self.milliseconds = milliseconds


class Outbox:
    def __init__(self, connection: sqlite3.Connection):
        self.db = connection
        self.db.execute(
            """CREATE TABLE IF NOT EXISTS mass_loss_alerts (
              incident TEXT NOT NULL, stage TEXT NOT NULL, channel TEXT NOT NULL,
              seats TEXT NOT NULL, state TEXT NOT NULL, receipt TEXT,
              attempts INTEGER NOT NULL DEFAULT 0, next_attempt_ms INTEGER NOT NULL DEFAULT 0,
              created_at_ms INTEGER NOT NULL,
              PRIMARY KEY (incident, stage, channel)
            )"""
        )
        self.db.execute(
            "CREATE TABLE IF NOT EXISTS mass_loss_local_notices "
            "(incident TEXT NOT NULL, stage TEXT NOT NULL, PRIMARY KEY (incident,stage))"
        )
        self.db.commit()

    def enqueue(self, alert: Alert, *, now_ms: int = 0):
        with self.db:
            self._enqueue(alert, now_ms=now_ms)

    def _enqueue(self, alert: Alert, *, now_ms: int):
        seats = json.dumps(sorted(alert.seats), separators=(",", ":"))
        for channel in CHANNELS:
            old = self.db.execute(
                "SELECT seats FROM mass_loss_alerts WHERE incident=? AND stage=? AND channel=?",
                (alert.incident, alert.stage, channel),
            ).fetchone()
            if old is not None and old[0] != seats:
                raise ValueError("incident stage already has a different alert")
            self.db.execute(
                "INSERT OR IGNORE INTO mass_loss_alerts "
                "(incident,stage,channel,seats,state,created_at_ms) VALUES (?,?,?,?, 'pending',?)",
                (alert.incident, alert.stage, channel, seats, now_ms),
            )

    def flush(self, now_ms: int, transports: dict[str, Transport], *, dry_run: bool):
        if dry_run:
            return
        rows = self.db.execute(
            "SELECT incident, stage, channel, seats, attempts, created_at_ms FROM mass_loss_alerts "
            "WHERE state='pending' AND next_attempt_ms<=? ORDER BY rowid",
            (now_ms,),
        ).fetchall()
        def send(row):
            incident, stage, channel, seats, attempts, _ = row
            alert = Alert(incident, stage, tuple(json.loads(seats)))
            return transports[channel].send(alert, repeat=attempts > 0)

        with self.db:
            for incident, stage, channel, _, _, _ in rows:
                self.db.execute(
                    "UPDATE mass_loss_alerts SET attempts=attempts+1 WHERE incident=? "
                    "AND stage=? AND channel=? AND state='pending'",
                    (incident, stage, channel),
                )
        with ThreadPoolExecutor(max_workers=2) as pool:
            futures = [(row, pool.submit(send, row)) for row in rows]
            for row, future in futures:
                incident, stage, channel, _, attempts, created = row
                try:
                    receipt = future.result()
                    if not isinstance(receipt, str) or not receipt:
                        raise ValueError("missing receipt")
                    state, delay = ("handled" if receipt.startswith("handled:") else "accepted"), 0
                except Rejected:
                    receipt, state, delay = None, "rejected", 0
                except Exception as error:
                    receipt, state = None, "pending"
                    delay = (60_000, 180_000, 360_000)[attempts] if attempts < 3 else 300_000
                    if isinstance(error, RetryAfter):
                        delay = max(delay, error.milliseconds)
                    if attempts >= 3:
                        accepted = self.db.execute(
                            "SELECT 1 FROM mass_loss_alerts WHERE incident=? AND stage=? "
                            "AND state IN ('accepted','handled') LIMIT 1",
                            (incident, stage),
                        ).fetchone()
                        if accepted or now_ms - created >= 7_200_000:
                            state = "exhausted"
                with self.db:
                    self.db.execute(
                        "UPDATE mass_loss_alerts SET state=?,receipt=?,"
                        "next_attempt_ms=? WHERE incident=? AND stage=? AND channel=? AND state='pending'",
                        (state, receipt, now_ms + delay, incident, stage, channel),
                    )

    def notify_unconfirmed(self, notify):
        rows = self.db.execute(
            "SELECT incident,stage FROM mass_loss_alerts GROUP BY incident,stage "
            "HAVING SUM(CASE WHEN state IN ('accepted','handled') THEN 1 ELSE 0 END)=0 "
            "AND SUM(CASE WHEN attempts>=4 OR state='rejected' THEN 1 ELSE 0 END)=2"
        ).fetchall()
        for incident, stage in rows:
            if self.db.execute(
                "SELECT 1 FROM mass_loss_local_notices WHERE incident=? AND stage=?",
                (incident, stage),
            ).fetchone():
                continue
            notify()
            with self.db:
                self.db.execute(
                    "INSERT OR IGNORE INTO mass_loss_local_notices VALUES (?,?)",
                    (incident, stage),
                )
