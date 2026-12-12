# KRunner socket integration

The native Plasma 6 KRunner runner queries the in-memory cache owned by
`cari watch`. There is no separate indexer service or persistent database.
KRunner runs unprivileged; start the watcher with the privileges required for
Btrfs and fanotify.

## Build and install the runner

Requirements: Plasma 6/KF6Runner, Qt 6 Core/Gui/Network, CMake, and a C++
compiler.

```sh
cmake -S plugins/krunner-btrfs -B /tmp/krunner-btrfs-build -DCMAKE_BUILD_TYPE=Release
cmake --build /tmp/krunner-btrfs-build
cmake --install /tmp/krunner-btrfs-build --prefix "$HOME/.local"
```

## Run the cache and socket

Build `cari`, configure the folder to watch, and run it in a terminal:

```sh
./build.sh release
sudo ./target/release/cari watch --config examples/watch.conf --verbose
```

`cari watch` builds its path cache in RAM, emits the existing JSON Lines watch
protocol on stdout, and listens on `/run/cari/search.sock` with mode `0666`.
Stop it with Ctrl-C. For a custom socket path, set `CARI_SOCKET` for both
`cari watch` and KRunner.

Clients send one UTF-8 line:

```text
<substring>
<limit><TAB><substring>
```

The limit defaults to 25 and is capped at 100. The response is a list of full
paths separated by newlines; the server closes the connection after replying.
Peer credentials and filesystem permission bits restrict results to paths the
requesting user may traverse and read. KRunner uses a 200 ms query timeout,
shows the filename and full path, and opens the result with the desktop handler.
If the watcher is not running, KRunner returns no results.

`/run/cari/search.sock` is the default. Example override:

```sh
export CARI_SOCKET="$XDG_RUNTIME_DIR/cari-search.sock"
```

Set the same variable in KRunner's environment if the socket is not at the
default path.

## Notes

- The cache is rebuilt at watcher startup and on `resync_required` events.
- A 1 GiB cache-memory limit is enforced; exceeding it terminates `cari watch`
  with an error.
- The cache stores paths only. It does not index file contents or metadata.
- The initial scan still enumerates metadata for the relevant Btrfs mount even
  when the configured watch root is a subdirectory.
