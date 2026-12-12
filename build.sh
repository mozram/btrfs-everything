#!/bin/sh
set -eu

cd "$(dirname "$0")"

install_path=/usr/local/bin/cari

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
        cargo build --release --bin cari
        run_as_root install -D -m 0755 target/release/cari "$install_path"
        printf 'Installed cari to %s\n' "$install_path"
        exit 0
        ;;
    uninstall)
        if [ -e "$install_path" ] || [ -L "$install_path" ]; then
            run_as_root rm -f -- "$install_path"
            printf 'Removed %s\n' "$install_path"
        else
            printf 'cari is not installed at %s\n' "$install_path"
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
