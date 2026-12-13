#!/bin/sh
set -eu

cd "$(dirname "$0")"

install_path=/usr/local/bin/cari
unit_path=/etc/systemd/system/cari-watch.service
unit_name=cari-watch.service
config_path=/etc/cari/watch.conf

usage() {
    printf 'Usage: %s [release|debug|clean|install|uninstall]\n' "$0" >&2
}

run_as_root() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo "$@"
    else
        printf 'Run this command as root or install sudo.\n' >&2
        return 1
    fi
}

if [ "$#" -gt 1 ]; then
    usage
    exit 2
fi

configuration=${1:-release}
case "$configuration" in
    clean)
        cargo clean
        exit 0
        ;;
    install)
        if [ -e "$unit_path" ] || [ -L "$unit_path" ]; then
            if ! command -v systemctl >/dev/null 2>&1; then
                printf 'systemctl is required to safely update %s.\n' "$unit_name" >&2
                exit 1
            fi
            if systemctl is-active --quiet "$unit_name"; then
                run_as_root systemctl stop "$unit_name"
                printf 'Stopped active %s before installing.\n' "$unit_name"
            fi
        fi
        cargo build --release --bin cari
        run_as_root install -D -m 0755 target/release/cari "$install_path"
        if [ -e "$config_path" ] || [ -L "$config_path" ]; then
            printf 'Preserving existing config at %s\n' "$config_path"
        else
            run_as_root install -D -m 0644 examples/watch.conf "$config_path"
            printf 'Installed initial config at %s; review watch_root and ignore paths.\n' "$config_path"
        fi
        run_as_root install -D -m 0644 systemd/cari-watch.service "$unit_path"
        run_as_root systemctl daemon-reload
        printf 'Installed cari to %s\n' "$install_path"
        printf 'Installed %s; it remains disabled until you enable it.\n' "$unit_name"
        exit 0
        ;;
    uninstall)
        if [ -e "$unit_path" ]; then
            if ! command -v systemctl >/dev/null 2>&1; then
                printf 'systemctl is required to stop and remove %s.\n' "$unit_name" >&2
                exit 1
            fi
            run_as_root systemctl disable --now "$unit_name"
            run_as_root rm -f -- "$unit_path"
            run_as_root systemctl daemon-reload
            printf 'Removed %s\n' "$unit_path"
        fi
        if [ -e "$install_path" ] || [ -L "$install_path" ]; then
            run_as_root rm -f -- "$install_path"
            printf 'Removed %s\n' "$install_path"
        else
            printf 'cari is not installed at %s\n' "$install_path"
        fi
        if [ -e "$config_path" ]; then
            printf 'Preserved config at %s\n' "$config_path"
        fi
        exit 0
        ;;
    release|debug)
        ;;
    *)
        printf 'Unknown build configuration: %s\n' "$configuration" >&2
        usage
        exit 2
        ;;
esac

if [ "$configuration" = release ]; then
    cargo build --release
else
    cargo build
fi
