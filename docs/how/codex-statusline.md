# Codex status line and automatic seat

Codex seats show pij's status line, and a hand-started Codex in tmux gets its
seat on its own. Both are installed in the Codex home (`$CODEX_HOME`, else
`~/.codex`) by a daemon boot, or at once by:

```sh
pij-rs codex-setup      # install now (additive; backs files up first)
pij-rs doctor codex     # read-only: each piece, missing or stale, with its fix
```

`just doctor` runs the doctor row. A Codex home that does not exist (Codex never
ran) is left alone.

## Delivery

`pij list` and `pij whoami` show the configured path: socket for spawned seats,
tmux for hand-started ones. The socket does not depend on footer text. If
connection fails or Codex refuses a request, the daemon logs why and uses
the existing tmux composer checks. A lost reply never triggers retyping.
`<state>/codex/<spawn-id>.sock` is a symlink. On macOS Codex 0.179 chooses
and checks `/private/tmp/codex-daemon-<euid>/` (0700) and creates its real
listener there (0600). The socket has no separate authentication: C33 trusts
the user account. For a bypass-mode seat, a same-user process that connects
can drive the thread just as it could by typing into the pane.
When the app-server stops (including `pij close --stop`), the remote TUI
exits and the pane closes. Revive the seat to reconnect.
After updating Codex run `just codex-socket-contract` before moving seats.
It uses private tmux, a private daemon and a loopback model stub.

## The status line

Codex 0.177's stable `tui.status_line` key takes only its built-in items, so
the line uses Codex's custom footer: an MCP server that advertises a
`statusline` entrypoint, read through `tui.status_line_provider`. That footer
is behind Codex's **experimental** `tui_extensions_statusline` feature; it is
the only way Codex shows text of pij's own.

The footer replaces Codex's built-in one, so it carries Codex's essentials too:

```
42% pij ⎇ main ⛓ pij-calm-otter ✉2 • GPT-X high working 104k/258k 5h 12%
```

Context used, folder, branch, the pij segment, model and reasoning, run state,
tokens, and the 5-hour limit when Codex reports one. The pij segment is:

| segment | meaning |
|---|---|
| `⛓ pij-calm-otter (reviewer)` | this session's seat and its role; `✉N` when N FYIs are held |
| `⚠ double: <seat> in %N` (red) | a second copy of a live seat's conversation ([double-seat.md](double-seat.md)) |
| `⛓ registering…` | a spawned seat the binder has not bound yet |
| `⛓ unregistered` | the pane has no seat (a hand-started Codex for its first second or so, until the startup adopt; see below) |
| `⛓ unregistered (pane held)` | the pane's seat is another process's (F198); it is never named |
| `⛓ daemon down` | the daemon did not answer within 1.5 s |
| (none) | not in tmux |

**The daemon reads this line back.** Readiness, composer recognition (before
any delivery) and the observed model all parse the Codex footer, so they
recognize this line as well as Codex's own `<model> <effort> · <cwd>`. The row
with the pij segment (`⛓` as a whole word with a seat after it, or
`⚠ double:`) is the footer. The model is the first word after `•`, and it is
read across a wrap. The line names no cwd. Codex wraps the line at its segments
and cuts it with `…` after three rows (Codex 0.177.4, with a long branch and
seat id):

| width | what the daemon reads |
|---|---|
| 80 | the model shares the seat's row |
| 60 | the model wraps onto the next row |
| 57 | the line is cut after the seat: recognized, but no model |
| 50 or less | the line is cut before the seat: nothing marks the composer, so deliveries are held `unrecognized` |

The marks are one set of constants in
`crates/harnesses/src/codex_setup.rs`, shared by this renderer and the parser,
and a test renders every pij segment and parses it back. The first version of
this line was never recognized, so every delivery to such a seat was held
`unrecognized` to the hold limit (2026-12-15, pane %1711).

**When the provider stops, delivery still works.** Codex stops reading the
line for the rest of the session after the provider misses its 5 s read three
times (on a swapping machine an idle provider can be paged out), and draws
`Status line timed out · /statusline` in its place (or `failed`,
`unavailable`). The parser reads those three lines as a footer with no model
and no cwd, so deliveries are typed as usual (2026-12-17, pane %1748: they
were held `unrecognized` before).

A render only asks `whoami --pane`. The one exception is the startup adopt
below, which happens at most once, early in the server's life, and never from a
render after that.

**What is installed in `config.toml`.** Codex writes these itself (its
`config/batchWrite`, through `codex app-server`), keeping the rest of the file;
pij first copies the file to `config.toml.bak-pij-<millis>`:

