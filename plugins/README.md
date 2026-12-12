# Plasma 6 KRunner D-Bus runner

`plugins/krunner/` contains `cari-krunner`, a C D-Bus service that implements
`org.kde.krunner1`. KRunner calls it as you type; it queries the RAM cache
owned by `cari watch` over a Unix socket. There is no database or separate
indexer service.

## Requirements and build

Requires KDE Plasma 6, a C compiler, CMake 3.21+, Ninja, pkg-config, and the
`libsystemd` development package.

```sh
cd plugins/krunner
./build.sh             # Release
./build.sh debug        # AddressSanitizer and UndefinedBehaviorSanitizer
./build.sh clean
./install.sh
./uninstall.sh
```

The installer places the binary in `~/.local/bin`, the KRunner desktop entry
in `~/.local/share/krunner/dbusplugins`, and the D-Bus activation file in
`~/.local/share/dbus-1/services`. It reloads user D-Bus activation definitions
and quits KRunner when it is running so the updated runner is loaded on its
next start.
`uninstall.sh` removes those files, stops the active `cari-krunner` D-Bus
process, and restarts KRunner; it leaves `cari watch` and its socket untouched.
This setup targets Plasma 6/DBus2; Plasma 5 uses different runner discovery
paths and is not covered here.

## Run `cari watch`

From the repository root, start the watcher with the Btrfs/fanotify privileges
it needs:

```sh
./build.sh release
sudo ./target/release/cari watch --config examples/watch.conf --verbose
```

`cari watch` keeps its path cache in RAM, continues to emit JSON Lines on
stdout, and serves `/run/cari/search.sock` with mode `0666`. It filters socket
results using the connecting user's credentials and filesystem permissions.
Stop the watcher with Ctrl-C; the cache and socket disappear when it exits.

## Socket protocol

Send one UTF-8 request line:

```text
<substring>
<limit><TAB><substring>
```

The default limit is 25; the maximum is 100. Matching is a case-insensitive
substring search over full paths. The server responds with newline-separated
paths and closes the connection. For example:

```sh
printf '25\t.pdf\n' | socat -t 2 - UNIX-CONNECT:/run/cari/search.sock
```

The D-Bus API exposes `Match(s)`, `Actions()`, and `Run(ss)`. KRunner waits up
to 150 ms for the socket. If `cari watch` is unavailable or the request times
out, it displays a status match instead of stalling.

The socket path defaults to `/run/cari/search.sock`. Set `CARI_SOCKET` for
`cari watch` and export it to the user D-Bus activation environment if using a
custom path.
