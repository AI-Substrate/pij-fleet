# Fleet-loss watcher

This draft is alert-only. It does not revive seats or restart processes, and its
launchd template is not installed. Review and explicit approval are required
before enabling it.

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
