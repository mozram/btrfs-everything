# KRunner PoC

This PoC keeps the existing indexer unchanged. A separate Rust process runs in
the foreground with the privileges needed for Btrfs and fanotify, seeds a
SQLite database, and applies the watch event stream. The native KRunner plugin
opens that database read-only and uses SQLite FTS5's trigram tokenizer for
substring searches.

## Build

KRunner/Plasma 6, Qt 6, CMake, SQLite development headers, and a C++ compiler
are required for the runner. Rust/Cargo and the system SQLite development
library are required for the indexer service.

```sh
cmake -S plugins/krunner-btrfs -B /tmp/krunner-btrfs-build -DCMAKE_BUILD_TYPE=Release
cmake --build /tmp/krunner-btrfs-build
cmake --install /tmp/krunner-btrfs-build --prefix "$HOME/.local"

cargo build --manifest-path plugins/indexer-service/Cargo.toml --release
```

The runner looks for:

```text
/var/lib/btrfs-everything-<home-directory-name>/index.sqlite
```

Override this with the `BTRFS_EVERYTHING_DB` environment variable when starting
KRunner.

## Run the indexer process

Build the backend and service, then configure a watch root and ignore folders.
For example, copy `examples/watch.conf` and change `watch_root` to the home
directory being indexed:

```sh
mkdir -p "$HOME/.config/btrfs-everything"
cp examples/watch.conf "$HOME/.config/btrfs-everything/watch.conf"
# Edit watch_root and ignore paths in this file.
```

Run the indexer in a terminal and keep it running:

```sh
./build.sh release
cargo build --manifest-path plugins/indexer-service/Cargo.toml --release
sudo ./plugins/indexer-service/target/release/cari \
  --binary "$PWD/target/release/cari" \
  --config "$HOME/.config/btrfs-everything/watch.conf" \
  --database "/var/lib/btrfs-everything-$(id -un)/index.sqlite" \
  --db-gid "$(id -g)"
```

The process starts watching before its initial search, buffers changes during
the scan, shows backend scan phases and periodic SQLite import counts, and then
updates the database. Stop it with Ctrl-C. It runs as root;
the database is group-readable by the selected user, while the KRunner plugin
itself runs unprivileged and opens it read-only. `--db-gid` defaults to
`SUDO_GID` when run through `sudo`.

The runner's default database path is
`/var/lib/btrfs-everything-<home-directory-name>/index.sqlite`. Override it by
setting `BTRFS_EVERYTHING_DB` in the KRunner environment if needed.

## PoC limitations

- The backend's initial search output is line-delimited text. A filename
  containing a newline cannot be imported unambiguously; a future backend
  snapshot format should use JSON Lines or NUL-delimited paths.
- The service crate uses `rusqlite` and `serde_json`; Cargo resolves these
  dependencies when building it.
- Ignore paths are filtered from SQLite after the backend scan; they do not
  reduce the time required to enumerate the initial Btrfs metadata.
- The service rebuilds the index on `resync_required` events. This is correct
  but can be expensive after a fanotify queue overflow.
- Fanotify directory-mark fallback can take time on large directory trees.
