#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
cd "$script_dir"

./build.sh release

if ! command -v busctl >/dev/null 2>&1; then
    printf 'busctl is required to manage the cari KRunner D-Bus service.\n' >&2
    exit 1
fi

krunner_was_running=0
if command -v pgrep >/dev/null 2>&1 && pgrep -x krunner >/dev/null 2>&1; then
    if ! command -v kquitapp6 >/dev/null 2>&1; then
        printf 'KRunner is active, but kquitapp6 is unavailable; refusing to replace the runner.\n' >&2
        exit 1
    fi
    kquitapp6 krunner
    krunner_was_running=1
elif ! command -v pgrep >/dev/null 2>&1; then
    printf 'pgrep is unavailable; KRunner may need a manual restart after installation.\n' >&2
fi

runner_status=$(busctl --user status org.cari.KRunner 2>/dev/null) || runner_status=
if [ -n "$runner_status" ]; then
    runner_pid=$(printf '%s\n' "$runner_status" | sed -n 's/^PID=//p')
    case "$runner_pid" in
        ''|*[!0-9]*)
            printf 'Could not identify the active org.cari.KRunner process; refusing to replace it.\n' >&2
            exit 1
            ;;
    esac
    if [ -r "/proc/$runner_pid/comm" ]; then
        IFS= read -r process_name < "/proc/$runner_pid/comm"
        if [ "$process_name" != "cari-krunner" ]; then
            printf 'org.cari.KRunner is owned by unexpected process %s; refusing to stop it.\n' \
                "$process_name" >&2
            exit 1
        fi
        kill -TERM "$runner_pid"
        wait_attempt=0
        while [ "$wait_attempt" -lt 50 ] && [ -r "/proc/$runner_pid/comm" ]; do
            IFS= read -r process_name < "/proc/$runner_pid/comm" || process_name=
            [ "$process_name" = "cari-krunner" ] || break
            sleep 0.1
            wait_attempt=$((wait_attempt + 1))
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

binary="$HOME/.local/bin/cari-krunner"
desktop_dir="$HOME/.local/share/krunner/dbusplugins"
service_dir="$HOME/.local/share/dbus-1/services"
service_template="$script_dir/org.cari.KRunner.service"
service_tmp="$service_dir/org.cari.KRunner.service.tmp.$$"

mkdir -p "$HOME/.local/bin" "$desktop_dir" "$service_dir"
install -m 0755 "$script_dir/build/release/cari-krunner" "$binary"
install -m 0644 "$script_dir/cari-search.desktop" "$desktop_dir/cari-search.desktop"

escaped_binary=$(printf '%s' "$binary" | sed 's/[\\&|"]/\\&/g')
sed "s|@CARI_KRUNNER_EXEC@|$escaped_binary|g" "$service_template" > "$service_tmp"
install -m 0644 "$service_tmp" "$service_dir/org.cari.KRunner.service"
rm -f -- "$service_tmp"

if [ -n "${CARI_SOCKET:-}" ]; then
    if ! command -v dbus-update-activation-environment >/dev/null 2>&1; then
        printf 'CARI_SOCKET is set, but dbus-update-activation-environment is unavailable.\n' >&2
        exit 1
    fi
    dbus-update-activation-environment "CARI_SOCKET=$CARI_SOCKET"
fi

if command -v busctl >/dev/null 2>&1; then
    busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus ReloadConfig >/dev/null
else
    printf 'busctl is unavailable; reload the user D-Bus activation configuration manually.\n' >&2
fi

if [ "$krunner_was_running" -eq 1 ]; then
    printf 'KRunner was stopped; it will reload the runner when it starts again.\n'
else
    printf 'KRunner was not detected; it will load the runner when it starts.\n'
fi

printf 'Installed cari-krunner to %s\n' "$binary"
if command -v busctl >/dev/null 2>&1; then
    busctl --user call org.cari.KRunner /runner org.kde.krunner1 Match s cari >/dev/null
    printf 'D-Bus runner verification passed\n'
else
    printf 'Verify D-Bus activation with: busctl --user call org.cari.KRunner /runner org.kde.krunner1 Match s cari\n'
fi

socket_path=${CARI_SOCKET:-/run/cari/search.sock}
if [ -S "$socket_path" ] && command -v socat >/dev/null 2>&1; then
    printf '25\tcari\n' | socat -t 2 - "UNIX-CONNECT:$socket_path" >/dev/null
    printf 'Socket query verification passed\n'
else
    printf 'Start cari watch, then verify the socket with:\n'
    printf "  printf '25\\tcari\\n' | socat -t 2 - UNIX-CONNECT:%s\n" "$socket_path"
fi
