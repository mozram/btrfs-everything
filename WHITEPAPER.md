# Cari: Technical Whitepaper

**A Read-Only Btrfs Metadata Indexer and Real-Time Filesystem Watcher for Linux**

---

## 1. Executive Summary

[voidtools Everything](https://www.voidtools.com/) achieves near-instantaneous file search on Windows by reading the NTFS Master File Table (MFT) directly and subscribing to the NTFS USN Change Journal, bypassing slow recursive directory traversals. **Cari** (`cari`, repository `btrfs-everything`) brings this architectural model to Linux for **Btrfs** filesystems.

Rather than walking directory trees with `getdents64` and `statx`, Cari opens Btrfs mounts read-only and queries the kernel's internal B-trees via `BTRFS_IOC_TREE_SEARCH_V2`. For continuous operation (`cari watch`), it builds a compact, bounded in-memory index (`RamIndex`) and keeps it synchronized in real time using Linux `fanotify` directory-file-ID (`FAN_REPORT_DFID_NAME`) events. Clients such as the bundled C KRunner D-Bus runner or custom GUI supervisors-query the live index over a privilege-enforcing Unix domain socket or consume a structured JSON Lines event stream on `stdout`.

### Design Principles
- **Zero Filesystem Mutation:** All Btrfs mount file descriptors are opened with `O_RDONLY | O_DIRECTORY`. Cari never writes to the indexed filesystem.
- **Minimal Dependency Footprint:** The Rust backend uses only `libc` (for `pthread_rwlock_t` and `SO_PEERCRED`), isolating all kernel ABI structs and `ioctl` bindings in `src/linux.rs` and `src/btrfs.rs`. The optional KRunner plugin is a standalone C binary linking only against `libsystemd` (`sd-bus`).
- **Strict Memory & Concurrency Bounds:** The live watcher enforces a hard 1 GiB memory ceiling across all index arenas, hash tables, and temporary buffers, and synchronizes concurrent queries against index mutations using a POSIX read/write lock.
- **Privilege Isolation:** While `cari` requires elevated privileges (`CAP_SYS_ADMIN` / root for Btrfs tree-search `ioctl`s and `CAP_DAC_READ_SEARCH` for `fanotify` handle resolution), the Unix socket server authenticates every connecting client via `SO_PEERCRED` and filters search results against POSIX file permissions.

---

## 2. System Architecture

Cari operates in two primary modes: **One-Shot Search** (`cari <root> [query]`) and **Live Watcher** (`cari watch [<root>]`), sharing mount discovery and Btrfs metadata scanning primitives.

```mermaid
flowchart TD
    subgraph Kernel["Linux Kernel (Btrfs & fanotify)"]
        PROC["/proc/self/mountinfo"]
        IOCTL["Btrfs ioctls\n(TREE_SEARCH_V2, INO_LOOKUP,\nGET_SUBVOL_INFO, FS_INFO)"]
        FAN["fanotify\n(FAN_REPORT_DFID_NAME)"]
    end

    subgraph Daemon["cari (Rust Backend)"]
        MOUNTS["mounts.rs\nMount Discovery"]
        BTRFS["btrfs.rs\nSubvolume & B-Tree Scanner"]
        ONESHOT["index.rs\nOne-Shot FileIndex"]
        RAM["ram_index.rs\nRamIndex + SharedRamIndex\n(pthread_rwlock_t)"]
        WATCH["watcher.rs\nWatchSession & Event Parser"]
        SOCK["query_socket.rs\nQueryServer (/run/cari/search.sock)"]
        PROTO["protocol.rs\nJSONL Emitter (stdout)"]
    end

    subgraph Clients["Front-Ends"]
        KRUNNER["plugins/krunner (C / sd-bus)\norg.cari.KRunner"]
        GUI["GUI Supervisors"]
    end

    PROC --> MOUNTS
    MOUNTS --> BTRFS
    IOCTL --> BTRFS
    BTRFS -->|"One-shot mode"| ONESHOT
    BTRFS -->|"Watch mode"| RAM
    FAN --> WATCH
    WATCH -->|"Upsert / Delete / Rename"| RAM
    WATCH -->|"JSONL events"| PROTO
    RAM <-->|"SO_PEERCRED filtered queries"| SOCK
    SOCK <-->|"Unix stream"| KRUNNER
    PROTO -->|"stdout"| GUI
```

---

## 3. Mount & Subvolume Discovery

### 3.1 Mount Namespace Resolution (`src/mounts.rs`)
Cari reads `/proc/self/mountinfo` to discover all `btrfs` mounts visible in the current mount namespace.

Given a canonicalized `search_root`, `mounts_covering_or_below` selects:
1. The **nearest covering Btrfs mount** (the longest mount-point prefix of `search_root`), if one exists.
2. Any **nested Btrfs mounts** at or below `search_root`.

More distant ancestor mounts are excluded. This ensures that indexing `/home/user` scans `/home` (and any nested Btrfs mounts inside `/home/user`) without scanning an unrelated `/` Btrfs root.

### 3.2 Subvolume Topology (`src/btrfs.rs`)
A single Btrfs filesystem can contain multiple subvolumes and snapshots, each with its own FS tree (`tree_id`). `discover_subvolumes` reconstructs the mount-relative path prefix for every reachable subvolume:

1. **Mounted Tree Identification:** Calls `BTRFS_IOC_GET_SUBVOL_INFO` (`ioctl` 60) on the open mount descriptor to obtain the mounted `tree_id`.
2. **Root Reference Scan:** Scans `ROOT_TREE_ID` (`1`) for all `ROOT_REF_KEY` (`156`) items using `BTRFS_IOC_TREE_SEARCH_V2`. Each `RootRef` records `(parent_tree_id, tree_id, parent_inode, name)`.
3. **Iterative Prefix Resolution:** Starting from the mounted `tree_id` (mapped to `mount_path`), Cari iteratively resolves child subvolumes. For each `RootRef` whose parent tree is already resolved, it invokes `BTRFS_IOC_INO_LOOKUP` (`ioctl` 18) on `(parent_tree_id, parent_inode)` to obtain the relative directory path inside the parent subvolume, then appends `name`.
4. **Snapshot Filtering:** Reads `ROOT_ITEM_KEY` (`132`) from `ROOT_TREE_ID` to inspect `RootItemFlagsPrefix.flags`. Subvolumes with `ROOT_SUBVOL_RDONLY` (`1`) set are excluded by default unless `--include-snapshots` is specified.

---

## 4. Direct Btrfs Metadata Scanning

### 4.1 Cursor-Based `TREE_SEARCH_V2` Pagination
`scan_tree` allocates a 64 KiB flexible buffer (`SEARCH_BUFFER_SIZE = 65536`) immediately following a `SearchArgsV2` header. It queries the kernel in a tight loop, advancing a `(cursor_objectid, cursor_type, cursor_offset)` cursor after each batch based on the final `SearchHeader` returned.
- If a single metadata item exceeds 64 KiB, `EOVERFLOW` is surfaced explicitly.
- `SIGINT` and `SIGTERM` flags (`src/signals.rs`) are checked on every iteration for prompt, clean cancellation.

### 4.2 Inode References & Path Reconstruction
For each selected subvolume, `scan_entries` / `scan_entries_into` scans all `INODE_REF_KEY` (`12`) items across `objectid` `0..=u64::MAX`. Each `INODE_REF_KEY` item encodes one or more `(parent_inode, name)` pairs for `header.objectid` (the child inode), ignoring `FS_TREE_ROOT_INODE` (`256`) and `.` / `..`.

- **One-Shot Mode (`src/index.rs`):** `FileIndex::build` indexes entries by `(tree_id, inode)` in a `HashMap`, walks parent pointers up to `parent_inode == 256` (with cycle detection), prepends the subvolume prefix, and streams case-insensitive substring matches to `stdout` (defaulting to the first 25 paths when no query string is provided, with no persistent cache).
- **Watch Mode (`src/ram_index.rs`):** Streams `INODE_REF_KEY` records directly into `RamIndex` via the `EntrySink` trait. If `fanotify` falls back to per-directory marks, `scan_entries_into` also performs a pre-scan of `INODE_ITEM_KEY` (`1`) items to collect directory inode IDs (`mode & 0o170000 == 0o040000`) so `WatchSession` can mark every directory without a filesystem walk.

---

## 5. In-Memory RAM Index (`src/ram_index.rs`)

To sustain sub-millisecond queries and real-time updates within a strict memory budget, `RamIndex` avoids per-entry `String` or `PathBuf` heap allocations.

### 5.1 Memory Layout
`RamIndex` stores the entire filesystem hierarchy in flat, contiguous arrays:

| Structure | Element / Purpose |
| :--- | :--- |
| `entries: Vec<CacheEntry>` | Fixed 32-byte `#[repr(C)]` records: `inode`, `parent_inode`, `subvol_id`, `name_off`, `name_len`, `deleted` (tombstone). |
| `name_pool: Vec<u8>` | Contiguous byte arena storing all filename bytes; entries reference slices via `(name_off, name_len)`. |
| `inode_slots: Vec<u32>` | Power-of-two open-addressed hash table (70% max load factor) mapping `(tree_id, inode)` → `index + 1` (`0` = empty). |
| `parent_slots: Vec<ParentSlot>` | Open-addressed hash table mapping `(tree_id, parent_inode)` → doubly-linked list head (`head: u32`). |
| `next_sibling` / `previous_sibling` | Parallel `Vec<u32>` arrays forming intrusive doubly-linked child lists for O(1) link/unlink during renames and O(subtree) traversal on deletes. |
| `prefixes: Vec<SubvolumePrefix>` | Maps `tree_id` → canonical mount/subvolume `PathBuf`. |

### 5.2 Memory Accounting & Compaction
- **1 GiB Hard Ceiling:** Every growth operation (`try_reserve`, `try_reserve_exact`) updates accounted memory across all vectors, hash tables, and temporary `auxiliary_bytes` (e.g., DFS stacks during subtree retention or deletion). Reaching `MAX_CACHE_BYTES` (`1 GiB`) aborts cleanly rather than triggering unbounded OOM growth.
- **Pruning & Compaction:** After the initial scan, `retain_search_root` marks only the subtree under `search_root` (plus its ancestor chain to `ROOT_INODE = 256`), filters out `IgnoreRules`, and compacts the index. During live updates, `compact_if_needed` rebuilds into a fresh `RamIndex` whenever tombstones exceed **25%** (`1/4`) of `entries.len()` or `name_pool.len()` exceeds **2×** the live name bytes (above 1 KiB).

### 5.3 Query Execution & Concurrency
- **Concurrency (`SharedRamIndex`):** Wraps `RamIndex` with a `libc::pthread_rwlock_t`. Socket workers acquire shared read locks (`pthread_rwlock_rdlock`), while the watcher loop acquires an exclusive write lock (`pthread_rwlock_wrlock`) only for individual delta applications or index swaps.
- **Query Optimization (`search_paths`):** For queries without `/`, `search_paths` first checks whether the substring matches any `subvol_id` prefix; if not, it walks each entry's ancestor names upward (`path_components_contain`) using ASCII case-insensitive window comparisons before reconstructing the full `PathBuf` into a reusable scratch buffer.

---

## 6. Real-Time Change Monitoring (`src/watcher.rs`)

### 6.1 Filesystem Grouping & Mark Fallback Strategy
`WatchSession::initialize` queries `BTRFS_IOC_FS_INFO` (`ioctl` 31) to obtain each mount's 128-bit `fsid` and groups mounts sharing the same underlying Btrfs filesystem. For each `fsid` group, it attempts `fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_CLOEXEC | FAN_NONBLOCK)` and applies marks using a three-tier fallback:

1. **`FAN_MARK_FILESYSTEM` (Preferred):** A single mark covers the entire Btrfs filesystem.
2. **`FAN_MARK_MOUNT` (Fallback 1):** Marks each selected mount point individually.
3. **`FAN_MARK_ONLYDIR` (Fallback 2):** Uses `FAN_UNLIMITED_MARKS` and marks every non-ignored directory discovered during the Btrfs `INODE_ITEM_KEY` scan.

In all tiers, Cari requests `FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO | FAN_RENAME`. If the kernel rejects `FAN_RENAME` (older kernels), it automatically falls back to separate `FAN_MOVED_FROM` / `FAN_MOVED_TO` events and sets `rename_events_supported: false` in `watch_ready`.

### 6.2 Handle Resolution & Consistency Guarantees
`FAN_REPORT_DFID_NAME` delivers an opaque parent directory `FileHandle` plus the child's filename. Cari resolves the parent path by calling `open_by_handle_at` against the group's anchor file descriptors and reading `/proc/self/fd/<dirfd>` via `readlink`.

```mermaid
flowchart LR
    EVT["fanotify Event\n(DFID + name)"] --> RES["open_by_handle_at +\nreadlink(/proc/self/fd/N)"]
    RES -->|"Stale handle\n(ENOENT/ENOTDIR/ESTALE)"| STALE["Rate-limited\nresync_required (2s)"]
    RES -->|"Resolved path"| IGN{"IgnoreRules\n(*, ?, **)"}
    IGN -->|"Ignored"| DROP["Drop event"]
    IGN -->|"Active"| APPLY["Apply to SharedRamIndex\n& emit JSONL"]
    APPLY -->|"Unresolved parent or\ncross-subvol dir rename"| REBUILD["Full Btrfs rescan\n& atomic index swap"]
```

Key consistency mechanisms:
- **Initial Drain:** Immediately after emitting `watch_ready`, `drain_pending` flushes queued events (bounded by 250 ms or 16 MiB) so early changes are reconciled right away.
- **Directory Creation:** Creating or moving-in a non-ignored directory registers a new directory mark (in `Directories` mode) and emits `resync_required` (`directory_contents_need_refresh`) because files may have been created inside it before the mark was attached.
- **Self-Healing Resync:** If an `upsert_path` or `rename_path` encounters an unresolved parent or cross-subvolume directory move, `process_changes` performs a fresh Btrfs metadata scan into a temporary `RamIndex` and atomically swaps it into `SharedRamIndex`.
- **Queue Overflow:** `FAN_Q_OVERFLOW` emits a fatal JSONL `error` record with `resync_required: true` and exits cleanly.

### 6.3 Ignore Rules (`src/config.rs`)
Watch configurations (`watch_root = ...`, `ignore = ...`) support literal directory prefixes and glob patterns (`*`, `?`, and recursive `**` directory wildcards). Glob patterns are compiled into a component-level NFA state machine (`IgnorePattern::matches_path_prefix`) evaluated without allocations via a `RefCell` scratch buffer.

---

## 7. IPC, Protocol, and KRunner Integration

### 7.1 Unix Domain Socket (`src/query_socket.rs`)
`QueryServer` listens on `/run/cari/search.sock` (overridable via `CARI_SOCKET`) with mode `0666` (for the default path, it verifies the parent directory `/run/cari` is root-owned and not group/world-writable).
- **Resource Limits:** Up to `MAX_CLIENTS = 8` concurrent worker threads, 2-second read/write timeouts, 4096-byte max UTF-8 query, and a maximum of `100` results (`DEFAULT_RESULT_LIMIT = 25`).
- **Wire Protocol:**
  - Request: `<substring>\n` or `<limit>\t<substring>\n`
  - Response: Matching absolute paths, one per line (`\n`), followed by socket close.
- **Zero-Trust Peer Filtering (`SO_PEERCRED`):** For every connection, `QueryServer` retrieves the client's `(uid, gid, pid)` via `getsockopt(..., SO_PEERCRED, ...)` and reads supplementary groups from `/proc/<pid>/status`. Non-root peers only receive paths where `path_is_accessible` confirms execute (`0b001`) permission on every ancestor, read+execute (`0b101`) on the parent directory, and read (`0b100`) on the target file (or `0b101` on a target directory).

### 7.2 JSON Lines Event Stream (`src/protocol.rs`)
For GUI supervisors, `cari watch` writes newline-delimited JSON records to `stdout`:
- `watch_ready` (`protocol_version: 1`, `search_root`, `mount_points`, `watch_anchors`, `rename_events_supported`, `ignored_paths`)
- `created`, `deleted`, `renamed` (`old_path`, `new_path`)
- `resync_required` (`path`, `reason`)
- `error` (`code`, `message`, `resync_required`)

Any path containing non-UTF-8 bytes automatically includes a lossless `<field>_bytes_hex` companion field.

### 7.3 KRunner D-Bus Runner (`plugins/krunner/src/main.c`)
The optional C runner registers `org.cari.KRunner` on the session D-Bus (`/runner`, interface `org.kde.krunner1`). On each KRunner `Match` call, it performs a non-blocking connect to `/run/cari/search.sock` with a 150 ms timeout, requests up to 25 matches, and maps results to KRunner entries (opening files/folders via `xdg-open` on `Run`). If the watcher daemon is stopped, the runner returns an offline status without blocking the KDE Plasma desktop.
