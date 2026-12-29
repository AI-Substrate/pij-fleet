#!/usr/bin/env bash
set -eu
unit=pij-rs-daemon.service
dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
file="$dir/$unit"

render() {
    local prefix
    prefix=$(npm prefix -g)
    printf '%s\n' '[Unit]' 'Description=pij daemon (pij-rs)' 'StartLimitIntervalSec=0' '' \
        '[Service]' 'ExecStart=%h/.local/share/pij/bin/pij-rs daemon'
    for setting in "PATH=$prefix/bin:$PATH" "PIJ_RETIRED_HARNESSES=${PIJ_RETIRED_HARNESSES-pi}" \
        "PIJ_TELEGRAM_ENV=${PIJ_TELEGRAM_ENV:-$HOME/.pij/telegram.env}" "PIJ_IDLE_NUDGE=$1"; do
        # Environment= interprets backslashes, quotes and systemd % specifiers.
        [[ $setting != *$'\n'* && $setting != *$'\r'* ]] || return 1
        setting=${setting//\\/\\\\}
        setting=${setting//\"/\\\"}
        printf 'Environment="%s"\n' "${setting//%/%%}"
    done
    cat <<'UNIT'
# Stop only the daemon; its tmux server and live seats must survive a restart.
KillSignal=SIGINT
KillMode=process
TimeoutStopSec=30
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
UNIT
}

case $1 in
    render) render "$2" ;;
    state)
        # A restarting service still owns the next start. Never race it with nohup.
        if state=$(systemctl --user show "$unit" -p ActiveState --value 2>/dev/null); then
            case "$state" in
                inactive|failed) if [[ -e $file ]]; then echo inactive; else echo no; fi ;;
                active|activating|reloading|deactivating) echo active ;;
                *) echo "Unexpected $unit state: $state" >&2; exit 1 ;;
            esac
        elif [[ -e $file ]]; then
            echo "Cannot check $unit; check systemctl --user status $unit before bouncing" >&2
            exit 1
        else
            echo no
        fi ;;
    on)
        command -v lsof >/dev/null || { echo "Install lsof before rs-autostart" >&2; exit 1; }
        mkdir -p "$dir"
        tmp=$(mktemp "$file.XXXXXX")
        trap 'rm -f "$tmp"' EXIT
        render "$2" >"$tmp"
        mv "$tmp" "$file"
        systemctl --user daemon-reload
        systemctl --user enable "$unit"
        if [[ $(loginctl show-user "$(id -un)" -p Linger --value || true) != yes ]]; then
            echo "For startup at boot without login, run: loginctl enable-linger $(id -un)" >&2
        fi
        if lsof -nP -iTCP:7461 -sTCP:LISTEN -t >/dev/null; then
            echo "$unit enabled; port 7461 already in use. Run just bounce-rs to apply."
        else
            systemctl --user start "$unit"
        fi ;;
    off)
        [[ -e $file ]] || exit 0
        systemctl --user disable --now "$unit"
        rm "$file"
        systemctl --user daemon-reload ;;
    *) exit 2 ;;
esac
