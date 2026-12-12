Update my existing `cari` Btrfs search and watch tool and its KRunner integration to **remove all SQLite/FTS5 storage and dependencies**, allowing the unprivileged KRunner plugin to query `cari watch`'s in-memory RAM cache directly over a UNIX domain socket.

### Existing Behavior to Preserve
1. **CLI Modes & Flags:**
   - `cari --list-mounts`
   - `cari <root> [search-substring] [--include-snapshots] [--verbose]`
   - `cari watch [<root>] --config <file>`
   - One-shot search outputs matching full paths on `stdout` (case-insensitive substring match against full paths within `<root>`, scanning relevant Btrfs mounts and filtering results to `<root>`), and remains completely stateless with no disk or RAM cache retained after exit.
   - Skip read-only subvolumes by default unless `--include-snapshots` is passed.
   - Keep output quiet by default; print diagnostics to `stderr` only when `--verbose` is set.
   - Config supports `watch_root` and repeatable `ignore` paths (no whitelist option).
2. **Watch JSON Lines Protocol:**
   - Continue emitting newline-delimited JSON events (`watch_ready`, `created`, `deleted`, `renamed`, `resync_required`, `error`) on `stdout` during `cari watch`.

### Architecture Changes: RAM-Only Cache + Direct KRunner Socket Querying
1. **Remove SQLite Completely:**
   - Strip all `sqlite3` / FTS5 schema, database creation, SQL sync workers, and `libsqlite3` build dependencies from both `cari` and the KRunner plugin.
2. **Watch-Mode RAM Cache Layout:**
   - Build and hold the index in RAM **only** during `cari watch`.
   - Store fixed-size entries (`inode`, `parent_inode`, `subvol_id`, `name_off`, `name_len`, `deleted` flag) in a growable contiguous array paired with a single growable `name_pool` character arena (`uint32_t` byte offsets) instead of per-file `malloc()` strings.
   - Maintain an open-addressed hash table mapping `(subvol_id, inode)` to entry indices for $O(1)$ parent-chain full path reconstruction (including subvolume mount prefix resolution) and live updates.
   - Update the RAM index in real time on `created`, `deleted` (tombstone flag), and `renamed` events, refresh on `resync_required`, and compact tombstones when deleted entries exceed 25% of total entries.
   - Guard the RAM index with a `pthread_rwlock_t` so live watch updates hold a brief write lock while concurrent KRunner queries hold shared read locks.
   - If RAM usage for cache reach 1GB, show the error, and terminate program. This is failsafe to ensure its does not use more than in should
3. **UNIX Domain Socket Query Server (in `cari watch`):**
   - Expose a UNIX domain socket (e.g., `/run/cari/search.sock`, mode `0666`) inside `cari watch` alongside the JSON Lines event stream.
   - Protocol: accept a newline-terminated query string (`<substring>\n` or optional `<limit>\t<substring>\n`), perform a case-insensitive substring search against full paths in the RAM index, reconstruct full paths for the top matches (default max 25), and write them separated by `\n` before closing the client socket.
   - Inspect connecting client credentials via `SO_PEERCRED` (`getsockopt`) and filter returned paths against the requesting user's `uid`/`gid` permissions (`faccessat` / `stat` or user-scoped root filtering) so unprivileged desktop users only receive paths they are permitted to traverse/see.
4. **KRunner D-Bus Runner (`org.kde.krunner1`):**
   - Update the KRunner D-Bus runner so `Match(query)` queries the UNIX domain socket directly with a short timeout (e.g., 100–200 ms), returning matching filenames as primary text, full paths as `subtext`, and supporting `Run()` to open the file or its containing folder (`xdg-open`).
   - Gracefully return empty results if `cari watch` is not running.

### Code & Safety Constraints
- Use only read-only file descriptors (`O_RDONLY`) and read-only Btrfs/watch syscalls; never modify filesystem metadata or contents.
- Validate all allocations, `ioctl` results, socket/buffer bounds, and clean up the socket file and heap buffers on `SIGINT`/`SIGTERM`.
- Show clearly which files/modules are added, updated, or removed, including `CMakeLists.txt` updates.