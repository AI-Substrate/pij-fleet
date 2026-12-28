"""Batch machine observations and the read-only local pij registry."""

import datetime
import json
import sqlite3
import subprocess
from contextlib import closing
from dataclasses import dataclass, field
from pathlib import Path

from mass_loss_detector import Death, Lead


@dataclass(frozen=True)
class Observation:
    alive: frozenset[str]
    absent: dict[str, tuple[int, int, str]]
    deaths: tuple[Death, ...]
    leads: tuple[Lead, ...]
    complete: bool
    unknown: frozenset[str] = frozenset()
    tmux_missing: bool = False
    identities: dict[str, tuple[int, int, str | None, int]] = field(default_factory=dict)
    # Current primes (alive or not) and listed extras; None means they were not read.
    designated: frozenset[str] | None = None


def _local_start(utc_start):
    return int(utc_start.astimezone().strftime("%Y%m%d%H%M%S"))


def _processes(output: str):
    processes = {}
    for line in output.splitlines():
        fields = line.strip().split(maxsplit=2)
        if len(fields) < 2:
            raise ValueError("invalid process snapshot")
        pid, parent = int(fields[0]), int(fields[1])
        try:
            started = datetime.datetime.strptime(fields[2], "%a %b %d %H:%M:%S %Y").replace(
                tzinfo=datetime.timezone.utc
            )
            processes[pid] = (parent, int(started.timestamp()), _local_start(started))
        except (IndexError, ValueError, OverflowError, OSError):
            processes[pid] = (parent, None, None)
    if not processes:
        raise ValueError("empty process snapshot")
    return processes


def _under(pid, root, processes):
    seen = set()
    while pid in processes and pid not in seen:
        if pid == root:
            return True
        seen.add(pid)
        pid = processes[pid][0]
    return False


def observe(database: Path, tmux: str, now_ms: int, runner=subprocess.run, *, since_ms=None,
            known_identities=None, extras=frozenset()) -> Observation:
    ps = runner(
        ["/bin/ps", "-axo", "pid=,ppid=,lstart="], capture_output=True,
        text=True, timeout=10, check=True, env={"LC_ALL": "C", "TZ": "UTC"},
    )
    tmux_missing = False
    try:
        panes = runner(
            # tmux never keeps ':' in a session name, and turns tabs into '_' without a UTF-8 locale.
            [tmux, "list-panes", "-a", "-F", "#{pane_id} #{pane_pid} #{session_name}:#{window_name}"],
            capture_output=True, text=True, timeout=10, check=True,
        )
    except (subprocess.CalledProcessError, RuntimeError) as error:
        message = str(getattr(error, "stderr", "") or error).lower()
        if not any(text in message for text in ("no server running", "no such file or directory", "no server")):
            raise
        tmux_missing = True
        panes = None
    processes = _processes(ps.stdout)
    roots, places = {}, {}
    for line in panes.stdout.splitlines() if panes else ():
        pane, root, *place = line.split(" ", 2)
        if not pane.startswith("%"):
            raise ValueError("invalid pane snapshot")
        # A window linked into two sessions lists its pane twice.
        if pane in roots:
            if roots[pane] != int(root):
                raise ValueError("invalid pane snapshot")
            continue
        roots[pane] = int(root)
        if place:
            session_name, _, window = place[0].partition(":")
            places[pane] = (session_name or None, window or None)
    uri = database.resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.execute("BEGIN")
        seats = db.execute(
            "SELECT id,harness,pane,pid,proc_start,harness_session,model "
            "FROM seats WHERE tombstoned_at IS NULL"
        ).fetchall()
        parents = dict(db.execute(
            "SELECT id,parent FROM seats WHERE id IN (%s)" % ",".join("?" * len(extras)), tuple(extras)
        ).fetchall()) if extras else {}
        projects = db.execute(
            "SELECT slug,prime_id FROM projects WHERE prime_id IS NOT NULL"
        ).fetchall()
        rows = db.execute(
            "SELECT seat,at,payload FROM spine_events WHERE kind='seat.tombstone' "
            "AND at>? AND at<=? ORDER BY seq",
            (0 if since_ms is None else since_ms, now_ms),
        ).fetchall()
    events = []
    for seat, at, payload in rows:
        value = json.loads(payload)
        if not isinstance(seat, str) or type(at) is not int or not isinstance(value.get("reason"), str):
            raise ValueError("invalid event")
        events.append(Death(seat, at, value["reason"]))

    alive, absent, unknown, leads, identities = set(), {}, set(), {}, {}
    projects_by_seat = {}
    for project, seat in projects:
        if not isinstance(project, str) or not isinstance(seat, str):
            raise ValueError("invalid designation")
        # A prime of several projects is filed under Outpost, which is returned first.
        if project == "outpost" or seat not in projects_by_seat:
            projects_by_seat[seat] = project
    for seat, harness, pane, pid, started, session, model in seats:
        if not isinstance(seat, str) or not seat:
            raise ValueError("invalid seat")
        if type(pid) is not int or type(started) is not int:
            unknown.add(seat)
            continue
        prior = (known_identities or {}).get(seat)
        prior_utc = (prior[3] if isinstance(prior, (list, tuple)) and len(prior) == 4
                     and list(prior[:3]) == [pid, started, pane] and type(prior[3]) is int else None)
        process = processes.get(pid)
        present = process is not None and (
            process[1] == prior_utc if prior_utc is not None else process[2] == started
        )
        root = roots.get(pane) if pane else None
        is_live = present and (pane is None or (root is not None and _under(pid, root, processes)))
        if is_live:
            identities[seat] = (pid, started, pane, process[1])
            alive.add(seat)
            if seat in projects_by_seat or seat in extras:
                if not all((harness, session, model)):
                    unknown.add(seat)
                if harness:
                    # Kept without a model or conversation too, so recovery can name it as skipped.
                    extra = seat not in projects_by_seat
                    leads[seat] = Lead(seat, projects_by_seat.get(seat, "extra"), harness, session, model,
                                       pid, started, *places.get(pane, (None, None)),
                                       parent=parents.get(seat), extra=extra)
        elif pane is not None and (
            process is None or (prior_utc is not None and process[1] is not None and not present and root is None)
        ):
            absent[seat] = (pid, started, pane)
        else:
            unknown.add(seat)
    listed = {row[0] for row in seats}
    retired = {event.seat for event in events}
    for seat, identity in (known_identities or {}).items():
        if seat in listed or seat in retired:
            continue
        if (not isinstance(identity, (list, tuple)) or len(identity) not in (3, 4)
                or type(identity[0]) is not int or type(identity[1]) is not int
                or not isinstance(identity[2], str)):
            unknown.add(seat)
            continue
        pid, started, pane = identity[:3]
        prior_utc = identity[3] if len(identity) == 4 and type(identity[3]) is int else None
        process = processes.get(pid)
        present = process is not None and (
            process[1] == prior_utc if prior_utc is not None else process[2] == started
        )
        root = roots.get(pane)
        if present and root is not None and _under(pid, root, processes):
            alive.add(seat)
            identities[seat] = (pid, started, pane, process[1])
        elif process is None or (prior_utc is not None and process[1] is not None and not present and root is None):
            absent[seat] = (pid, started, pane)
        else:
            unknown.add(seat)
    return Observation(frozenset(alive), absent, tuple(events), tuple(leads.values()),
                       True, frozenset(unknown), tmux_missing, identities,
                       frozenset(projects_by_seat) | frozenset(extras))
