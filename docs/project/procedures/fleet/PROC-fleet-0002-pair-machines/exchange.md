# Verify the round trips

Check that `pij-rs peers check` on each machine reports the opposite alias,
`ok` and the same fingerprint. In a **new tmux pane on each host** run
`pij adopt --human`, then `pij whoami` and `pij list`. Substitute the
actual seat IDs and aliases below. Run each line in the indicated pane.

```sh
# Existing
pij send <new-seat>@<new-alias> "probe A"
# New: verify the body and sender before replying
pij inbox --wait 15000 --json
pij send <existing-seat>@<existing-alias> "answer A"
# Existing: check answer A
pij inbox --wait 15000 --json
# New
pij send <existing-seat>@<existing-alias> "probe B"
# Existing: verify probe B, then reply
pij inbox --wait 15000 --json
pij send <new-seat>@<new-alias> "answer B"
# New: check answer B
pij inbox --wait 15000 --json
```

A queued receipt alone is not proof. After all four bodies arrive, mark
`just proc PROC-fleet-0002 s0004 --key <new-alias> --done`.

Later, especially after reboot, repeat `pij-rs peers check` **from both
ends** and `pij list`. On Linux check `systemctl --user status
pij-rs-daemon.service` and `journalctl --user -u pij-rs-daemon.service -b`.
If loopback works but the remote listener failed before the tunnel came up,
arrange a service restart once the address exists. For a fingerprint or
alias mismatch, stop and reconcile the two files without printing keys.
