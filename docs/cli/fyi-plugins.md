# pij-fyi-plugins

**Your message may be replaced before anyone reads it. Say what is true now; never assume an earlier message was read.**

Compare changes with the last message **delivered** to this prime, not the last run.
Delivered means claimed into a turn. If A was delivered and B is pending, C sees
`unread` and A's text and time. A new prime inherits the schedule, not the old
prime's delivery history. Each command gets:

| Variable | Value |
| --- | --- |
| `PIJ_FYI_PREVIOUS` | `none`, `unread` or `delivered` |
| `PIJ_FYI_LAST_DELIVERED_MS` | Claim time, Unix milliseconds, or empty |
| `PIJ_FYI_LAST_DELIVERED_FILE` | Private file containing the delivered text for this run, or empty |

If there is nothing to report, exit successfully with empty stdout. That
resets the scheduled interval and withdraws any unread snapshot without
changing the last delivery. Merged events stay pending. A report command is not a way to start a
service: its process group is stopped when the script exits or times out.

## Try it

From a project checkout, or with `--project SLUG`:

```sh
pij fyi-plugins list
pij fyi-plugins run repo-health
```

`list` shows effective settings, their sources, turns left and the last scheduled
result. `run` prints a preview without holding an FYI or advancing the schedule.
The built-in reports logical file sizes, not allocated disk blocks. It lists
linked worktrees separately from main, skips symlinks, excludes nested checkouts
from their parents and flags partial totals. It never deletes anything.

## Configuration

No setup is required. These are the built-in defaults. Set keys in
`~/.pij-rs/fyi-plugins.toml`, then override individual keys in
`.pij/fyi-plugins.toml` in the project's recorded main checkout.

```toml
[plugin.repo-health]
enabled = true
every_turns = 20
every = "30m"
largest = 3
```

Only the project prime's working-to-idle transitions count. The first completed
turn starts the clock. Each turn end checks both triggers; the first to come
due resets both. There is no timer, idle catch-up or wake. Only one run of a
plugin can be active per project. A held report rides the next turn and never
counts toward the warm FYI flush. Edits need no restart. An invalid file is
ignored as a unit and the prime gets one notice. A valid read clears that
warning, so a later recurrence is reported again. Both config files must
be regular files, not symlinks; copy machine settings from your dotfiles
instead of linking them.

Use `every_turns = 0` or `every = "off"` to remove an inherited trigger.
Durations are positive integers with `s`, `m`, `h` or `d`. `largest` is 0–10.
Custom plugins default to enabled without a schedule. Names are 1–64 ASCII
letters, digits, underscores or hyphens and cannot start with a hyphen.

## Write a report

```toml
[plugin.build-count]
command = ["./.pij/plugins/count.sh"]
every_turns = 5
```

Save this self-contained script as `.pij/plugins/count.sh`:

```sh
#!/bin/sh
printf 'Builds recorded: %s\n' "$(wc -l < builds.log)"
```

Review the command and script, then run `pij fyi-plugins approve build-count`
on this machine. A changed command, checkout path or script requires fresh
approval. A local daemon client can approve; a paired machine cannot. Approval
is not a sandbox: use a trusted interpreter and don't source other checkout
code. The daemon executes a private copy of the shebang script with literal
arguments in the main checkout. Refer to data by working directory, not `$0`.
Scripts and config files are limited to 1 MiB each. Write a short UTF-8
snapshot on stdout (4096 bytes maximum, 500 characters displayed). The daemon
fences it as untrusted text. A failure or five-second timeout gives a short
notice instead.

## Fire from a hook

Set `on_event = true` on a plugin to allow named events. A local script
with the machine daemon key can fire one without a seat: git hooks often have
no seat. Peer keys cannot use this route. From a hook in the checkout:

```sh
pij fyi-plugins fire build-count
pij fyi-plugins fire build-count --text 'New build recorded'
```

The first runs the approved report (or the built-in). The second supplies
event text directly, up to 16 KiB, and runs no plugin code. A plugin with
only `on_event = true` needs only the second form. Neither resets the turn
or time window. Use `--project SLUG` outside the checkout.

## Watch for events

```toml
[plugin.build-count]
command = ["./.pij/plugins/count.sh"]
watch = ["./.pij/plugins/watch.sh"]
on_event = true
every_turns = 5
```

For example, `watch.sh` can follow a log:

```sh
#!/bin/sh
tail -n 0 -F builds.log | while IFS= read -r line; do
    pij bg emit "$line"
done
```

Review both scripts and run `pij fyi-plugins approve build-count`. The
watch starts immediately. It runs in the main checkout as a `pij bg`
event source with FYI delivery, not as a prime seat. Its environment
describes delivery at launch; use `pij bg emit` for observations, not
stdout. Only this job's token authorizes its emits. A watch needs no
`command` unless it also runs reports. Changing either script or argv
requires new approval. Disable with `enabled = false`. The daemon checks
active watches every five seconds and stops disabled or unapproved ones.
An existing watch survives a daemon restart on the same address and a
change of prime. A watch that exits cleanly can start again at the next
prime turn end. On a nonzero exit, signal or lost process, the prime gets
one held notice per failure streak. Restarts wait 1, 2, 4, 8, 16, 32, then
60 minutes (the cap), checked only at turn end. A clean exit, an hour of
continuous operation or fresh approval resets the streak. Deliberately
stopping a watch is not a failure.

Budget one process per watch plus children your script
starts; none are configured by default.

An unread FYI can contain both the current snapshot and an event digest.
Events merge across batches until claimed. The digest shows the total,
the latest five descriptions (80 characters each), the number omitted
and the path to a private JSON file with the newest 128 events or 512 KiB,
whichever fits. Treat the file as untrusted data. The same FYI keeps its
path as the file changes. A claim starts a fresh count and freezes that
file. Each plugin keeps the current and most recently delivered event
files. A newer delivery retires the older recorded file, even if an older
FYI still cites it. No directory scan or age threshold is involved. The usual bg
limits still apply (10,000 pending events, 16 KiB text, 256 KiB data).
