mod btrfs;
mod cli;
mod index;
mod linux;
mod signals;
mod watcher;

use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Instant;

use index::FileIndex;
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
    let arguments = cli::parse_args(std::env::args_os())?;
    signals::install()?;

    let total_start = Instant::now();
    let mount = OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_RDONLY)
        .open(&arguments.mount_point)?;
    if !mount.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Btrfs mount point must be a directory",
        ));
    }
    let mount_path = std::fs::canonicalize(&arguments.mount_point)?;

    let discovery_start = Instant::now();
    let mounted_tree_id = btrfs::mounted_tree_id(mount.as_raw_fd()).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("BTRFS_IOC_GET_SUBVOL_INFO (is this a Btrfs mount?): {error}"),
        )
    })?;
    let (root_refs, subvolumes) = btrfs::discover_subvolumes(
        mount.as_raw_fd(),
        mounted_tree_id,
        &mount_path,
        arguments.include_snapshots,
    )?;
    eprintln!(
        "subvolume discovery: {:.3} s ({} indexed subvolumes; {} root references)",
        discovery_start.elapsed().as_secs_f64(),
        subvolumes.len(),
        root_refs.len()
    );

    let scan_start = Instant::now();
    let entries = btrfs::scan_entries(mount.as_raw_fd(), &subvolumes)?;
    eprintln!(
        "B-tree metadata scan: {:.3} s ({} indexed entries)",
        scan_start.elapsed().as_secs_f64(),
        entries.len()
    );

    let index_start = Instant::now();
    let mut file_index = FileIndex::build(entries, &subvolumes)?;
    eprintln!(
        "hash map and path reconstruction: {:.3} s",
        index_start.elapsed().as_secs_f64()
    );

    let matches = file_index.print_results(arguments.search.as_deref());
    if arguments.search.is_some() {
        eprintln!("matching entries: {matches}");
    }
    eprintln!(
        "total indexing time: {:.3} s; total indexed entries: {}",
        total_start.elapsed().as_secs_f64(),
        file_index.entries.len()
    );

    if arguments.watch && !signals::requested() {
        eprintln!("watching for filesystem changes; press Ctrl-C to stop");
        watcher::watch(
            mount.as_raw_fd(),
            arguments.search.as_deref(),
            &mut file_index.paths,
        )?;
    }
    Ok(())
}
