mod btrfs;
mod cli;
mod config;
mod index;
mod linux;
mod mounts;
mod protocol;
mod signals;
mod watcher;

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Instant;

use index::{matches_query, FileIndex};
use linux::{O_DIRECTORY, O_RDONLY};

struct MountedRoot {
    path: PathBuf,
    mount: std::fs::File,
    tree_id: u64,
}

fn main() {
    if let Err(error) = run() {
        if error.kind() == io::ErrorKind::Interrupted && signals::requested() {
            return;
        }
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    match cli::parse_args(std::env::args_os())? {
        cli::Command::ListBtrfsMounts => {
            for mount_point in mounts::list_btrfs_mounts()? {
                println!("{}", mount_point.display());
            }
            Ok(())
        }
        cli::Command::Search(arguments) => run_search(arguments),
        cli::Command::Watch(arguments) => run_watch(arguments),
    }
}

fn run_search(arguments: cli::SearchOptions) -> io::Result<()> {
    signals::install()?;
    let total_start = Instant::now();
    let search_root = std::fs::canonicalize(&arguments.search_root)?;
    if !std::fs::metadata(&search_root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "search root must be a directory",
        ));
    }

    let discovered_mounts = mounts::list_btrfs_mounts()?;
    let candidates = mounts::mounts_covering_or_below(&search_root, &discovered_mounts);
    let valid_mounts: Vec<MountedRoot> = open_valid_mounts(&candidates, arguments.verbose)
        .into_iter()
        .filter(|mount| {
            mount.path.starts_with(&search_root) || search_root.starts_with(&mount.path)
        })
        .collect();
    if valid_mounts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no valid Btrfs mount point covering or below {}",
                search_root.display()
            ),
        ));
    }

    if arguments.verbose {
        eprintln!("Search root: {}", search_root.display());
        eprintln!("Using Btrfs mount point(s):");
        for mount in &valid_mounts {
            eprintln!("  {}", mount.path.display());
        }
    }

    let mut total_entries = 0_usize;
    let mut printed_paths = HashSet::new();
    let mut matches = 0_usize;
    let mut printed_default_paths = 0_usize;
    for mount in valid_mounts {
        let discovery_start = Instant::now();
        if arguments.verbose {
            eprintln!("Discovering subvolumes for {}", mount.path.display());
        }
        let (root_refs, subvolumes) = btrfs::discover_subvolumes(
            mount.mount.as_raw_fd(),
            mount.tree_id,
            &mount.path,
            arguments.include_snapshots,
        )?;
        if arguments.verbose {
            eprintln!(
                "  subvolume discovery for {}: {:.3} s ({} subvolumes; {} root references)",
                mount.path.display(),
                discovery_start.elapsed().as_secs_f64(),
                subvolumes.len(),
                root_refs.len()
            );
        }

        let scan_start = Instant::now();
        if arguments.verbose {
            eprintln!("Scanning Btrfs metadata for {}", mount.path.display());
        }
        let entries = btrfs::scan_entries(mount.mount.as_raw_fd(), &subvolumes)?;
        if arguments.verbose {
            eprintln!(
                "  metadata scan for {}: {:.3} s ({} entries)",
                mount.path.display(),
                scan_start.elapsed().as_secs_f64(),
                entries.len()
            );
        }
        total_entries = total_entries.saturating_add(entries.len());

        let index_start = Instant::now();
        if arguments.verbose {
            eprintln!("Reconstructing paths for {}", mount.path.display());
        }
        let index = FileIndex::build(entries, &subvolumes)?;
        if arguments.verbose {
            eprintln!(
                "  path reconstruction for {}: {:.3} s",
                mount.path.display(),
                index_start.elapsed().as_secs_f64()
            );
        }

        for path in index
            .entries
            .iter()
            .filter_map(|entry| entry.path.as_deref())
        {
            if !path.starts_with(&search_root) {
                continue;
            }
            if !matches_query(path, arguments.search.as_deref()) {
                continue;
            }
            if arguments.search.is_some() {
                if printed_paths.insert(path.to_path_buf()) {
                    matches += 1;
                    println!("{}", path.display());
                }
            } else if printed_default_paths < 25 && printed_paths.insert(path.to_path_buf()) {
                printed_default_paths += 1;
                println!("{}", path.display());
            }
        }
    }

    if arguments.verbose {
        if arguments.search.is_some() {
            eprintln!("matching entries: {matches}");
        }
        eprintln!(
            "total indexing time: {:.3} s; total indexed entries: {}",
            total_start.elapsed().as_secs_f64(),
            total_entries
        );
    }

    Ok(())
}

