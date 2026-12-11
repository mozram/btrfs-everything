# Btrfs Everything

A read-only Rust/Linux filesystem indexer that scans Btrfs metadata and can
stream filesystem changes with `fanotify`. The source is split into focused
modules for CLI parsing, Btrfs metadata, path reconstruction, and event
watching.

## Requirements

- Linux with Btrfs and fanotify support
- Rust and Cargo
- No third-party Rust crates; Linux APIs are called through a small internal FFI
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
./build.sh debug
./build.sh clean           # Remove Cargo build artifacts
```

The executable is written to `target/release/btrfs-everything` or
`target/debug/btrfs-everything`.

## Source layout

- `src/main.rs` coordinates scanning, indexing, output, and watch mode.
- `src/cli.rs` parses command-line options.
- `src/btrfs.rs` contains Btrfs ioctl structures, subvolume discovery, and
  metadata parsing.
- `src/index.rs` reconstructs paths and provides in-memory query/index
  operations.
- `src/watcher.rs` handles fanotify setup and event processing.
- `src/linux.rs` isolates Linux ABI declarations and constants.
- `src/signals.rs` provides graceful SIGINT/SIGTERM handling.

## Usage

```text
btrfs-everything <Btrfs-mount-point> [search-substring] [--watch] [--include-snapshots]
```

Examples:

```sh
sudo ./target/release/btrfs-everything /mnt/btrfs
sudo ./target/release/btrfs-everything /mnt/btrfs documents
sudo ./target/release/btrfs-everything /mnt/btrfs documents --watch
sudo ./target/release/btrfs-everything /mnt/btrfs --include-snapshots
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
