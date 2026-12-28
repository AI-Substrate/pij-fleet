"""Persistence primitives for the mass-loss observer."""

import json
import os
import sqlite3
import tempfile
from contextlib import closing
from pathlib import Path

from mass_loss_detector import Death


def read_deaths(database: Path, since_ms: int, now_ms: int) -> tuple[Death, ...]:
    """Read tombstone facts in one read-only transaction, or raise on ambiguity."""
    uri = database.resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.execute("BEGIN")
        rows = db.execute(
            "SELECT seat, at, payload FROM spine_events "
            "WHERE kind='seat.tombstone' AND at>? AND at<=? ORDER BY seq",
            (since_ms, now_ms),
        ).fetchall()
    result = []
    for seat, at_ms, payload in rows:
        data = json.loads(payload)
        if (
            not isinstance(seat, str)
            or not seat
            or type(at_ms) is not int
            or not isinstance(data, dict)
            or not isinstance(data.get("reason"), str)
        ):
            raise ValueError("invalid tombstone evidence")
        result.append(Death(seat, at_ms, data["reason"]))
    return tuple(result)


def write_heartbeat(state_dir: Path, boot_id: str, now_ms: int, result: str, test_alert=None) -> None:
    """Atomically publish one completed check in a private, pre-existing directory."""
    if not boot_id or type(now_ms) is not int or now_ms < 0:
        raise ValueError("invalid heartbeat identity or time")
    if result not in ("ok", "degraded", "error"):
        raise ValueError("invalid heartbeat result")
    directory = state_dir / "mass-loss"
    record = {
        "version": 1,
        "boot_id": boot_id,
        "checked_at_ms": now_ms,
        "result": result,
    }
    if test_alert is not None:
        record["test_alert"] = test_alert
    data = json.dumps(record, separators=(",", ":")).encode()
    temp = None
    try:
        fd, temp = tempfile.mkstemp(prefix=".heartbeat-", dir=directory)
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temp, directory / "heartbeat.json")
        temp = None
    finally:
        if temp is not None:
            os.unlink(temp)
