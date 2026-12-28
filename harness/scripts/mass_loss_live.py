"""The real surfaces for lead recovery: pij registry, pij-rs, tmux, and pinned Desk code."""

import hashlib
import json
import os
import sqlite3
import stat
import subprocess
import sys
import time
import types
import urllib.request
from contextlib import closing
from pathlib import Path

from mass_loss_recovery import Refused

# desktop-session 0fbcd9f15327d99a2d072d6fb54fc9c34ad381c9
DESK_PIN = {
    "desk_recovery": "e473e0004eec0085629d4eb606a7be9dbb1f4d0f75a8c0da61e22b4bc5fec104",
    "desk_launch": "0674e98f2151e31f4c011bcc4e7b57570fb4cee46a35f7430d8a812537c00eeb",
}
ROW = ("SELECT id,harness,harness_session,model,pid,proc_start,state,"
       "tombstoned_at,tombstone_reason,pane FROM seats")
# Refusals the daemon answers before it creates a pane (crates/daemon/src/http/revive.rs).
PRELAUNCH = {"E-RS-REVIVE-LIVE", "E-RS-REVIVE-COLD", "E-RS-REVIVE-CONVERSATION-LIVE", "E-RS-REVIVE-HUMAN"}


def load_desk(directory, pin=None):
    """Execute exactly the bytes whose hash was checked; nothing else is imported from Desk."""
    modules = {}
    for name, digest in (pin or DESK_PIN).items():
        path = Path(directory) / f"{name}.py"
        source = path.read_bytes()
        if hashlib.sha256(source).hexdigest() != digest:
            raise ValueError(f"pinned Desk file differs: {name}.py")
        module = types.ModuleType(name)
        module.__file__ = str(path)
        sys.modules[name] = module
        exec(compile(source, str(path), "exec"), module.__dict__)
        modules[name] = module
    return modules["desk_recovery"], modules["desk_launch"]


def read_extras(path):
    """Seat ids listed to return with the leads. No file means none."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return []
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise ValueError("extra list is not a private file (chmod 600)")
        text = stream.read(65536).decode()
    return [seat for seat in (line.split("#")[0].strip() for line in text.splitlines()) if seat]


class Live:
    def __init__(self, desk, *, pij_db, pij_dir, tmux, pij_rs, healthy, extras_file,
                 runner=subprocess.run, opener=urllib.request.urlopen):
        self.recovery, self.launch = desk
        self.pij_db = pij_db
        self.pij_dir = pij_dir
        self.tmux = tmux
        self.pij_rs = pij_rs
        self.healthy = healthy
        self.extras_file = extras_file
        self.cap_reset_file = extras_file and Path(extras_file).with_name("recovery-cap-reset")
        self.runner = runner
        self.opener = opener

    def now_ms(self):
        return int(time.time() * 1000)

    def sleep(self, seconds):
        time.sleep(seconds)

    def lock(self):
        return self.recovery.recovery_lock()

    def _query(self, sql, values=()):
        uri = self.pij_db.resolve().as_uri() + "?mode=ro"
        with closing(sqlite3.connect(uri, uri=True)) as db:
            db.row_factory = sqlite3.Row
            return [dict(row) for row in db.execute(sql, values)]

    def cap_reset_ms(self):
        """When a person last reset the daily cap, by touching the file."""
        try:
            return int(self.cap_reset_file.stat().st_mtime * 1000)
        except FileNotFoundError:
            return 0

    def cap_reset_hint(self):
        return f"touch {self.cap_reset_file}"

    def extras(self):
        return read_extras(self.extras_file)

    def designations(self):
        rows = self._query("SELECT slug,prime_id FROM projects WHERE prime_id IS NOT NULL ORDER BY slug")
        return [(row["slug"], row["prime_id"]) for row in rows]

    def row(self, seat):
        rows = self._query(f"{ROW} WHERE id=?", (seat,))
        return rows[0] if rows else None

    def processes(self):
        return self.launch.processes()

    def check_recoverable(self, lead, row):
        machine = os.environ["DESK_MACHINE"]
        # The registry has no machine column. Only the seat seen running here before the loss,
        # with the same process identity, is proven local; no other row is claimed.
        here = (row["pid"], row["proc_start"]) == (lead.get("pid"), lead.get("proc_start"))
        rows = [
            {
                **{key: item[key] for key in ("id", "harness", "harness_session", "state",
                                              "tombstoned_at", "tombstone_reason", "pane")},
                "machine": machine if here and item["id"] == lead["seat"] else None,
                "proc": None if item["pid"] is None and item["proc_start"] is None
                else {"pid": item["pid"], "proc_start": item["proc_start"]},
            }
            for item in self._query(ROW)
        ]
        processes = self.processes()
        self.launch.check_recoverable(lead["seat"], lead["harness"], lead["session"],
                                      row["pid"], row["proc_start"], rows, processes)

    def _tmux(self, *args):
        # -N: never start a server from here; only Desk's Aqua starter may do that.
        return self.runner([self.tmux, "-N", *args], capture_output=True, text=True, timeout=10)

    def tmux_running(self):
        result = self._tmux("list-sessions")
        if result.returncode == 0:
            return True
        message = result.stderr.lower()
        if "no server running" in message or "no such file or directory" in message:
            return False
        if "no sessions" in message:
            return True
        raise RuntimeError("tmux state unknown")

    def ensure_session(self, name):
        if self._tmux("has-session", "-t", f"={name}").returncode == 0:
            return
        if self._tmux("new-session", "-d", "-s", name).returncode:
            raise RuntimeError(f"could not recreate tmux session {name}")

    def revive(self, seat, session, window):
        # No --fresh or --plain: the recorded conversation and model, or nothing.
        command = [self.pij_rs, "revive", seat, "--session", session, "--json"]
        if window:
            command[-1:-1] = ["--name", window]
        result = self.runner(command, capture_output=True, text=True, timeout=60)
        if result.returncode == 0:
            return
        code = self._refusal(seat, result)
        if code:
            raise Refused(code)
        raise RuntimeError("revive did not confirm")

    @staticmethod
    def _refusal(seat, result):
        """The code, only when the whole answer is the daemon's pre-launch refusal of this seat."""
        if result.stderr.strip():
            return None
        try:
            answer = json.loads(result.stdout)
            details = answer["details"]
            if answer["ok"] is False and details["seat"] == seat and details["code"] in PRELAUNCH:
                return details["code"]
        except (ValueError, KeyError, TypeError):
            pass
        return None

    def send(self, seat, msg_id, text):
        address = os.environ.get("PIJ_RS_ADDR", "127.0.0.1:7461")
        key = (self.pij_dir / "daemon.key").read_text().strip()
        request = urllib.request.Request(
            f"http://{address}/v1/send",
            data=json.dumps({
                "from": "pij-fleet-watch", "to": {"seat": seat}, "body": text, "msg_id": msg_id,
                "force": True, "reason": "fleet-loss recovery: a revived lead must learn of the loss",
            }).encode(),
            headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
            method="POST",
        )
        with self.opener(request, timeout=15) as response:
            if json.loads(response.read(65536)).get("ok") is not True:
                raise OSError("daemon did not accept the message")

    def reported(self, seat, incident, since_ms):
        return bool(self._query(
            "SELECT 1 FROM spine_events WHERE seat=? AND kind='report.now' AND at>=? "
            "AND instr(payload, ?)>0 LIMIT 1", (seat, since_ms, f"back {incident}")
        ))
