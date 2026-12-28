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
resets the scheduled interval without sending an FYI, reporting an error
or replacing an unread report. A report command is not a way to start a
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
ignored as a unit and the prime gets one notice.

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
