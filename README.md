# Btrfs Everything

A read-only Linux filesystem indexer that scans Btrfs metadata and can stream
filesystem changes with `fanotify`.

## Requirements

- Linux with Btrfs and fanotify support
- CMake 3.21 or newer
- A C11 compiler
- Sufficient privileges for Btrfs tree-search ioctls; on this system, scanning
  required running with elevated privileges
- For `--watch`, permission to open fanotify file handles (typically
  `CAP_DAC_READ_SEARCH`)

The program does not write to the filesystem. It opens the mount read-only and
uses Btrfs search/look-up ioctls and notification-only fanotify events.

## Build

```sh
./build.sh                 # Release (default)
./build.sh release
./build.sh debug           # AddressSanitizer and UndefinedBehaviorSanitizer
./build.sh clean           # Remove generated build directories
```

The executable is written to `build/release/btrfs-everything` or
`build/debug/btrfs-everything`.

## Usage

```text
btrfs-everything <Btrfs-mount-point> [search-substring] [--watch] [--include-snapshots]
```

Examples:

```sh
sudo ./build/release/btrfs-everything /mnt/btrfs
sudo ./build/release/btrfs-everything /mnt/btrfs documents
sudo ./build/release/btrfs-everything /mnt/btrfs documents --watch
sudo ./build/release/btrfs-everything /mnt/btrfs --include-snapshots
```

- Without a search term, prints the first 25 indexed full paths.
- A search term matches a case-insensitive substring of the full path.
- Read-only subvolumes are skipped by default. Pass `--include-snapshots` to
  include them.
- `--watch` prints filesystem changes after the initial scan. Stop it with
  Ctrl-C or SIGTERM.

Discovery, metadata-scan, path-reconstruction timings, and entry counts are
written to standard error; paths and live events are written to standard
output.

The watcher uses `open_by_handle_at` to resolve parent directory handles.
Depending on system policy, watching may need elevated privileges even when
the initial scan succeeds.
