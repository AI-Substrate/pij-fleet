"""Create or extend this account's peers.toml. Only the key comes from stdin."""

import os
import re
import stat
import sys
import tempfile
import tomllib
from ipaddress import IPv4Address, IPv4Network
from pathlib import Path


def add_peer():
    action, network, machine, local, alias, remote = sys.argv[1:]
    if action not in ("check", "add") or network not in ("tailscale", "lan"):
        sys.exit("Expected check|add and tailscale|lan")
    if machine == alias or not all(
        re.fullmatch(r"[\w.-]{1,63}", s, re.ASCII) for s in (machine, alias)
    ):
        sys.exit("Use distinct, valid machine aliases")
    ranges = (
        ("100.64.0.0/10",)
        if network == "tailscale"
        else ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
    )
    if local == remote or not all(
        any(IPv4Address(ip) in IPv4Network(r) for r in ranges) for ip in (local, remote)
    ):
        sys.exit("Use two distinct IPv4 addresses on the selected network")

    path = Path.home() / ".pij-rs" / "peers.toml"
    try:
        info = path.lstat()
    except FileNotFoundError:
        original = None
        text = f'machine = "{machine}"\n'
    else:
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.getuid()
            or stat.S_IMODE(info.st_mode) != 0o600
        ):
            sys.exit("Expected an owned regular peers.toml with mode 0600")
        original = path.read_bytes()
        text = original.decode()

    config = tomllib.loads(text)
    if config.get("machine") != machine:
        sys.exit("Keep the existing machine alias")
    aliases = [row["alias"] for row in config.get("peer", [])]
    if alias in aliases or len(set(aliases)) != len(aliases):
        sys.exit("Duplicate peer alias; nothing written")
    listen = f"{local}:7461"
    wildcard = config.get("listen") == "0.0.0.0:7461" and config.get("insecure_listen") is True
    if not wildcard and (
        config.get("listen", listen) != listen
        or config.get("insecure_listen", network == "lan") != (network == "lan")
    ):
        sys.exit(
            "Existing listener conflicts with the selected network; do not break other pairings"
        )
    if "listen" not in config:
        text = f'listen = "{listen}"\n' + text
    if network == "lan" and "insecure_listen" not in config:
        text = "insecure_listen = true\n" + text

    if action == "check":
        return
    key = sys.stdin.readline().rstrip("\n")
    if not re.fullmatch("[0-9a-f]{64}", key) or any(
        row["key"] == key for row in config.get("peer", [])
    ):
        sys.exit("Expected a fresh pair key on stdin")
    text += f'\n[[peer]]\nalias = "{alias}"\nurl = "http://{remote}:7461"\nkey = "{key}"\n'
    tomllib.loads(text)
    path.parent.mkdir(mode=0o700, exist_ok=True)
    if original is not None:
        with tempfile.NamedTemporaryFile(
            dir=path.parent, prefix="peers.toml.bak-", delete=False
        ) as backup:
            backup.write(original)
        print("Backup:", backup.name)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as staged:
        staged.write(text.encode())
    try:
        if original is None:
            os.link(staged.name, path)
        else:
            os.replace(staged.name, path)
    finally:
        Path(staged.name).unlink(missing_ok=True)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        add_peer()
    except (OSError, ValueError, TypeError, KeyError):
        sys.exit("Check arguments, permissions and TOML; file contents withheld")