```toml
[features]
tui_extensions_statusline = true

[mcp_servers.pij-statusline]
command = "pij-rs"
args = ["statusline", "codex"]
env_vars = ["TMUX_PANE", "PIJ_SESSION_ID", "PIJ_SPAWN_ID", "PIJ_RS_STATE_DIR", "PIJ_RS_ADDR"]

[tui.status_line_provider]
server = "pij-statusline"
tool = "pij_statusline"
```

A user's own `tui_extensions_statusline = false`, or a `status_line_provider`
naming another server (or `"default"`), is reported by the installer and the
doctor and never replaced. `env_vars` matters: Codex hands an MCP server only a
fixed environment, without `TMUX_PANE`.

**The model sees one extra tool.** Codex only finds a provider through its
tool list, and hiding the tool (`enabled_tools = []`) hides the provider too.
So `pij_statusline` is listed; its description says it is display-only, and
calling it does nothing.

**Cost.** One `pij-rs statusline codex` process per Codex session (about 15 MB),
started once by Codex. Codex reads the footer about once a second; a read
launches nothing, and neither does the startup adopt (one in-process HTTP call). The daemon is asked over loopback HTTP at most once per 5 s
for a named seat (2 s otherwise, so a new seat shows soon), and the branch is
read from the repository files at most once per 5 s. Measured with two Codex
seats running: 0 daemon launches in 30 s (`pij-rs --json ping`, `spawns`) and 0
children of either status-line process in 20 s.

The SessionStart hook (below) costs about 6 launches once per session, at the
first prompt (`sh`, `date`, `mkdir`, `jq`, `pij-rs ping`, `pij-rs adopt`); a
spawned seat's hook stops after about 3. With the daemon down it instead
retries in the background: up to 30 rounds a second apart, each a `sleep` and a
`pij-rs ping`, then one adopt or a give-up log line (`date`). That is at most
about 62 launches over 30 s, once per session, never steady-state.

## The automatic seat

A hand-started Codex in tmux gets its seat at launch, with no typing, from two
places:

**1. The status-line server adopts at startup.** Codex runs SessionStart hooks
only at the first turn, not at launch, and the status-line server is the one
pij code Codex starts at launch. So, like Copilot's extension registering when
it loads and Claude's heal-adopting status line (plan 156), it adopts its own
pane: `adopt <pane> --harness codex --harness-session <thread>`, made
in-process to the daemon (no launch). It tries only in tmux, never for a seat
`pij-rs spawn` launched (`PIJ_SPAWN_ID`; the binder binds those), and only while
`whoami` says the pane has no seat at all (never over a held pane, a double or
a down daemon). It stops at the first success, after 5 tries 3 s apart, or 30 s
after the server started. Each try logs `codex:statusline:adopted` or
`codex:statusline:refused:adopt reason=…` to `~/.pij-rs/hook.log`.

**2. The SessionStart hook, at the first prompt, as the backstop.**
`<state dir>/codex-session-start-pij.sh` (`~/.pij-rs`) is listed under
`SessionStart` in `<codex home>/hooks.json`, additively and once; an older
pij-managed entry is replaced in place, and the file is backed up as
`hooks.json.bak-<millis>` before a change. The hook runs
`pij-rs adopt "$TMUX_PANE" --harness codex --harness-session <thread>` in tmux.
Outside tmux, for a seat `pij-rs spawn` launched (`PIJ_SPAWN_ID`: the Codex
binder binds it, plan 181), or on any refusal, it exits zero and logs one line
to `~/.pij-rs/hook.log` (`codex:…`). `E-RS-CONVERSATION-LIVE` also shows a
message to the human and the model, as Claude's hook does.

On a pane the startup adopt already seated, the hook's adopt is the same seat
again. It is also the path that shows the double-seat warning. Spawned seats are
bound by the daemon at launch and need neither.

**Trust.** Codex runs a user hook only once its hash is trusted
(`[hooks.state."<hooks.json path>:session_start:<group>:<handler>"]
trusted_hash`), which `/hooks` normally asks the human to approve. The
installer asks Codex for the hook's key and hash (`hooks/list`) and trusts
exactly pij's own hook, never another. A changed hook, or another SessionStart
entry inserted before pij's, changes the key or hash; the next daemon boot (or
`pij-rs codex-setup`) trusts it again, and `pij-rs doctor codex` reports it
untrusted until then. The last trust written (key and hash) is recorded in
`~/.pij-rs/codex-hook-trust`. A boot skips Codex only when that key still names
pij's hook where it sits now in `hooks.json` and `config.toml` still holds its
hash; anything else starts `codex app-server` once.

Codex's shared app-server must be off (`features.daemon_auto_start = false`)
for a hand-started Codex to hold its own thread lock, which adopt reads.
`pij-rs spawn` sets it per seat; see [pij-rs-api.md § Codex seats](pij-rs-api.md#codex-seats-plan-181).
