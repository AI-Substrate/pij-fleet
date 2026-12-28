#!/usr/bin/env python3
"""Independent alert-only watcher; no process termination or seat revival."""

import sys

if sys.version_info < (3, 10):
    sys.exit("fleet watcher requires Python 3.10 or newer")

import argparse
import fcntl
import json
import math
import os
import re
import select
import shutil
import sqlite3
import stat
import subprocess
import time
import urllib.request
from pathlib import Path

from mass_loss_control import handle_test, open_control, submit_test
from mass_loss_io import write_heartbeat
from mass_loss_monitor import Monitor
from mass_loss_observer import observe
from mass_loss_runner import run_pass
from mass_loss_transports import Outpost, Telegram


def _hold(state_dir, now_ms):
    try:
        fd = os.open(state_dir / "restart.hold", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None, False
    except OSError:
        return None, True
    try:
        with os.fdopen(fd, "rb") as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                return None, True
            data = json.loads(stream.read(4097))
        owner, created, expires = (data[key] for key in ("owner_pid", "created_at", "expires_at"))
        if (
            type(owner) is not int or owner <= 0
            or not all(type(value) in (int, float) and math.isfinite(value) for value in (created, expires))
            or not 0 <= created < expires
            or expires - created > 900
            or created * 1000 > now_ms
        ):
            return None, True
        expires_ms = int(expires * 1000)
        if expires_ms <= now_ms:
            return None, True
        return expires_ms, False, int(created * 1000)
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError):
        return None, True


def _boot_ids():
    result = subprocess.run(
        ["/usr/sbin/sysctl", "-n", "kern.boottime", "kern.bootsessionuuid"], check=True,
        capture_output=True, text=True, timeout=5,
    )
    boot_time = re.search(r"\bsec\s*=\s*(\d+)", result.stdout)
    boot_session = re.search(
        r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
        result.stdout,
    )
    if not boot_time or not boot_session:
        raise ValueError("boot identity unavailable")
    return boot_time.group(1), boot_session.group(0).lower()


def _health():
    try:
        with urllib.request.urlopen("http://127.0.0.1:7461/health", timeout=3) as response:
            return response.status == 200
    except OSError:
        return False


def _local_notice():
    subprocess.run(
        ["/usr/bin/osascript", "-e",
         'display notification "Fleet alert is undelivered" with title "Fleet watcher"'],
        check=True, timeout=5, capture_output=True,
    )


def _private_directory(path):
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("watcher state directory is not private")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="Slow attrition can go undetected: 10 seats lost over an hour does not meet the burst thresholds.",
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="log decisions without sending")
    mode.add_argument("--alerts", action="store_true", help="enable direct alert delivery")
    mode.add_argument("--test-alert", action="store_true", help="request one test from the running alert-mode watcher")
    args = parser.parse_args()
    dry_run = not args.alerts
    state_dir = Path(os.environ.get("DESK_STATE", Path.home() / ".local/state/desk"))
    directory = state_dir / "mass-loss"
    if args.test_alert:
        try:
            print(submit_test(directory / "control.sock"))
        except ValueError as error:
            sys.exit(f"test alert not sent: {error}")
        except TimeoutError:
            sys.exit("no answer from the watcher; the test may still be queued, so check the heartbeat")
        except OSError:
            sys.exit("test alert not sent: no running watcher to ask")
        return
    _private_directory(directory)
    lock = os.open(directory / "watcher.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    filename = "dry-run.sqlite" if dry_run else "alerts.sqlite"
    db_path = directory / filename
    fd = os.open(db_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    info = os.fstat(fd)
    os.close(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("watcher database is not private")
    db = sqlite3.connect(db_path)
    monitor = Monitor(db)
    tmux = os.environ.get("PIJ_TMUX_BIN") or shutil.which("tmux")
    if tmux is None or not os.path.isabs(tmux):
        raise ValueError("tmux executable unavailable")
    boot_id, reboot_id = _boot_ids()
    pij_db = Path.home() / ".pij-rs" / "pij.sqlite"
    telegram_file = Path(os.environ.get("PIJ_TELEGRAM_ENV", Path.home() / ".pij" / "telegram.env"))
    outpost_dir = Path(os.environ.get("OUTPOST_CONFIG_DIR", Path.home() / ".config" / "outpost"))
    transports = {
        "telegram": Telegram(telegram_file),
        "outpost": Outpost(outpost_dir / "agent-header"),
    }
    control = open_control(directory / "control.sock")
    while True:
        start = time.monotonic()
        now_ms = int(time.time() * 1000)
        run_pass(
            monitor=monitor,
            observer=lambda: observe(pij_db, tmux, now_ms, since_ms=monitor.event_since(now_ms),
                                     known_identities=monitor.identities()),
            health=_health,
            hold=lambda now: _hold(state_dir, now),
            heartbeat=lambda boot, now, result: write_heartbeat(
                state_dir, boot, now, result, monitor.outbox.test_status()
            ),
            transports=transports,
            now_ms=now_ms,
            boot_id=boot_id,
            reboot_id=reboot_id,
            dry_run=dry_run,
            local_notice=_local_notice,
            log=lambda message: print(message, flush=True),
        )
        deadline = start + 60
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            ready, _, _ = select.select([control], [], [], remaining)
            if ready:
                handle_test(control, monitor.outbox, dry_run, int(time.time() * 1000))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        print("fleet watcher stopped: startup or state error", file=sys.stderr)
        sys.exit(1)
