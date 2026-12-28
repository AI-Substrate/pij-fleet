"""Batch machine observations and the read-only local pij registry."""

import datetime
import json
import sqlite3
import subprocess
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path

from mass_loss_detector import Death, Lead


@dataclass(frozen=True)
class Observation:
    alive: frozenset[str]
    absent: dict[str, tuple[int, int, str]]
    deaths: tuple[Death, ...]
    leads: tuple[Lead, ...]
    complete: bool


def _processes(output: str):
    processes = {}
    for line in output.splitlines():
        fields = line.strip().split(maxsplit=2)
        if len(fields) != 3:
            raise ValueError("invalid process snapshot")
        pid, parent = int(fields[0]), int(fields[1])
        started = datetime.datetime.strptime(fields[2], "%a %b %d %H:%M:%S %Y")
        processes[pid] = (parent, int(started.strftime("%Y%m%d%H%M%S")))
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


def observe(database: Path, tmux: str, now_ms: int, runner=subprocess.run) -> Observation:
    ps = runner(
        ["/bin/ps", "-axo", "pid=,ppid=,lstart="], capture_output=True,
        text=True, timeout=10, check=True, env={"LC_ALL": "C"},
    )
    panes = runner(
        [tmux, "list-panes", "-a", "-F", "#{pane_id} #{pane_pid}"],
        capture_output=True, text=True, timeout=10, check=True,
    )
    processes = _processes(ps.stdout)
    roots = {}
    for line in panes.stdout.splitlines():
        pane, root = line.split()
        if not pane.startswith("%") or pane in roots:
            raise ValueError("invalid pane snapshot")
        roots[pane] = int(root)
    uri = database.resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.execute("BEGIN")
        seats = db.execute(
            "SELECT id,harness,pane,pid,proc_start,harness_session,model "
            "FROM seats WHERE tombstoned_at IS NULL"
        ).fetchall()
        projects = db.execute(
            "SELECT slug,prime_id FROM projects WHERE prime_id IS NOT NULL"
        ).fetchall()
        rows = db.execute(
            "SELECT seat,at,payload FROM spine_events WHERE kind='seat.tombstone' "
            "AND at>? AND at<=? ORDER BY seq", (now_ms - 300_000, now_ms)
        ).fetchall()
    events = []
    for seat, at, payload in rows:
        value = json.loads(payload)
        if not isinstance(seat, str) or type(at) is not int or not isinstance(value.get("reason"), str):
            raise ValueError("invalid event")
        events.append(Death(seat, at, value["reason"]))

    alive, absent, leads = set(), {}, {}
    complete = True
    projects_by_seat = {}
    for project, seat in projects:
        if not isinstance(project, str) or not isinstance(seat, str):
            raise ValueError("invalid designation")
        projects_by_seat.setdefault(seat, project)
    for seat, harness, pane, pid, started, session, model in seats:
        if not isinstance(seat, str) or not seat:
            raise ValueError("invalid seat")
        if type(pid) is not int or type(started) is not int:
            complete = False
            continue
        present = pid in processes and processes[pid][1] == started
        root = roots.get(pane) if pane else None
        is_live = present and (pane is None or (root is not None and _under(pid, root, processes)))
        if is_live:
            alive.add(seat)
            if seat in projects_by_seat:
                if not all((harness, session, model)):
                    complete = False
                else:
                    leads[seat] = Lead(seat, projects_by_seat[seat], harness, session, model)
        elif pane is not None and not present and root is None:
            absent[seat] = (pid, started, pane)
        else:
            complete = False
    return Observation(frozenset(alive), absent, tuple(events), tuple(leads.values()), complete)
