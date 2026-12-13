# Cari

**Cari** (`cari`) is an initiative to replicate the instant file search
experience of [voidtools Everything](https://www.voidtools.com/) on Linux,
specifically for Btrfs filesystems. Built as a read-only Rust/Linux filesystem
indexer, it scans Btrfs metadata directly.

The binary serves two distinct purposes:
1. **One-shot search** — fast metadata-based search similar to `find`.
2. **Live watcher** — builds an in-memory RAM cache and monitors filesystem
   changes in real time for instant lookups over a Unix domain socket (and
   JSON Lines events on stdout).

The watcher is designed to act as a backend for front-ends such as KRunner
and GUI clients.

## Requirements

- Linux with Btrfs support
- Linux fanotify support for the `watch` command
- Rust and Cargo
- The backend uses Btrfs and fanotify Linux APIs. Its RAM cache uses `libc`
  only for the pthread read/write lock and peer-credential socket interface.
- The optional C KRunner D-Bus runner needs a C compiler, CMake, Ninja,
  pkg-config, and `libsystemd` development files.
- Sufficient privileges for Btrfs tree-search ioctls; on this system, scanning
  required running with elevated privileges
- For `watch`, permission to resolve fanotify file handles (typically
  `CAP_DAC_READ_SEARCH`)

The backend does not write to the indexed Btrfs filesystem. It opens mounts
read-only and uses Btrfs search and look-up ioctls. One-shot searches retain no
cache after exit. `cari watch` builds a bounded RAM-only path cache and serves
KRunner queries through a local Unix domain socket.

## Build

```sh
./build.sh                 # Release (default)
./build.sh release
./build.sh debug
./build.sh clean           # Remove Cargo build artifacts
./build.sh install         # Install binary, initial config, and disabled unit
./build.sh uninstall       # Stop/remove unit and remove binary
```

The executable is written to `target/release/cari` or `target/debug/cari`.
Installation is system-wide at `/usr/local/bin/cari`; the script uses `sudo`
for system file operations. Run it as a regular user so Cargo does not create
root-owned build artifacts.

## Run the watcher with systemd

The [system unit](./systemd/cari-watch.service) runs `cari watch` as root so it
can access Btrfs metadata and fanotify. `./build.sh install` creates
`/etc/cari/watch.conf` from the example if it does not already exist. Review
its watch root and ignore paths before enabling:

```sh
./build.sh install
sudoedit /etc/cari/watch.conf
```

Installation first stops the service if it is currently active, preserves an
existing config, and reloads systemd. It leaves an active service stopped and
does not enable the unit. Start it explicitly when ready:

```sh
sudo systemctl enable --now cari-watch.service
```

The unit creates `/run/cari` and serves `/run/cari/search.sock`. Check logs
with `journalctl -u cari-watch.service -f`; stop or disable it with
`sudo systemctl stop cari-watch.service` or
`sudo systemctl disable --now cari-watch.service`. `./build.sh uninstall`
stops/disables and removes the unit, removes the binary, then reloads systemd.
It preserves `/etc/cari/watch.conf`. Watch JSONL events and verbose
diagnostics are available through `journalctl -u cari-watch.service`.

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
cari --help
cari --version
cari --list-mounts
cari <search-root> [search-substring] [--include-snapshots] [--verbose]
cari watch [<search-root>] [--config <file>] [--include-snapshots] [--verbose]
```

Examples:

```sh
./target/release/cari --list-mounts
sudo ./target/release/cari /
sudo ./target/release/cari /home documents
sudo ./target/release/cari /home --include-snapshots
sudo ./target/release/cari /home documents --verbose
sudo ./target/release/cari watch /home
sudo ./target/release/cari watch --config ~/.config/cari/watch.conf
```

### Mount discovery & search scope

- **`--list-mounts`**: Lists Btrfs mount paths visible in the current mount
  namespace (one per line). A GUI can invoke this without elevated privileges
  to discover candidate scan roots.
- **Search root**: Can be any existing directory. `cari` selects the nearest
  containing Btrfs mount (if one exists) along with any Btrfs mounts at or below
  the search root, exiting with an error if no relevant Btrfs mounts are found.
- **Subtree scoping**: Results are filtered to the exact search root. For a root
  nested inside a mount, metadata for that containing mount is still scanned,
  while more distant ancestor mounts are skipped.

### Search behavior & flags

- **Substring matching**: A search term matches a case-insensitive substring of
  the full path. Without a search term, `cari` prints the first 25 indexed full
  paths.
- **Snapshots**: Read-only subvolumes are skipped by default; pass
  `--include-snapshots` to include them.
- **Output & signals**: Search paths are written to `stdout` without progress
  output by default. Pass `--verbose` to print scan timings, mount diagnostics,
  and watcher setup details to `stderr` (fatal errors are always shown). Stop an
  in-progress search or watcher with `Ctrl-C` or `SIGTERM`.

### Watch mode & GUI protocol

- **Foreground JSON Lines**: `watch` stays in the foreground for GUI
  supervision and writes JSON Lines to `stdout` (while `--verbose` diagnostics
  go to `stderr`).
- **Event stream**: Emits a `watch_ready` control record followed by unignored
  `created`, `deleted`, and `renamed` events. `watch_ready` includes the
  protocol version, selected mounts, watcher anchors, ignored folders, and
  whether correlated rename events are supported.
- **Seeding a GUI database**: `watch` does **not** emit `snapshot_entry`
  records. Start the watcher first, wait for `watch_ready`, buffer incoming
  events while loading initial results from the regular search command, then
  apply those events.
- **Non-UTF-8 paths**: Paths are serialized as JSON strings. If a path is not
  valid UTF-8, the record also includes a `*_bytes_hex` field with the original
  path bytes.

### Watch configuration

A watch config file uses `key = path` lines with one `watch_root` and any
number of `ignore` paths (a positional root on the CLI overrides `watch_root`):

```text
watch_root = /home
ignore = **/.git
ignore = .cache/google-chrome
ignore = .config/chromium/Default/Cache
```

- **Ignore scope**: Relative `ignore` paths are resolved against the effective
  watch root. Matching directories and all descendants are excluded from the RAM
  cache and emitted events.
- **Glob syntax**: `*` and `?` match within a single path component; `**` as a
  whole component matches zero or more directory components (e.g., `**/.git`
  ignores Git metadata directories at any depth).
- See [examples/watch.conf](./examples/watch.conf) for a browser-cache-oriented
  template.

### Watcher internals (`fanotify`)

- **Mark fallback**: Mounts are grouped by Btrfs filesystem ID. `watch` first
  attempts a single filesystem-wide `fanotify` mark; if the kernel rejects it,
  it falls back to reading Btrfs inode metadata to identify directories and
  marks each directory individually (which can increase startup time).
- **Resync & overflow**: A new directory event includes `resync_required` so
  GUIs can reconcile its contents. Stale parent handles emit a rate-limited
  `resync_required` for the watch root and keep running. Queue overflow emits an
  error with `resync_required: true`.
- **Ignore filtering**: Ignore rules filter emitted events, though a
  filesystem-wide mark can still queue ignored events internally.

### Live query socket & RAM cache

- **Unix socket**: `watch` listens on `/run/cari/search.sock` (mode `0666`;
  override with `CARI_SOCKET`). Clients send `<substring>\n` or
  `<limit>\t<substring>\n`; the server returns matching full paths, one per
  line, then closes the connection.
- **Permission filtering**: Uses `SO_PEERCRED` and filesystem owner/group/other
  permission bits to filter results per client.
- **RAM cache**: Backed by an inode hash table and a shared `pthread_rwlock_t`.
  Deleted entries are tombstoned and compacted; the watcher exits with an error
  if accounted cache memory reaches 1 GiB.

## KRunner integration

The C D-Bus runner in [plugins/krunner/](./plugins/krunner/) registers
`org.cari.KRunner` and queries the live `cari watch` RAM cache over the Unix
socket. It requires no database and returns an offline status if the watcher
isn't running. See [plugins/README.md](./plugins/README.md) for build and
installation steps.
