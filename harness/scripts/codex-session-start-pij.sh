#!/bin/sh
# Codex SessionStart hook: give a hand-started Codex in tmux its pij seat.
# Managed by pij: the daemon installs it at ~/.pij-rs/codex-session-start-pij.sh
# and lists it under SessionStart in <codex home>/hooks.json
# (docs/how/codex-statusline.md). Never fails Codex's start: every refusal
# exits zero and is logged to $PIJ_RS_STATE_DIR/hook.log.
set -u

state_dir=${PIJ_RS_STATE_DIR:-}
if [ -z "$state_dir" ]; then
    [ -n "${HOME:-}" ] || exit 0
    state_dir=$HOME/.pij-rs
fi
mkdir -p "$state_dir" 2>/dev/null || exit 0
log_file=$state_dir/hook.log
log_line() {
    printf '%s codex:%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$1" >>"$log_file" 2>/dev/null || :
}

if [ -z "${TMUX_PANE:-}" ]; then
    log_line "skip:no-tmux"
    exit 0
fi
# A seat `pij-rs spawn` launched is bound by the daemon's Codex binder, which
# holds the spawn's own evidence (plan 181). Adopting its pane here would race
# that bind, so a spawned Codex leaves it alone. This can only spare a pane.
if [ -n "${PIJ_SPAWN_ID:-}" ]; then
    log_line "skip:spawned pane=$TMUX_PANE"
    exit 0
fi
# The payload's session_id is the Codex thread; the daemon cross-checks it
# against the thread lock the pane's Codex holds.
input=""
IFS= read -r input 2>/dev/null || :
session=$(printf '%s' "$input" | jq -r '.session_id // empty' 2>/dev/null) || session=""
adopt() {
    if [ -n "$session" ]; then
        pij-rs adopt "$TMUX_PANE" --harness codex --harness-session "$session" 2>&1
    else
        pij-rs adopt "$TMUX_PANE" --harness codex 2>&1
    fi
}

# Plan 174: a second copy of a live seat's conversation is the one refusal the
# human must see, not only the log. The code is pinned to the Rust constant by
# the script tests.
double_seat_code=E-RS-CONVERSATION-LIVE
warn_double_seat() {
    case "$1" in
        *"$double_seat_code"*) ;;
        *) return 0 ;;
    esac
    printf '%s' "$double_seat_code${1#*"$double_seat_code"}" | tr '\n' ' ' |
        jq -cRs '{systemMessage: ("⚠ pij double seat: " + .),
                  hookSpecificOutput: {hookEventName: "SessionStart",
                    additionalContext: ("pij: this window is a second copy of a conversation that is live as another pij seat, so pij verbs here are refused. Tell the human: " + .)}}' 2>/dev/null || :
}

if pij-rs ping >/dev/null 2>&1; then
    if adopt_output=$(adopt); then
        log_line "adopted pane=$TMUX_PANE"
        printf '%s\n' '{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"pij automatically adopted this Codex session."}}'
    else
        log_line "refused:adopt pane=$TMUX_PANE reason=$(printf '%s' "$adopt_output" | tr '\n' ' ')"
        warn_double_seat "$adopt_output"
    fi
    exit 0
fi

# The daemon is not up yet (a reboot races it). Retry in the background for
# about 30 s so Codex's start is never held.
log_line "wait:no-daemon pane=$TMUX_PANE"
(
    tries=${PIJ_RS_HOOK_RETRIES:-30}
    while [ "$tries" -gt 0 ]; do
        sleep 1
        tries=$((tries - 1))
        pij-rs ping >/dev/null 2>&1 || continue
        if adopt_output=$(adopt); then
            log_line "adopted:retry pane=$TMUX_PANE"
        else
            log_line "refused:adopt pane=$TMUX_PANE reason=$(printf '%s' "$adopt_output" | tr '\n' ' ')"
        fi
        exit 0
    done
    log_line "gave-up:no-daemon pane=$TMUX_PANE"
) </dev/null >/dev/null 2>&1 &
exit 0
