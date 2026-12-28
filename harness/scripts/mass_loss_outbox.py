"""Durable alert queue; transports are injected and never depend on pij."""

import json
import re
import sqlite3
from datetime import datetime, timezone
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Protocol

SEAT = re.compile(r"pij-[a-z0-9]+(?:-[a-z0-9]+)*\Z")
KEY = re.compile(r"[a-zA-Z0-9_.-]{1,63}\Z")
CHANNELS = ("outpost", "telegram")
TEST_INCIDENT = "watcher-test"
TEST_TEXT = "TEST from the pij fleet watcher. No action needed. If you can read this, mass-loss alerts reach you here."


@dataclass(frozen=True)
class Alert:
    incident: str
    stage: str
    seats: tuple[str, ...]
    occurred_at_ms: int | None = None
    after_restart: bool = False
    detail: str = ""

    def __post_init__(self):
        if not KEY.fullmatch(self.incident):
            raise ValueError("invalid incident key")
        if self.stage not in ("detected", "outcome", "uncertain", "test", "recovery", "late"):
            raise ValueError("invalid alert stage")
        needs_detail = self.stage in ("recovery", "late")
        if (needs_detail and not self.detail) or (self.detail and not needs_detail and self.stage != "detected"):
            raise ValueError("invalid alert detail")
        if self.stage == "test" and (
            self.incident != TEST_INCIDENT or self.seats or self.occurred_at_ms is None or self.after_restart
        ):
            raise ValueError("invalid test alert")
        if any(not SEAT.fullmatch(seat) for seat in self.seats):
            raise ValueError("invalid seat")
        if len(set(self.seats)) != len(self.seats):
            raise ValueError("duplicate seat")
        if self.occurred_at_ms is not None and (type(self.occurred_at_ms) is not int or self.occurred_at_ms < 0):
            raise ValueError("invalid event time")

    def text(self, *, repeat: bool):
        if self.stage == "test":
            return TEST_TEXT
        prefix = "repeat " if repeat else ""
        if self.stage in ("recovery", "late"):
            # The "Fleet <incident> <stage>:" opening is what Outpost matches on retry.
            text = f"Fleet {self.incident} {self.stage}: {prefix}{self.detail}"
            if len(text) <= 3900:
                return text
            kept = text[:3800].rsplit(", ", 1)[0]
            left = sum(1 for seat in self.seats if not re.search(re.escape(seat) + r"(?![a-z0-9-])", kept))
            return f"{kept}, and {left} more seats: see the watcher log"
        detail = {
            "detected": "seats down after a restart or not confirmed back" if self.after_restart else "mass loss detected",
            "uncertain": "tmux unavailable; previously live seats may be down" if self.incident.startswith("tmux-")
            else "lead recovery is switched on but cannot start" if self.incident.startswith("recovery-")
            else "monitoring evidence unavailable or invalid",
            "outcome": "alert condition cleared; recovery unverified and not attempted",
        }[self.stage]
        when = (
            f"; observed at {datetime.fromtimestamp(self.occurred_at_ms / 1000, timezone.utc).isoformat()}"
            if self.occurred_at_ms is not None else ""
        )
        if self.detail:
            # A detection's extra sentence goes before the seat list, which can be long.
            return (f"{prefix}Fleet {self.incident} {self.stage}: {detail}{when}. {self.detail} "
                    f"{len(self.seats)} seats: {', '.join(self.seats)}")
        return f"{prefix}Fleet {self.incident} {self.stage}: {detail}{when}; {len(self.seats)} seats: {', '.join(self.seats)}"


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
              created_at_ms INTEGER NOT NULL, occurred_at_ms INTEGER, after_restart INTEGER NOT NULL DEFAULT 0,
              PRIMARY KEY (incident, stage, channel)
            )"""
        )
        columns = {row[1] for row in self.db.execute("PRAGMA table_info(mass_loss_alerts)")}
        if "occurred_at_ms" not in columns:
            self.db.execute("ALTER TABLE mass_loss_alerts ADD COLUMN occurred_at_ms INTEGER")
        if "after_restart" not in columns:
            self.db.execute("ALTER TABLE mass_loss_alerts ADD COLUMN after_restart INTEGER NOT NULL DEFAULT 0")
        if "detail" not in columns:
            self.db.execute("ALTER TABLE mass_loss_alerts ADD COLUMN detail TEXT NOT NULL DEFAULT ''")
        self.db.execute(
            "CREATE TABLE IF NOT EXISTS mass_loss_local_notices "
            "(incident TEXT NOT NULL, stage TEXT NOT NULL, PRIMARY KEY (incident,stage))"
        )
        self.db.execute(
            "CREATE TABLE IF NOT EXISTS mass_loss_test_request "
            "(id INTEGER PRIMARY KEY CHECK(id=1), last_ms INTEGER NOT NULL)"
        )
        self.db.execute(
            "CREATE TABLE IF NOT EXISTS mass_loss_test_unconfirmed "
            "(id INTEGER PRIMARY KEY CHECK(id=1), since_ms INTEGER NOT NULL)"
        )
        self.db.commit()

    def enqueue_test(self, now_ms):
        if type(now_ms) is not int or now_ms < 0:
            raise ValueError("invalid test time")
        self.db.execute("BEGIN IMMEDIATE")
        try:
            row = self.db.execute("SELECT last_ms FROM mass_loss_test_request WHERE id=1").fetchone()
            pending = self.db.execute(
                "SELECT 1 FROM mass_loss_alerts WHERE incident=? AND stage='test' AND state='pending'",
                (TEST_INCIDENT,),
            ).fetchone()
            if pending or (row and now_ms - row[0] < 3_600_000):
                self.db.rollback()
                return False
            previous = self.db.execute(
                "SELECT MIN(created_at_ms) FROM mass_loss_alerts "
                "WHERE incident=? AND stage='test' "
                "HAVING COUNT(*)>0 AND SUM(CASE WHEN state='accepted' THEN 1 ELSE 0 END)=0",
                (TEST_INCIDENT,),
            ).fetchone()
            if previous:
                self.db.execute(
                    "INSERT INTO mass_loss_test_unconfirmed VALUES (1,?) "
                    "ON CONFLICT(id) DO UPDATE SET since_ms=MIN(since_ms,excluded.since_ms)",
                    (previous[0],),
                )
            self.db.execute(
                "DELETE FROM mass_loss_alerts WHERE incident=? AND stage='test'", (TEST_INCIDENT,)
            )
            self.db.execute(
                "INSERT INTO mass_loss_test_request VALUES (1,?) "
                "ON CONFLICT(id) DO UPDATE SET last_ms=excluded.last_ms",
                (now_ms,),
            )
            self._enqueue(Alert(TEST_INCIDENT, "test", (), now_ms), now_ms=now_ms)
            self.db.commit()
            return True
        except BaseException:
            self.db.rollback()
            raise

    def test_status(self):
        rows = self.db.execute(
            "SELECT channel,state,occurred_at_ms FROM mass_loss_alerts "
            "WHERE incident=? AND stage='test' ORDER BY channel", (TEST_INCIDENT,)
        ).fetchall()
        if not rows:
            return None
        return {"requested_at_ms": rows[0][2], "channels": {row[0]: row[1] for row in rows}}

    def enqueue(self, alert: Alert, *, now_ms: int = 0):
        with self.db:
            self._enqueue(alert, now_ms=now_ms)

    def _enqueue(self, alert: Alert, *, now_ms: int):
        seats = json.dumps(sorted(alert.seats), separators=(",", ":"))
        for channel in CHANNELS:
            old = self.db.execute(
                "SELECT seats,occurred_at_ms,after_restart,detail FROM mass_loss_alerts WHERE incident=? AND stage=? AND channel=?",
                (alert.incident, alert.stage, channel),
            ).fetchone()
            if old is not None and old != (seats, alert.occurred_at_ms, int(alert.after_restart), alert.detail):
                raise ValueError("incident stage already has a different alert")
            self.db.execute(
                "INSERT OR IGNORE INTO mass_loss_alerts "
                "(incident,stage,channel,seats,state,created_at_ms,occurred_at_ms,after_restart,detail) "
                "VALUES (?,?,?,?, 'pending',?,?,?,?)",
                (alert.incident, alert.stage, channel, seats, now_ms, alert.occurred_at_ms,
                 int(alert.after_restart), alert.detail),
            )

    def flush(self, now_ms: int, transports: dict[str, Transport], *, dry_run: bool):
        if dry_run:
            return
        rows = self.db.execute(
            "SELECT incident, stage, channel, seats, attempts, created_at_ms, occurred_at_ms, after_restart, detail "
            "FROM mass_loss_alerts WHERE state='pending' AND next_attempt_ms<=? "
            "ORDER BY CASE WHEN stage='test' THEN 1 ELSE 0 END,rowid",
            (now_ms,),
        ).fetchall()
        def send(row):
            incident, stage, channel, seats, attempts, _, occurred_at, restart, detail = row
            alert = Alert(incident, stage, tuple(json.loads(seats)), occurred_at, bool(restart), detail)
            return transports[channel].send(alert, repeat=attempts > 0)

        with self.db:
            for incident, stage, channel, *_ in rows:
                self.db.execute(
                    "UPDATE mass_loss_alerts SET attempts=attempts+1,"
                    "state=CASE WHEN stage='test' THEN 'inflight' ELSE state END WHERE incident=? "
                    "AND stage=? AND channel=? AND state='pending'",
                    (incident, stage, channel),
                )
        with ThreadPoolExecutor(max_workers=2) as pool:
            futures = [(row, pool.submit(send, row)) for row in rows]
            for row, future in futures:
                incident, stage, channel, _, attempts, created, *_ = row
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
                    if now_ms - created >= 7_200_000:
                        delay = 1_800_000
                    if isinstance(error, RetryAfter):
                        delay = max(delay, error.milliseconds)
                    if stage == "test":
                        state = "exhausted"
                    if attempts >= 3:
                        accepted = self.db.execute(
                            "SELECT 1 FROM mass_loss_alerts WHERE incident=? AND stage=? "
                            "AND state IN ('accepted','handled') LIMIT 1",
                            (incident, stage),
                        ).fetchone()
                        if accepted:
                            state = "exhausted"
                with self.db:
                    self.db.execute(
                        "UPDATE mass_loss_alerts SET state=?,receipt=?,"
                        "next_attempt_ms=? WHERE incident=? AND stage=? AND channel=? "
                        "AND state IN ('pending','inflight')",
                        (state, receipt, now_ms + delay, incident, stage, channel),
                    )
                    if stage == "test" and state == "accepted":
                        self.db.execute("DELETE FROM mass_loss_test_unconfirmed WHERE id=1")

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
