# pij-firm-quelea: F281's shared-build signal flakes, the real causes

**magicWand:** a one-line way to run any vitest file in a Linux container from
a macOS checkout (`just test-linux <file> [--loop N]`). Both flakes were
Linux-dominant, and the first hour went to building a dependency-free repro
driver because the worktree's `node_modules` are macOS links.

**What shipped:**
- `shared-build.sh` runs no command substitution once its traps are set. A
  SIGINT that lands while bash runs `$(…)` can be lost: the trap never runs and
  cargo goes on. Every value now comes through `read -r … < <(cmd)`. A
  structural test holds the rule.
- The monitor's deadlines are one second past mark + limit. `$SECONDS` ticks
  with the wall clock, so a 1 s limit had fallen a few ms in, on finished runs.

**difficulties:**
- The first theory (bash's documented wait-and-cooperative-exit rule for a
  SIGINT during a foreground command) fitted the evidence, but a valid probe
  lost 0 of 200. Only a timestamped xtrace (`PS4='+ $EPOCHREALTIME $BASHPID '`,
  `BASH_XTRACEFD`) put the lost signal inside `$(ps)`. Measure the shape before
  you believe the mechanism.
- Two probes reported 100% loss because their bash ran as a background job of
  a non-interactive shell, which starts it with SIGINT ignored, and bash cannot
  trap that. A probe that always fails is measuring itself.
- A traced copy of the script outside `harness/scripts/` failed with exit 2:
  it runs `nice19.sh` from its own directory.
