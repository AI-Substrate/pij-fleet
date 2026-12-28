# Add a machine pair

Use the default state directory, verified SSH and Python 3.11+ on both
machines. Either or both may already have peers. Use their existing machine
aliases and the actual addresses each peer can reach. Substitute the angle-bracket placeholders,
including the brackets. Coordinate a single writer and a restart window.

Choose one network for the pair:

- **Tailscale (default):** use both Tailscale IPv4 addresses. HTTP travels
  inside the encrypted tunnel.
- **Plain LAN (explicit opt-in):** reserve both private IPv4 addresses in
  the router's DHCP settings first. **The key and messages cross the LAN
  unencrypted.** SSH protects setup only. Anyone able to read that traffic
  can impersonate a peer. Use only on a trusted LAN with operator approval.
  Set `network=lan` below. The helper sets top-level `insecure_listen = true`
  alongside `listen` on each host, never inside a `[[peer]]` table.

An existing `listen = "0.0.0.0:7461"` with `insecure_listen = true` already
covers either network. The helper preserves both settings. Supply the host's
actual Tailscale or LAN address, never `0.0.0.0`, for its peer URL and
firewall rule. A different specific listener conflicts: do not switch it
and break existing peers. See `docs/how/pij-federation.md`.

## Fresh Linux host

For an installed peer, skip the clone and install. Ensure both checkouts
contain this procedure and adjust the remote checkout path below if needed.
Otherwise meet the `README.md` prerequisites, plus `lsof`, a systemd user session and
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

From the existing checkout in Bash, use a verified SSH config alias. Both
preflights run before minting a key. The helper creates a missing file or
backs up an existing `~/.pij-rs/peers.toml` as `peers.toml.bak-…` beside
it and appends one `[[peer]]`. Both files are 0600. It refuses duplicate
aliases, unsafe files and conflicting listeners. Only the backup path is
printed; the key goes to each helper on stdin, never in argv.

```bash
(
  set +x
  set -euo pipefail
  helper=docs/project/procedures/fleet/PROC-fleet-0002-pair-machines/add-peer.py
  network=tailscale
  remote='<ssh-alias>'
  a='<existing-alias>'; b='<new-alias>'
  ip_a='<existing-ip>'; ip_b='<new-ip>'
  here() { python3 "$helper" "$1" "$network" "$a" "$ip_a" "$b" "$ip_b"; }
  there() {
    ssh -T "$remote" python3 "pij-fleet/$helper" "$1" "$network" "$b" "$ip_b" "$a" "$ip_a"
  }
  here check
  there check </dev/null
  key=$(pij-rs peers new-key)
  printf '%s\n' "$key" | here add
  printf '%s\n' "$key" | there add
)
```

The two writes are not one transaction. If interrupted, do not restart or
generate a second key. On each changed host restore its exact backup with
`mv <backup-path> ~/.pij-rs/peers.toml` or move a freshly created file aside
privately before retrying both ends. Never display either file.

## Firewall and startup

The **operator** runs only the matching UFW rule on Linux with administrative rights
(or the equivalent for the host firewall). On the existing host allow the
reverse direction with the two addresses swapped. Keep all other sources
blocked. For Tailscale ensure the tunnel policy allows these flows too.

```sh
# Tailscale
ufw allow in on tailscale0 proto tcp from <existing-ip> to <new-ip> port 7461
# OR plain LAN: one reserved source address, not a subnet
ufw allow in on <lan-interface> proto tcp from <existing-ip> to <new-ip> port 7461
```

On Linux in the clone, with the chosen address up:

```sh
just rs-autostart
loginctl enable-linger "$(id -un)"    # if the recipe warns
just bounce-rs                        # only if this daemon was already running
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
