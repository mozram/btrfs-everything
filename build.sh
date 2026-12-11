#!/bin/sh
set -eu

cd "$(dirname "$0")"

if [ "$#" -gt 1 ]; then
    printf 'Usage: %s [release|debug|clean]\n' "$0" >&2
    exit 2
fi

preset=${1:-release}
case "$preset" in
    clean)
        cmake -E rm -rf build
        exit 0
        ;;
    release|debug)
        ;;
    *)
        printf 'Unknown build preset: %s\n' "$preset" >&2
        printf 'Usage: %s [release|debug|clean]\n' "$0" >&2
        exit 2
        ;;
esac

cmake --preset "$preset"
cmake --build --preset "$preset"
