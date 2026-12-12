#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
cd "$script_dir"

./build.sh release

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

if command -v kquitapp6 >/dev/null 2>&1 && pgrep -x krunner >/dev/null 2>&1; then
    kquitapp6 krunner
else
    printf 'KRunner is not running; the runner will be available when it starts.\n'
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
