# Codex socket delivery

**magicWand:** run an installed harness against a local model that holds a
turn open until the test releases it. `just codex-socket-contract` does this
for Codex, without using the operator's account.

**difficulties:**

- High: a fresh loaded thread refuses `thread/turns/list` until its first
  input. Read `thread/read` metadata first. A busy server can also have
  auxiliary threads; match the bound id, never the first or only loaded id.
- Medium: another worktree can replace the shared debug binary between the
  build and fixture startup. The contract uses shared-build's locked copy-out.
- Medium: removing a listener and killing the app-server are different tests.
  Renaming the private socket breaks new connections while preserving the
  attached TUI for fallback. Stopping the pane separately tests revive.
