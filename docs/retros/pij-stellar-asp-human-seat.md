# pij-stellar-asp: `pij adopt --human` (human-window seats)

**Brief:** `scratch/prime/feature-human-seat.md` (Jordan's go, 2026-12-17).

## What shipped

`Harness::Human` (`human`): a person's plain tmux shell adopts as a seat bound to
the pane's shell; mail queues and is pulled with `pij inbox --wait` from that pane;
no typing, tapping, cold-wake, revive, controls or idle nudges; closing it as its
parent needs `--why`. Proven live on a private daemon and private tmux server.

## Difficulties

- **The live proof's shells silently ran the fleet `pij-rs`.** A private tmux
  server started with `env -i` still gave its windows the full login PATH, and an
  interactive zsh's rc put `~/.npm-global/bin` first. So the private daemon window
  first ran the fleet binary, and later the CLI side did, producing a confusing
  `unknown variant human` decode error (an old CLI reading a new daemon). Fix used:
  in each proof shell, `export PATH=<proof dir>:$PATH; hash -r` and print
  `which pij-rs; pij-rs --version` before anything else. `stretch:` a `just`
  recipe that stands up a private daemon + private tmux server with the branch
  binary pinned (the governance fixture does this for tests, not for humans).
- **PTY exhaustion fails tmux tests as `fork failed: Device not configured`.**
  The machine's main tmux server held 373 PTYs; `crates/tmux/tests/control_mode.rs`
  could not create its servers. Nothing in this change touches that path.
- **Exhaustive matches caught only some `Harness` choices.** The compiler flagged
  every `match`, but `== Harness::Copilot`, `matches!(…, Omp | Pi)` and the drain
  worker's kinds filter needed reading by hand; the drain worker would have
  claimed and deferred human rows every tick without it.

## magicWand

A `Harness` capability table (`types_into_pane`, `has_session`, `tappable`,
`revivable`, …) consulted everywhere instead of per-site `==` checks, so a new
harness kind is one row and the compiler finds every consumer.