fn open_valid_mounts(paths: &[PathBuf], verbose: bool) -> Vec<MountedRoot> {
    let mut mounts = Vec::new();
    let mut seen = HashSet::new();
    for candidate in paths {
        let path = match std::fs::canonicalize(candidate) {
            Ok(path) => path,
            Err(error) => {
                if verbose {
                    eprintln!(
                        "Skipping unavailable Btrfs mount {}: {error}",
                        candidate.display()
                    );
                }
                continue;
            }
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        let mount = match OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_RDONLY)
            .open(&path)
        {
            Ok(mount) => mount,
            Err(error) => {
                if verbose {
                    eprintln!(
                        "Skipping unavailable Btrfs mount {}: {error}",
                        path.display()
                    );
                }
                continue;
            }
        };
        match mount.metadata() {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                if verbose {
                    eprintln!("Skipping non-directory Btrfs mount {}", path.display());
                }
                continue;
            }
            Err(error) => {
                if verbose {
                    eprintln!(
                        "Skipping unreadable Btrfs mount {}: {error}",
                        path.display()
                    );
                }
                continue;
            }
        }
        let tree_id = match btrfs::mounted_tree_id(mount.as_raw_fd()) {
            Ok(tree_id) => tree_id,
            Err(error) => {
                if verbose {
                    eprintln!("Skipping invalid Btrfs mount {}: {error}", path.display());
                }
                continue;
            }
        };
        mounts.push(MountedRoot {
            path,
            mount,
            tree_id,
        });
    }
    mounts
}

