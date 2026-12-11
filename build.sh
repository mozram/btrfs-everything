#!/bin/sh
set -eu

cd "$(dirname "$0")"

if [ "$#" -gt 1 ]; then
    printf 'Usage: %s [release|debug|clean]\n' "$0" >&2
    exit 2
fi

configuration=${1:-release}
case "$configuration" in
    clean)
        cargo clean
        exit 0
        ;;
    release|debug)
        ;;
    *)
        printf 'Unknown build configuration: %s\n' "$configuration" >&2
        printf 'Usage: %s [release|debug|clean]\n' "$0" >&2
        exit 2
        ;;
esac

if [ "$configuration" = release ]; then
    cargo build --release
else
    cargo build
fi
