# Fleet-loss watcher

This draft only alerts unless started with `--revive-leads` (see *Lead return*).
It never stops a process, and its launchd template is not installed. Review and
explicit approval are required before enabling it.

The watcher samples the whole fleet every 60 seconds. It alerts on 10 distinct
unexplained losses within 60 seconds, or at least five representing 20% of the
pre-loss baseline within five minutes. **Slow attrition is not covered**: ten
seats lost one at a time over an hour does not trigger an alert. Explicit closes
do not count.

During a valid Desk restart hold, expected tmux unavailability does not page.
The watcher retains evidence of seats lost during the hold and, after a
five-minute grace period, applies the same mass-loss thresholds to those still
missing. Desk's restart flow reports smaller numbers of missing seats separately.
Deaths observed before the hold are not suppressed.

The watcher queues alerts independently for Outpost and Telegram. It continues
retrying undelivered transient failures every 30 minutes after the first two
hours, including beyond 24 hours. An undelivered alert stays red in the
heartbeat. Definite non-rate-limit client rejections are not retried. A Telegram
retry can appear twice and is labelled `repeat`; acceptance does not prove it
was seen.

The Outpost Projects heartbeat reader is maintained separately; it is not part
of this change. A dry-run heartbeat is degraded because delivery is disabled.
The launchd template defaults to dry-run and needs its executable and log
placeholders configured before any later approved installation.

Run the fake-only regression suite with `just mass-loss-test`. Predicted idle
cost is two child launches per minute for the whole machine, not per seat;
live before-and-after measurement and live alert delivery remain unverified.

## Lead return (`--revive-leads`, off by default)

After a detected mass loss, the watcher revives each lost project lead once. The
list is the one it saved **before** the loss. Outpost's lead goes first, then
projects by name, 2 seconds apart. It waits 2 minutes after detection.

Each revive uses `pij-rs revive` with the recorded conversation and model, never
`--fresh` or `--plain`. These are skipped and named in the alert:

- a lead still running, or whose old PID cannot be ruled out;
- a lead retired on purpose, or whose conversation, harness or model changed;
- a designated project whose lead is not in the saved list, with the reason;
- a Claude-harness lead (a cold resume is a full-price re-read);
- a seat with an unresolved recovery intent from this boot (the alert carries
  Desk's clear command).

Only the daemon's own structured refusal, given before it creates a pane, closes
an intent as refused. Any other failure leaves it open and the alert says so.

It waits while Desk holds its recovery lock or restart hold, and gives up after
30 minutes. There is at most one recovery per 30 minutes. If tmux is gone, only
Desk's absent-only starter starts it. It never restarts tmux or the daemon.

A lead counts as **back** only when a new process holds the saved harness,
conversation and model, and it runs `pij report now 'back <incident>'`
after receiving one message from `pij-fleet-watch`. After 15 minutes without
that it is **stuck**; a later report sends one "late, now back" line.

### See what it would do

`--show-recovery-plan` prints who would be revived, with model, conversation and
tmux window, treating every lead recorded now as lost. It names every designated
project, as `would return` or `skipped: reason`. It launches and sends nothing.
`--dry-run --revive-leads` logs the plan after a real detection.

### Enable

1. Copy Desk's two reviewed files into `desk-pin/` beside the watcher (or set
   `PIJ_FLEET_DESK_DIR`), from a `desktop-session` checkout:

   ```bash
   R=0fbcd9f15327d99a2d072d6fb54fc9c34ad381c9
   mkdir -p desk-pin
   git -C <desktop-session> show $R:bin/desk_recovery.py > desk-pin/desk_recovery.py
   git -C <desktop-session> show $R:bin/desk_launch.py > desk-pin/desk_launch.py
   ```

   The watcher runs only bytes matching the hashes in `mass_loss_live.py`.
2. Add `--revive-leads` to the job's `ProgramArguments`, alongside `--alerts`.
   This is a separate approval; the alert-only install steps do not add it.

If recovery cannot start, detection and alerts carry on and one "cannot start"
alert is sent. To turn it off, remove the flag and reload the job.

**Cost:** off, no extra work. On and idle, a few local database reads every 10
seconds and no child launches, whatever the number of seats.

**Unverified:** no live revive, live recovery message to a revived lead, or
start of tmux from the launchd job has been run.
