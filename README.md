# Btrfs Everything

A read-only Rust/Linux filesystem indexer that scans Btrfs metadata. The source
is split into focused modules for CLI parsing, Btrfs metadata, mount discovery,
and path reconstruction.

## Requirements

- Linux with Btrfs support
- Rust and Cargo
- No third-party Rust crates; Linux APIs are called through a small internal FFI
- Sufficient privileges for Btrfs tree-search ioctls; on this system, scanning
  required running with elevated privileges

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
- `src/btrfs.rs` contains Btrfs ioctl structures, subvolume discovery, and
  metadata parsing.
- `src/index.rs` reconstructs paths and provides in-memory query/index
  operations.
- `src/mounts.rs` discovers mounted Btrfs paths from the current mount namespace.
- `src/linux.rs` isolates Linux ABI declarations and constants.
- `src/signals.rs` provides graceful SIGINT/SIGTERM handling during scans.

## Usage

```text
btrfs-everything --list-mounts
btrfs-everything <search-root> [search-substring] [--include-snapshots]
```

Examples:

```sh
./target/release/btrfs-everything --list-mounts
sudo ./target/release/btrfs-everything /
sudo ./target/release/btrfs-everything /home documents
sudo ./target/release/btrfs-everything /home --include-snapshots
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

Discovery, metadata-scan, path-reconstruction timings, and entry counts are
written to standard error; paths are written to standard output. Stop an
in-progress scan with Ctrl-C or SIGTERM.
