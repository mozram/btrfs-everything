# Btrfs Everything

A read-only Rust/Linux filesystem indexer that scans Btrfs metadata. The source
is split into focused modules for CLI parsing, Btrfs metadata, mount discovery,
path reconstruction, and a foreground change-monitor process for GUI clients.

## Requirements

- Linux with Btrfs support
- Linux fanotify support for the `watch` command
- Rust and Cargo
- No third-party Rust crates; Linux APIs are called through a small internal FFI
- Sufficient privileges for Btrfs tree-search ioctls; on this system, scanning
  required running with elevated privileges
- For `watch`, permission to resolve fanotify file handles (typically
  `CAP_DAC_READ_SEARCH`)

The program does not write to the filesystem. It opens the mount read-only and
uses Btrfs search and look-up ioctls.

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

- `src/main.rs` coordinates mount discovery, scanning, indexing, and output.
- `src/cli.rs` parses command-line options.
- `src/config.rs` loads watch roots and ignored-folder rules.
- `src/btrfs.rs` contains Btrfs ioctl structures, subvolume discovery, and
  metadata parsing.
- `src/index.rs` reconstructs paths and provides in-memory query/index
  operations.
- `src/mounts.rs` discovers mounted Btrfs paths from the current mount namespace.
- `src/protocol.rs` writes JSON Lines for watch snapshots and change events.
- `src/watcher.rs` manages filesystem-grouped fanotify notifications.
- `src/linux.rs` isolates Linux ABI declarations and constants.
- `src/signals.rs` provides graceful SIGINT/SIGTERM handling during scans.

## Usage

```text
btrfs-everything --list-mounts
btrfs-everything <search-root> [search-substring] [--include-snapshots]
btrfs-everything watch [<search-root>] [--config <file>] [--include-snapshots]
```

Examples:

```sh
./target/release/btrfs-everything --list-mounts
sudo ./target/release/btrfs-everything /
sudo ./target/release/btrfs-everything /home documents
sudo ./target/release/btrfs-everything /home --include-snapshots
sudo ./target/release/btrfs-everything watch /home
sudo ./target/release/btrfs-everything watch --config ~/.config/btrfs-everything/watch.conf
```

- `--list-mounts` lists Btrfs mount paths visible in the process's current
  mount namespace, one path per line. A GUI can invoke this mode to discover
  candidate scan roots without elevated privileges.
- A search root can be any existing directory. The program selects valid
  Btrfs mount points equal to or below it, reports the selected mount points
  to standard error before scanning, and searches each one. It exits with an
  error if none are available. Parent mounts above the selected search root
  are not scanned.
- Without a search term, prints the first 25 indexed full paths.
- A search term matches a case-insensitive substring of the full path.
- Read-only subvolumes are skipped by default. Pass `--include-snapshots` to
  include them.
- `watch` stays in the foreground for a GUI to supervise and writes JSON Lines
  to stdout. It emits a `watch_ready` control record followed by unignored
  `created`, `deleted`, and `renamed` events. It does **not** emit
  `snapshot_entry` records: seed the GUI database with the regular search
  command. Start the watcher first, wait for `watch_ready`, buffer events while
  loading the initial search results, then apply those events. The ready record
  includes the protocol version, selected mounts, watcher anchors, ignored
  folders, and whether correlated rename events are supported.
- A watch config file uses `key = path` lines. Set one `watch_root` and any
  number of `ignore` paths; relative ignores are relative to the watch root.
  Ignore paths exclude that folder and all descendants from emitted events.
  A positional root overrides `watch_root`. For example:

  ```text
  watch_root = /home
  ignore = .cache/google-chrome
  ignore = .config/chromium/Default/Cache
  ```

  Ignore paths apply to the effective root. See
  [examples/watch.conf](./examples/watch.conf) for a browser-cache-oriented
  template.
- The watcher groups mounts by Btrfs filesystem ID and first attempts one
  filesystem-wide fanotify mark. If the kernel rejects it, it falls back to
  read-only Btrfs inode metadata to identify directories and marks those
  directories with fanotify. That fallback needs one mark per directory and
  can increase startup time. A new directory event includes `resync_required`
  so the GUI can reconcile its contents. If an event's parent handle has gone
  stale, the watcher emits a rate-limited `resync_required` for the watch root
  and keeps running. Queue overflow emits an error with `resync_required: true`.
  Ignore rules filter emitted events; a filesystem-wide mark can still queue
  ignored events internally.
- Paths are JSON strings. For a path that is not valid UTF-8, the record also
  includes a `*_bytes_hex` field with the original path bytes.

Discovery, metadata-scan, path-reconstruction timings, and entry counts are
written to standard error; search paths are written to standard output. Stop
an in-progress search or watcher with Ctrl-C or SIGTERM.
