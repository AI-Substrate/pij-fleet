# First pairing

Use two unpaired accounts with the default state directory, verified SSH and
Tailscale IPv4 on both. The key travels over HTTP inside the encrypted tunnel.
Do not expose it on a plain LAN. If either file exists, stop: preserve existing
pairings and consult `docs/how/pij-federation.md` instead of replacing it.
Substitute the angle-bracket placeholders, including the brackets.

## Fresh Linux host

Meet the `README.md` prerequisites, plus `lsof`, a systemd user session and
a writable npm global prefix. In an interactive SSH login as the daemon user:

```sh
git clone https://github.com/AI-Substrate/pij-fleet.git
cd pij-fleet
export PATH="$(npm prefix -g)/bin:$PATH"
just install
just doctor
systemctl --user status
```

Keep that PATH export in the shell profile. A missing daemon is expected.
Wait to start it until the peer file and firewall are ready.

## Both files, one key

From the existing machine in Bash, with tracing off, set the verified SSH
config alias, two distinct machine aliases (letters, digits and hyphens)
and their Tailscale IPs. The subshell refuses existing files, creates
owner-only files and sends the mirrored config on SSH stdin, never in argv.

```bash
(
  set +x
  set -euo pipefail
  set -C
  umask 077
  remote='<ssh-alias>'
  a='<existing-alias>'; b='<new-alias>'
  ip_a='<existing-ip>'; ip_b='<new-ip>'
  mkdir -p ~/.pij-rs
  test ! -e ~/.pij-rs/peers.toml
  ssh -T "$remote" 'umask 077; mkdir -p ~/.pij-rs && test ! -e ~/.pij-rs/peers.toml'
  key=$(pij-rs peers new-key)
  write_peer() {
    printf 'machine = "%s"\nlisten = "%s:7461"\n\n[[peer]]\nalias = "%s"\nurl = "http://%s:7461"\nkey = "%s"\n' "$1" "$2" "$3" "$4" "$key"
  }
  write_peer "$a" "$ip_a" "$b" "$ip_b" > ~/.pij-rs/peers.toml
  write_peer "$b" "$ip_b" "$a" "$ip_a" |
    ssh -T "$remote" 'umask 077; set -C; cat > ~/.pij-rs/peers.toml'
)
```

If interrupted, inspect **only** file ownership and permissions on both
ends. Do not rerun over an existing file or generate an independent second
key. Have the operator reconcile the partial pairing before starting either
daemon.

## Firewall and startup

The **operator** runs this UFW rule on Linux with administrative rights
(or the equivalent for the host firewall). On the existing host allow the
reverse direction with the two addresses swapped. Keep all other sources
blocked. Ensure the tunnel policy allows these flows too.

```sh
ufw allow in on tailscale0 proto tcp from <existing-ip> to <new-ip> port 7461
```

On Linux in the clone, with the tunnel up:

```sh
just rs-autostart
loginctl enable-linger "$(id -un)"    # if the recipe warns
systemctl --user status pij-rs-daemon.service
pij-rs ping
```

On the existing machine, in its clean main checkout, at the agreed time,
run `just bounce-rs` **once**. Both daemons now have their peer file.
Back in the procedure, mark the guide done and run the read-only check:

```sh
just proc PROC-fleet-0002 s0002 --key <new-alias> --done
just proc PROC-fleet-0002 s0003 --key <new-alias> --arg remote=<ssh-alias>
```