fn run_watch(arguments: cli::WatchOptions) -> io::Result<()> {
    signals::install()?;
    let config = arguments
        .config_file
        .as_deref()
        .map(config::load)
        .transpose()?
        .unwrap_or_default();
    let search_root_argument = arguments.search_root.or(config.watch_root).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "watch requires a root path or a watch_root in --config",
        )
    })?;
    let search_root = std::fs::canonicalize(&search_root_argument)?;
    if !std::fs::metadata(&search_root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "watch root must be a directory",
        ));
    }
    let ignored_paths = config::resolve_ignore_paths(&search_root, &config.ignore_paths)?;

    let all_paths = mounts::list_btrfs_mounts()?;
    let all_mounts = open_valid_mounts(&all_paths, arguments.verbose);
    let all_mount_paths: Vec<PathBuf> = all_mounts.iter().map(|mount| mount.path.clone()).collect();
    let selected_mount_paths: HashSet<PathBuf> =
        mounts::mounts_covering_or_below(&search_root, &all_mount_paths)
            .into_iter()
            .collect();
    let selected_mounts: Vec<&MountedRoot> = all_mounts
        .iter()
        .filter(|mount| selected_mount_paths.contains(&mount.path))
        .collect();
    if selected_mounts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no valid Btrfs mount point covering or below {}",
                search_root.display()
            ),
        ));
    }

    let mut anchors = Vec::with_capacity(all_mounts.len());
    for mount in &all_mounts {
        match btrfs::filesystem_id(mount.mount.as_raw_fd()) {
            Ok(fsid) => anchors.push(watcher::Anchor {
                fsid,
                tree_id: mount.tree_id,
                path: mount.path.clone(),
                fd: mount.mount.as_raw_fd(),
            }),
            Err(error) if selected_mount_paths.contains(&mount.path) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "cannot identify Btrfs filesystem for {}: {error}",
                        mount.path.display()
                    ),
                ));
            }
            Err(error) => {
                if arguments.verbose {
                    eprintln!(
                        "Skipping Btrfs watch anchor {}: {error}",
                        mount.path.display()
                    );
                }
            }
        }
    }
    let selected_anchors: Vec<watcher::Anchor> = anchors
        .iter()
        .filter(|anchor| selected_mount_paths.contains(&anchor.path))
        .cloned()
        .collect();
    if selected_anchors.len() != selected_mounts.len() {
        return Err(io::Error::other(
            "could not identify every selected Btrfs filesystem",
        ));
    }

    let mut watch_session =
        watcher::WatchSession::initialize(&anchors, &selected_anchors, arguments.verbose)?;
    for mount in &selected_mounts {
        let fsid = selected_anchors
            .iter()
            .find(|anchor| anchor.path == mount.path)
            .map(|anchor| anchor.fsid)
            .ok_or_else(|| io::Error::other("missing filesystem identity for selected mount"))?;
        if !watch_session.requires_directory_marks(&fsid) {
            continue;
        }
        let (_, subvolumes) = btrfs::discover_subvolumes(
            mount.mount.as_raw_fd(),
            mount.tree_id,
            &mount.path,
            arguments.include_snapshots,
        )?;
        let entries = btrfs::scan_entries_for_watch(mount.mount.as_raw_fd(), &subvolumes)?;
        let index = FileIndex::build(entries, &subvolumes)?;
        let mut directories: HashSet<PathBuf> = subvolumes
            .iter()
            .map(|subvolume| subvolume.prefix.clone())
            .collect();
        directories.extend(
            index
                .entries
                .iter()
                .filter_map(|entry| entry.is_directory.then(|| entry.path.clone()).flatten()),
        );
        let directories: Vec<PathBuf> = directories
            .into_iter()
            .filter(|path| path.starts_with(&search_root) || search_root.starts_with(path))
            .filter(|path| !config::path_is_ignored(path, &ignored_paths))
            .collect();
        let marked = watch_session.add_directory_marks(&fsid, &directories)?;
        if arguments.verbose {
            eprintln!(
                "directory-mark prepass for {}: marked {marked} directories",
                mount.path.display()
            );
        }
    }
    let selected_paths: Vec<PathBuf> = selected_mounts
        .iter()
        .map(|mount| mount.path.clone())
        .collect();
    protocol::emit_watch_ready(
        &search_root,
        &selected_paths,
        &watch_session.anchor_paths(),
        watch_session.rename_events_supported(),
        &ignored_paths,
    )?;

    let pending = match watch_session.drain_pending(&search_root, &ignored_paths) {
        Ok(events) => events,
        Err(error) => return report_watch_error(error),
    };
    emit_changes(pending)?;

    while !signals::requested() {
        match watch_session.wait_for_changes(&search_root, &ignored_paths) {
            Ok(events) => emit_changes(events)?,
            Err(error) => return report_watch_error(error),
        }
    }
    Ok(())
}

fn emit_changes(changes: Vec<watcher::Change>) -> io::Result<()> {
    for change in changes {
        match change {
            watcher::Change::Created(path) => protocol::emit_created(&path)?,
            watcher::Change::Deleted(path) => protocol::emit_deleted(&path)?,
            watcher::Change::Renamed(old_path, new_path) => {
                protocol::emit_renamed(&old_path, &new_path)?
            }
            watcher::Change::ResyncRequired(path, reason) => {
                protocol::emit_resync_required(&path, reason)?
            }
        }
    }
    Ok(())
}

fn report_watch_error(error: watcher::WatchError) -> io::Result<()> {
    let (code, message) = match &error {
        watcher::WatchError::QueueOverflow => (
            "queue_overflow",
            String::from("fanotify queue overflow; rebuild the watched index"),
        ),
        watcher::WatchError::Io(error) => ("watch_failed", error.to_string()),
    };
    protocol::emit_error(code, &message, true)?;
    Err(io::Error::other(error.to_string()))
}
