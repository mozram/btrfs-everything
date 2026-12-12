# Btrfs Everything

A read-only Rust/Linux filesystem indexer that scans Btrfs metadata. The source
is split into focused modules for CLI parsing, Btrfs metadata, mount discovery,
path reconstruction, and a foreground change-monitor process for GUI clients.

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
sudo ./target/release/cari watch --config ~/.config/btrfs-everything/watch.conf
```

- `--list-mounts` lists Btrfs mount paths visible in the process's current
  mount namespace, one path per line. A GUI can invoke this mode to discover
  candidate scan roots without elevated privileges.
- A search root can be any existing directory. The program selects the nearest
  Btrfs mount containing it, if one exists, along with Btrfs mount points at or
  below the search root. It filters results to the exact search root and exits
  with an error if no relevant Btrfs mounts are available. For a root nested
  inside a mount, metadata for the containing mount must still be scanned, even
  though results are limited to the requested subtree. More distant ancestor
  mounts are not scanned.
- Without a search term, prints the first 25 indexed full paths.
- A search term matches a case-insensitive substring of the full path.
- Search results are printed without progress output by default. Pass
  `--verbose` to show scan timings, mount diagnostics, and watcher setup
  details on standard error. Fatal errors remain visible without this option.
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
  Ignore rules exclude matching directories and all descendants from the RAM
  cache and emitted events. `*` and `?` match within one path component;
  `**` as a whole component matches zero or more directory components. For
  example, `**/.git` ignores Git metadata directories at any depth. A
  positional root overrides `watch_root`. For example:

  ```text
  watch_root = /home
  ignore = **/.git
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
- `watch` also listens on `/run/cari/search.sock` (mode `0666`). Set
  `CARI_SOCKET` to override the socket path. Clients send either
  `<substring>\n` or `<limit>\t<substring>\n`; the server returns matching
  full paths, one per line, then closes the connection. It uses `SO_PEERCRED`
  and filesystem owner/group/other permission bits to filter results.
- The watch cache uses an inode hash table and a shared `pthread_rwlock_t`.
  Deleted entries are tombstoned and compacted; the cache exits with an error
  if its accounted memory reaches 1 GiB.
- Paths are JSON strings. For a path that is not valid UTF-8, the record also
  includes a `*_bytes_hex` field with the original path bytes.

Search paths are written to standard output. In watch mode, protocol events
remain on standard output; pass `--verbose` to show setup diagnostics on
standard error. Stop an in-progress search or watcher with Ctrl-C or SIGTERM.

## KRunner integration

The C D-Bus runner in [plugins/krunner/](./plugins/krunner/) registers
`org.cari.KRunner` and queries the live `cari watch` RAM cache over the Unix
socket. It requires no database and returns an offline status if the watcher
isn't running. See [plugins/README.md](./plugins/README.md) for build and
installation steps.
