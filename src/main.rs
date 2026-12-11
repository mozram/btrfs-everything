mod btrfs;
mod cli;
mod index;
mod linux;
mod mounts;
mod signals;

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Instant;

use index::{matches_query, FileIndex};
use linux::{O_DIRECTORY, O_RDONLY};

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
    let candidates = mounts::mounts_at_or_below(&search_root, &discovered_mounts);
    let mut valid_mounts = Vec::new();
    let mut seen_mounts = HashSet::new();
    for candidate in candidates {
        let mount_path = match std::fs::canonicalize(&candidate) {
            Ok(path) if path.starts_with(&search_root) => path,
            Ok(_) => continue,
            Err(error) => {
                eprintln!(
                    "Skipping unavailable Btrfs mount {}: {error}",
                    candidate.display()
                );
                continue;
            }
        };
        if !seen_mounts.insert(mount_path.clone()) {
            continue;
        }
        let mount = match OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_RDONLY)
            .open(&mount_path)
        {
            Ok(mount) if mount.metadata()?.is_dir() => mount,
            Ok(_) => {
                eprintln!(
                    "Skipping non-directory Btrfs mount {}",
                    mount_path.display()
                );
                continue;
            }
            Err(error) => {
                eprintln!(
                    "Skipping unavailable Btrfs mount {}: {error}",
                    mount_path.display()
                );
                continue;
            }
        };
        let tree_id = match btrfs::mounted_tree_id(mount.as_raw_fd()) {
            Ok(tree_id) => tree_id,
            Err(error) => {
                eprintln!(
                    "Skipping invalid Btrfs mount {}: {error}",
                    mount_path.display()
                );
                continue;
            }
        };
        valid_mounts.push((mount_path, mount, tree_id));
    }
    if valid_mounts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no valid Btrfs mount point at or below {}",
                search_root.display()
            ),
        ));
    }

    eprintln!("Search root: {}", search_root.display());
    eprintln!("Using Btrfs mount point(s):");
    for (mount_path, _, _) in &valid_mounts {
        eprintln!("  {}", mount_path.display());
    }

    let mut total_entries = 0_usize;
    let mut printed_paths = HashSet::new();
    let mut matches = 0_usize;
    let mut printed_default_paths = 0_usize;
    for (mount_path, mount, tree_id) in valid_mounts {
        let discovery_start = Instant::now();
        let (root_refs, subvolumes) = btrfs::discover_subvolumes(
            mount.as_raw_fd(),
            tree_id,
            &mount_path,
            arguments.include_snapshots,
        )?;
        eprintln!(
            "  subvolume discovery for {}: {:.3} s ({} subvolumes; {} root references)",
            mount_path.display(),
            discovery_start.elapsed().as_secs_f64(),
            subvolumes.len(),
            root_refs.len()
        );

        let scan_start = Instant::now();
        let entries = btrfs::scan_entries(mount.as_raw_fd(), &subvolumes)?;
        eprintln!(
            "  metadata scan for {}: {:.3} s ({} entries)",
            mount_path.display(),
            scan_start.elapsed().as_secs_f64(),
            entries.len()
        );
        total_entries = total_entries.saturating_add(entries.len());

        let index_start = Instant::now();
        let index = FileIndex::build(entries, &subvolumes)?;
        eprintln!(
            "  path reconstruction for {}: {:.3} s",
            mount_path.display(),
            index_start.elapsed().as_secs_f64()
        );

        for path in index
            .entries
            .iter()
            .filter_map(|entry| entry.path.as_deref())
        {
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

    if arguments.search.is_some() {
        eprintln!("matching entries: {matches}");
    }
    eprintln!(
        "total indexing time: {:.3} s; total indexed entries: {}",
        total_start.elapsed().as_secs_f64(),
        total_entries
    );

    Ok(())
}
