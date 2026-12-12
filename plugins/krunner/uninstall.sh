#!/bin/sh
set -eu

binary="$HOME/.local/bin/cari-krunner"
desktop="$HOME/.local/share/krunner/dbusplugins/cari-search.desktop"
service="$HOME/.local/share/dbus-1/services/org.cari.KRunner.service"

if command -v pgrep >/dev/null 2>&1 && pgrep -x krunner >/dev/null 2>&1; then
    if command -v kquitapp6 >/dev/null 2>&1; then
        kquitapp6 krunner
    else
        printf 'KRunner is active, but kquitapp6 is unavailable; close KRunner manually.\n' >&2
    fi
fi

if command -v busctl >/dev/null 2>&1; then
    if status=$(busctl --user status org.cari.KRunner 2>/dev/null); then
        runner_pid=$(printf '%s\n' "$status" | sed -n 's/^PID=//p')
        case "$runner_pid" in
            ''|*[!0-9]*)
                printf 'Could not identify the cari-krunner process; leaving runner files in place.\n' >&2
                exit 1
                ;;
        esac
        if [ -r "/proc/$runner_pid/comm" ]; then
            IFS= read -r process_name < "/proc/$runner_pid/comm"
            if [ "$process_name" != "cari-krunner" ]; then
                printf 'D-Bus name is owned by unexpected process %s; refusing to stop it.\n' \
                    "$process_name" >&2
                exit 1
            fi
            kill -TERM "$runner_pid"
            attempt=0
            while [ "$attempt" -lt 50 ] && [ -r "/proc/$runner_pid/comm" ]; do
                IFS= read -r process_name < "/proc/$runner_pid/comm" || process_name=
                [ "$process_name" = "cari-krunner" ] || break
                sleep 0.1
                attempt=$((attempt + 1))
            done
            if [ -r "/proc/$runner_pid/comm" ]; then
                IFS= read -r process_name < "/proc/$runner_pid/comm" || process_name=
                if [ "$process_name" = "cari-krunner" ]; then
                    printf 'cari-krunner process %s did not exit after SIGTERM.\n' "$runner_pid" >&2
                    exit 1
                fi
            fi
        fi
    fi
fi

rm -f -- "$desktop" "$service" "$binary"
if command -v busctl >/dev/null 2>&1; then
    busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus ReloadConfig >/dev/null
else
    printf 'busctl is unavailable; reload the user D-Bus activation configuration manually.\n' >&2
fi
printf 'Removed cari-krunner, its KRunner entry, and its D-Bus activation file.\n'
printf 'The cari watch process and its socket were left untouched.\n'
