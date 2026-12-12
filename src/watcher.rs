use std::collections::{HashMap, HashSet};
use std::ffi::c_ulong;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use crate::config::IgnoreRules;
use crate::linux::{
    close, fanotify_init, fanotify_mark, open_by_handle_at, poll, read, FanotifyEventInfoHeader,
    FanotifyEventMetadata, FileHandle, PollFd, EAGAIN, EINTR, FANOTIFY_METADATA_VERSION,
    FAN_CLASS_NOTIF, FAN_CLOEXEC, FAN_CREATE, FAN_DELETE, FAN_EVENT_INFO_TYPE_DFID_NAME,
    FAN_EVENT_INFO_TYPE_NEW_DFID_NAME, FAN_EVENT_INFO_TYPE_OLD_DFID_NAME, FAN_EVENT_ON_CHILD,
    FAN_MARK_ADD, FAN_MARK_FILESYSTEM, FAN_MARK_MOUNT, FAN_MARK_ONLYDIR, FAN_MOVED_FROM,
    FAN_MOVED_TO, FAN_NOFD, FAN_NONBLOCK, FAN_Q_OVERFLOW, FAN_RENAME, FAN_REPORT_DFID_NAME,
    FAN_UNLIMITED_MARKS, O_CLOEXEC, O_DIRECTORY, O_NONBLOCK, O_RDONLY, POLLERR, POLLHUP, POLLIN,
    POLLNVAL,
};
use crate::signals;

const EVENT_BUFFER_SIZE: usize = 64 * 1024;
const FID_HANDLE_OFFSET: usize = 12;
const FILE_HANDLE_HEADER_SIZE: usize = 8;
const REQUIRED_EVENTS: u64 = FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO;
const CHILD_EVENTS: u64 = REQUIRED_EVENTS | FAN_RENAME | FAN_EVENT_ON_CHILD;
const INITIAL_DRAIN_LIMIT: Duration = Duration::from_millis(250);
const INITIAL_DRAIN_BYTES: usize = 16 * 1024 * 1024;
const STALE_HANDLE_RESYNC_INTERVAL: Duration = Duration::from_secs(2);
const ENOENT: i32 = 2;
const ENOTDIR: i32 = 20;
const ESTALE: i32 = 116;

#[derive(Clone, Debug)]
pub struct Anchor {
    pub fsid: [u8; 16],
    pub tree_id: u64,
    pub path: PathBuf,
    pub fd: RawFd,
}

#[derive(Debug, Eq, Hash, PartialEq)]
pub enum Change {
    Created(PathBuf),
    Deleted(PathBuf),
    Renamed(PathBuf, PathBuf),
    ResyncRequired(PathBuf, &'static str),
}

pub struct WatchSession {
    groups: Vec<WatchGroup>,
    last_stale_resync: Option<Instant>,
}

struct WatchGroup {
    event_fd: OwnedFd,
    anchor_fds: Vec<RawFd>,
    anchor_paths: Vec<PathBuf>,
    fsid: [u8; 16],
    rename_events: bool,
    mark_mode: MarkMode,
    scope_roots: Vec<PathBuf>,
    allowed_devices: HashSet<u64>,
    marked_directories: HashSet<PathBuf>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MarkMode {
    Filesystem,
    Mount,
    Directories,
}

#[derive(Debug)]
pub enum WatchError {
    QueueOverflow,
    Io(io::Error),
}

impl fmt::Display for WatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueOverflow => formatter.write_str("fanotify queue overflow"),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for WatchError {}

impl From<io::Error> for WatchError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl WatchSession {
    pub fn initialize(
        all_anchors: &[Anchor],
        selected_anchors: &[Anchor],
        verbose: bool,
    ) -> io::Result<Self> {
        let selected_fsids: HashSet<[u8; 16]> =
            selected_anchors.iter().map(|anchor| anchor.fsid).collect();
        let mut groups_by_fsid: HashMap<[u8; 16], Vec<&Anchor>> = HashMap::new();
        for anchor in all_anchors {
            if selected_fsids.contains(&anchor.fsid) {
                groups_by_fsid.entry(anchor.fsid).or_default().push(anchor);
            }
        }

        let mut groups = Vec::new();
        for (fsid, mut anchors) in groups_by_fsid {
            let selected_mounts: Vec<&Anchor> = selected_anchors
                .iter()
                .filter(|anchor| anchor.fsid == fsid)
                .collect();
            anchors.sort_by_key(|anchor| {
                (
                    anchor.tree_id != 5,
                    anchor.path.components().count(),
                    anchor.path.clone(),
                )
            });
            let mut filesystem_group = None;
            let mut last_error = None;
            for anchor in &anchors {
                match try_broad_mark(anchor, &anchors, FAN_MARK_FILESYSTEM, MarkMode::Filesystem) {
                    Ok(group) => {
                        filesystem_group = Some(group);
                        break;
                    }
                    Err(error) => last_error = Some(error),
                }
            }

            if let Some(group) = filesystem_group {
                groups.push(group);
                continue;
            }

            if verbose {
                eprintln!(
                    "FAN_MARK_FILESYSTEM unavailable for Btrfs filesystem {:02x?} ({})",
                    fsid,
                    last_error
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "no usable anchor".to_owned())
                );
            }
            let filesystem_error = last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "no usable filesystem-mark anchor".to_owned());
            for anchor in selected_mounts {
                let mount_anchors = [anchor];
                match try_mount_group(fsid, &mount_anchors) {
                    Ok(group) => groups.push(group),
                    Err(mount_error) => {
                        if verbose {
                            eprintln!(
                                "Mount mark unavailable for {} ({mount_error}); \
                                 falling back to directory marks",
                                anchor.path.display()
                            );
                        }
                        match try_directory_group(fsid, &mount_anchors, verbose) {
                            Ok(group) => groups.push(group),
                            Err(directory_error) => {
                                return Err(io::Error::new(
                                    directory_error.kind(),
                                    format!(
                                        "fanotify could not monitor Btrfs mount {}: \
                                         directory-mark fallback failed ({directory_error}); \
                                         mount mark: {mount_error}; filesystem mark: {filesystem_error}",
                                        anchor.path.display()
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            groups,
            last_stale_resync: None,
        })
    }

    pub fn anchor_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .groups
            .iter()
            .flat_map(|group| group.anchor_paths.iter().cloned())
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    pub fn rename_events_supported(&self) -> bool {
        self.groups.iter().all(|group| group.rename_events)
    }

    pub fn requires_directory_marks(&self, fsid: &[u8; 16], mount_path: &Path) -> bool {
        self.groups.iter().any(|group| {
            group.fsid == *fsid
                && group.mark_mode == MarkMode::Directories
                && group.scope_roots.iter().any(|root| root == mount_path)
        })
    }

    pub fn add_directory_marks(
        &mut self,
        fsid: &[u8; 16],
        mount_path: &Path,
        directories: &[PathBuf],
    ) -> io::Result<usize> {
        let mut marked = 0;
        for group in &mut self.groups {
            if group.fsid != *fsid
                || group.mark_mode != MarkMode::Directories
                || !group.scope_roots.iter().any(|root| root == mount_path)
            {
                continue;
            }
            for directory in directories {
                if signals::requested() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "directory-mark preparation interrupted",
                    ));
                }
                if group.mark_directory(directory)? {
                    marked += 1;
                }
            }
        }
        Ok(marked)
    }

    pub fn drain_pending(
        &mut self,
        search_root: &Path,
        ignored_paths: &IgnoreRules,
    ) -> Result<Vec<Change>, WatchError> {
        let started = Instant::now();
        let mut bytes_read = 0_usize;
        let mut changes = Vec::new();
        for index in 0..self.groups.len() {
            while let Some(buffer) = read_group(&self.groups[index])? {
                bytes_read = bytes_read.saturating_add(buffer.len());
                changes.extend(parse_events(
                    &mut self.groups[index],
                    &buffer,
                    search_root,
                    ignored_paths,
                )?);
                if started.elapsed() >= INITIAL_DRAIN_LIMIT || bytes_read >= INITIAL_DRAIN_BYTES {
                    return Ok(changes);
                }
            }
        }
        Ok(self.rate_limit_stale_resync(changes))
    }

    pub fn wait_for_changes(
        &mut self,
        search_root: &Path,
        ignored_paths: &IgnoreRules,
    ) -> Result<Vec<Change>, WatchError> {
        let mut descriptors: Vec<PollFd> = self
            .groups
            .iter()
            .map(|group| PollFd {
                fd: group.event_fd.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: descriptors is a valid, writable pollfd array.
        let result = unsafe { poll(descriptors.as_mut_ptr(), descriptors.len() as c_ulong, 500) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(EINTR) && signals::requested() {
                return Ok(Vec::new());
            }
            if error.raw_os_error() == Some(EINTR) {
                return Ok(Vec::new());
            }
            return Err(error.into());
        }

        let mut changes = Vec::new();
        for (index, descriptor) in descriptors.iter().enumerate() {
            if descriptor.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
                return Err(io::Error::other("fanotify descriptor reported an error").into());
            }
            if descriptor.revents & POLLIN == 0 {
                continue;
            }
            while let Some(buffer) = read_group(&self.groups[index])? {
                changes.extend(parse_events(
                    &mut self.groups[index],
                    &buffer,
                    search_root,
                    ignored_paths,
                )?);
            }
        }
        Ok(self.rate_limit_stale_resync(changes))
    }

    fn rate_limit_stale_resync(&mut self, changes: Vec<Change>) -> Vec<Change> {
        let mut output = Vec::with_capacity(changes.len());
        for change in changes {
            if matches!(&change, Change::ResyncRequired(_, "stale_parent_handle")) {
                if self
                    .last_stale_resync
                    .is_some_and(|last| last.elapsed() < STALE_HANDLE_RESYNC_INTERVAL)
                {
                    continue;
                }
                self.last_stale_resync = Some(Instant::now());
            }
            output.push(change);
        }
        output
    }
}

fn try_broad_mark(
    anchor: &Anchor,
    anchors: &[&Anchor],
    mark_type: u32,
    mode: MarkMode,
) -> io::Result<WatchGroup> {
    let event_fd = new_event_fd(false)?;
    let mark_flags = FAN_MARK_ADD | mark_type;
    let rename_events =
        mark_with_rename_fallback(event_fd.as_raw_fd(), mark_flags, anchor.fd, REQUIRED_EVENTS)?;
    Ok(WatchGroup {
        event_fd,
        anchor_fds: anchors.iter().map(|anchor| anchor.fd).collect(),
        anchor_paths: vec![anchor.path.clone()],
        fsid: anchor.fsid,
        rename_events,
        mark_mode: mode,
        scope_roots: Vec::new(),
        allowed_devices: HashSet::new(),
        marked_directories: HashSet::new(),
    })
}

fn try_mount_group(fsid: [u8; 16], anchors: &[&Anchor]) -> io::Result<WatchGroup> {
    let event_fd = new_event_fd(false)?;
    let mut rename_events = true;
    let mut scope_roots = Vec::with_capacity(anchors.len());
    let mut allowed_devices = HashSet::new();
    for anchor in anchors {
        rename_events &= mark_with_rename_fallback(
            event_fd.as_raw_fd(),
            FAN_MARK_ADD | FAN_MARK_MOUNT,
            anchor.fd,
            REQUIRED_EVENTS,
        )?;
        scope_roots.push(anchor.path.clone());
        allowed_devices.insert(std::fs::metadata(&anchor.path)?.dev());
    }
    Ok(WatchGroup {
        event_fd,
        anchor_fds: anchors.iter().map(|anchor| anchor.fd).collect(),
        anchor_paths: anchors.iter().map(|anchor| anchor.path.clone()).collect(),
        fsid,
        rename_events,
        mark_mode: MarkMode::Mount,
        scope_roots,
        allowed_devices,
        marked_directories: HashSet::new(),
    })
}

fn try_directory_group(
    fsid: [u8; 16],
    anchors: &[&Anchor],
    verbose: bool,
) -> io::Result<WatchGroup> {
    if anchors.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no Btrfs mount roots available for directory marks",
        ));
    }
    let event_fd = new_event_fd(true)?;
    let mut group = WatchGroup {
        event_fd,
        anchor_fds: anchors.iter().map(|anchor| anchor.fd).collect(),
        anchor_paths: anchors.iter().map(|anchor| anchor.path.clone()).collect(),
        fsid,
        rename_events: true,
        mark_mode: MarkMode::Directories,
        scope_roots: anchors.iter().map(|anchor| anchor.path.clone()).collect(),
        allowed_devices: HashSet::new(),
        marked_directories: HashSet::new(),
    };
    for anchor in anchors {
        let device = std::fs::metadata(&anchor.path)?.dev();
        group.allowed_devices.insert(device);
        group.mark_directory(&anchor.path)?;
    }
    if verbose {
        eprintln!(
            "Using recursive fanotify directory marks for Btrfs filesystem {:02x?}",
            fsid
        );
    }
    Ok(group)
}

fn new_event_fd(unlimited_marks: bool) -> io::Result<OwnedFd> {
    let base_flags = FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_CLOEXEC | FAN_NONBLOCK;
    let fd_flags = O_RDONLY | O_NONBLOCK | O_CLOEXEC;
    if unlimited_marks {
        // SAFETY: fanotify_init takes scalar flags and returns a new descriptor.
        let raw_fd = unsafe { fanotify_init(base_flags | FAN_UNLIMITED_MARKS, fd_flags as u32) };
        if raw_fd >= 0 {
            // SAFETY: raw_fd is newly created and owned here.
            return Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) });
        }
    }
    // SAFETY: fanotify_init takes scalar flags and returns a new descriptor.
    let raw_fd = unsafe { fanotify_init(base_flags, fd_flags as u32) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw_fd is newly created and owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

fn mark_with_rename_fallback(
    event_fd: RawFd,
    flags: u32,
    target_fd: RawFd,
    base_mask: u64,
) -> io::Result<bool> {
    if mark(event_fd, flags, base_mask | FAN_RENAME, target_fd).is_ok() {
        return Ok(true);
    }
    mark(event_fd, flags, base_mask, target_fd)?;
    Ok(false)
}

fn mark(fd: RawFd, flags: u32, mask: u64, target_fd: RawFd) -> io::Result<()> {
    // SAFETY: NULL pathname is required for fanotify descriptor marks.
    let result = unsafe { fanotify_mark(fd, flags, mask, target_fd, ptr::null()) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl WatchGroup {
    fn mark_directory(&mut self, path: &Path) -> io::Result<bool> {
        if self.mark_mode != MarkMode::Directories {
            return Ok(false);
        }
        if self.marked_directories.contains(path) {
            return Ok(false);
        }
        if !self.scope_roots.iter().any(|scope| path.starts_with(scope)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to add a fanotify directory mark outside selected mount roots",
            ));
        }
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => metadata,
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !self.allowed_devices.contains(&metadata.dev()) {
            return Ok(false);
        }
        let directory = match OpenOptions::new()
            .read(true)
            .custom_flags(O_RDONLY | O_DIRECTORY | O_CLOEXEC)
            .open(path)
        {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let rename_events = mark_with_rename_fallback(
            self.event_fd.as_raw_fd(),
            FAN_MARK_ADD | FAN_MARK_ONLYDIR,
            directory.as_raw_fd(),
            CHILD_EVENTS,
        )?;
        self.rename_events &= rename_events;
        self.marked_directories.insert(path.to_path_buf());
        Ok(true)
    }

    fn forget_directory_tree(&mut self, path: &Path) {
        self.marked_directories
            .retain(|candidate| !candidate.starts_with(path));
    }

    fn rebase_directory_tree(&mut self, old_path: &Path, new_path: &Path) {
        let rebased: Vec<PathBuf> = self
            .marked_directories
            .iter()
            .filter_map(|path| {
                path.strip_prefix(old_path)
                    .ok()
                    .map(|suffix| new_path.join(suffix))
            })
            .collect();
        self.forget_directory_tree(old_path);
        self.marked_directories.extend(rebased);
    }
}

fn read_group(group: &WatchGroup) -> Result<Option<Vec<u8>>, WatchError> {
    let mut buffer = vec![0_u8; EVENT_BUFFER_SIZE];
    // SAFETY: buffer is writable for the requested byte count.
    let count = unsafe {
        read(
            group.event_fd.as_raw_fd(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if count < 0 {
        let error = io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(EAGAIN | EINTR)) {
            return Ok(None);
        }
        return Err(error.into());
    }
    if count == 0 {
        return Ok(None);
    }
    buffer.truncate(count as usize);
    Ok(Some(buffer))
}

fn parse_events(
    group: &mut WatchGroup,
    buffer: &[u8],
    search_root: &Path,
    ignored_paths: &IgnoreRules,
) -> Result<Vec<Change>, WatchError> {
    let mut changes = Vec::new();
    let mut offset = 0_usize;
    while offset < buffer.len() {
        let metadata_end = offset
            .checked_add(size_of::<FanotifyEventMetadata>())
            .filter(|end| *end <= buffer.len())
            .ok_or_else(|| invalid_data("truncated fanotify event metadata"))?;
        // SAFETY: the length check ensures the entire metadata header is present.
        let metadata: FanotifyEventMetadata =
            unsafe { ptr::read_unaligned(buffer[offset..metadata_end].as_ptr().cast()) };
        let event_length = metadata.event_len as usize;
        if metadata.vers != FANOTIFY_METADATA_VERSION
            || (metadata.metadata_len as usize) < size_of::<FanotifyEventMetadata>()
            || event_length < metadata.metadata_len as usize
            || event_length > buffer.len() - offset
        {
            close_event_fd(metadata.fd);
            return Err(invalid_data("invalid fanotify event metadata").into());
        }
        if metadata.mask & FAN_Q_OVERFLOW != 0 {
            close_event_fd(metadata.fd);
            return Err(WatchError::QueueOverflow);
        }
        let event = &buffer[offset..offset + event_length];
        match parse_event(group, &metadata, event, search_root, ignored_paths) {
            Ok(mut event_changes) => changes.append(&mut event_changes),
            Err(error) => {
                close_event_fd(metadata.fd);
                return Err(error);
            }
        }
        close_event_fd(metadata.fd);
        offset += event_length;
    }
    Ok(changes)
}

fn parse_event(
    group: &mut WatchGroup,
    metadata: &FanotifyEventMetadata,
    event: &[u8],
    search_root: &Path,
    ignored_paths: &IgnoreRules,
) -> Result<Vec<Change>, WatchError> {
    let mut position = metadata.metadata_len as usize;
    let mut normal = Vec::new();
    let mut old_path = None;
    let mut new_path = None;
    while position < event.len() {
        let header_end = position
            .checked_add(size_of::<FanotifyEventInfoHeader>())
            .filter(|end| *end <= event.len())
            .ok_or_else(|| invalid_data("truncated fanotify info header"))?;
        // SAFETY: the length check ensures the whole info header is readable.
        let header: FanotifyEventInfoHeader =
            unsafe { ptr::read_unaligned(event[position..header_end].as_ptr().cast()) };
        let record_end = position
            .checked_add(header.len as usize)
            .filter(|end| {
                *end <= event.len() && header.len as usize >= size_of::<FanotifyEventInfoHeader>()
            })
            .ok_or_else(|| invalid_data("invalid fanotify info record length"))?;
        let record = &event[position..record_end];
        match header.info_type {
            FAN_EVENT_INFO_TYPE_DFID_NAME => {
                let Some(path) = resolve_event_or_resync(group, record)? else {
                    return Ok(vec![Change::ResyncRequired(
                        search_root.to_path_buf(),
                        "stale_parent_handle",
                    )]);
                };
                normal.push(path);
            }
            FAN_EVENT_INFO_TYPE_OLD_DFID_NAME => {
                let Some(path) = resolve_event_or_resync(group, record)? else {
                    return Ok(vec![Change::ResyncRequired(
                        search_root.to_path_buf(),
                        "stale_parent_handle",
                    )]);
                };
                old_path = Some(path);
            }
            FAN_EVENT_INFO_TYPE_NEW_DFID_NAME => {
                let Some(path) = resolve_event_or_resync(group, record)? else {
                    return Ok(vec![Change::ResyncRequired(
                        search_root.to_path_buf(),
                        "stale_parent_handle",
                    )]);
                };
                new_path = Some(path);
            }
            _ => {}
        }
        position = record_end;
    }

    let mut changes = Vec::new();
    if group.rename_events {
        if let (Some(old), Some(new)) = (old_path.as_ref(), new_path.as_ref()) {
            match (old.starts_with(search_root), new.starts_with(search_root)) {
                (true, true) => changes.push(Change::Renamed(old.clone(), new.clone())),
                (true, false) => changes.push(Change::Deleted(old.clone())),
                (false, true) => changes.push(Change::Created(new.clone())),
                (false, false) => {}
            }
            return expand_directory_changes(group, changes, ignored_paths);
        }
    }
    if let Some(old) = old_path {
        if old.starts_with(search_root) {
            changes.push(Change::Deleted(old));
        }
    }
    if let Some(new) = new_path {
        if new.starts_with(search_root) {
            changes.push(Change::Created(new));
        }
    }
    for path in normal {
        if !path.starts_with(search_root) {
            continue;
        }
        if metadata.mask & (FAN_DELETE | FAN_MOVED_FROM) != 0 {
            changes.push(Change::Deleted(path));
        } else if metadata.mask & (FAN_CREATE | FAN_MOVED_TO) != 0 {
            changes.push(Change::Created(path));
        }
    }
    expand_directory_changes(group, changes, ignored_paths)
}

fn expand_directory_changes(
    group: &mut WatchGroup,
    changes: Vec<Change>,
    ignored_paths: &IgnoreRules,
) -> Result<Vec<Change>, WatchError> {
    let mut expanded = Vec::new();
    for change in changes {
        match change {
            Change::Created(path) if ignored_paths.is_ignored(&path) => {}
            Change::ResyncRequired(path, _) if ignored_paths.is_ignored(&path) => {}
            Change::ResyncRequired(path, reason) => {
                expanded.push(Change::ResyncRequired(path, reason))
            }
            Change::Created(path) => match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {
                    if group.mark_mode == MarkMode::Directories {
                        group.mark_directory(&path)?;
                    }
                    expanded.push(Change::Created(path.clone()));
                    expanded.push(Change::ResyncRequired(
                        path,
                        "directory_contents_need_refresh",
                    ));
                }
                Ok(_) => expanded.push(Change::Created(path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    expanded.push(Change::Created(path))
                }
                Err(error) => return Err(error.into()),
            },
            Change::Deleted(path) if ignored_paths.is_ignored(&path) => {}
            Change::Deleted(path) => {
                group.forget_directory_tree(&path);
                expanded.push(Change::Deleted(path));
            }
            Change::Renamed(old_path, new_path)
                if ignored_paths.is_ignored(&old_path) && ignored_paths.is_ignored(&new_path) => {}
            Change::Renamed(old_path, new_path) if ignored_paths.is_ignored(&old_path) => {
                if std::fs::symlink_metadata(&new_path).is_ok_and(|metadata| metadata.is_dir()) {
                    if group.mark_mode == MarkMode::Directories {
                        group.mark_directory(&new_path)?;
                    }
                    expanded.push(Change::ResyncRequired(
                        new_path.clone(),
                        "directory_contents_need_refresh",
                    ));
                }
                expanded.push(Change::Created(new_path));
            }
            Change::Renamed(old_path, new_path) if ignored_paths.is_ignored(&new_path) => {
                group.forget_directory_tree(&old_path);
                expanded.push(Change::Deleted(old_path));
            }
            Change::Renamed(old_path, new_path) => {
                group.rebase_directory_tree(&old_path, &new_path);
                expanded.push(Change::Renamed(old_path, new_path));
            }
        }
    }
    Ok(expanded)
}

fn resolve_event_name(group: &WatchGroup, record: &[u8]) -> Result<PathBuf, WatchError> {
    let fixed_size = FID_HANDLE_OFFSET + FILE_HANDLE_HEADER_SIZE;
    if record.len() < fixed_size {
        return Err(invalid_data("truncated fanotify DFID_NAME record").into());
    }
    let handle_bytes = u32::from_ne_bytes(
        record[FID_HANDLE_OFFSET..FID_HANDLE_OFFSET + size_of::<u32>()]
            .try_into()
            .expect("validated file-handle length"),
    ) as usize;
    let handle_type = i32::from_ne_bytes(
        record[FID_HANDLE_OFFSET + size_of::<u32>()..fixed_size]
            .try_into()
            .expect("validated file-handle type"),
    );
    let name_start = fixed_size
        .checked_add(handle_bytes)
        .filter(|end| *end < record.len())
        .ok_or_else(|| invalid_data("fanotify file handle exceeds its record"))?;
    let name = &record[name_start..];
    let name_end = name
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| invalid_data("unterminated fanotify event name"))?;
    let name = &name[..name_end];
    if name.is_empty() || name.contains(&b'/') {
        return Err(invalid_data("invalid fanotify event name").into());
    }

    let allocation_size = size_of::<FileHandle>()
        .checked_add(handle_bytes)
        .ok_or_else(|| io::Error::other("file handle size overflow"))?;
    let mut storage = vec![0_u64; allocation_size.div_ceil(size_of::<u64>())];
    let handle = storage.as_mut_ptr().cast::<FileHandle>();
    // SAFETY: storage is u64-aligned and large enough for the fixed handle
    // header and opaque handle bytes.
    unsafe {
        ptr::addr_of_mut!((*handle).handle_bytes).write(handle_bytes as u32);
        ptr::addr_of_mut!((*handle).handle_type).write(handle_type);
        ptr::copy_nonoverlapping(
            record[fixed_size..name_start].as_ptr(),
            handle.cast::<u8>().add(offset_of!(FileHandle, f_handle)),
            handle_bytes,
        );
    }
    let mut last_error = None;
    for mount_fd in &group.anchor_fds {
        // SAFETY: handle points to a valid variable-sized file_handle.
        let parent_fd = unsafe { open_by_handle_at(*mount_fd, handle, O_RDONLY | O_DIRECTORY) };
        if parent_fd < 0 {
            last_error = Some(io::Error::last_os_error());
            continue;
        }
        // SAFETY: parent_fd is owned after a successful open_by_handle_at call.
        let parent = unsafe { File::from_raw_fd(parent_fd) };
        match parent.metadata() {
            Ok(metadata) if metadata.is_dir() => {
                match std::fs::read_link(format!("/proc/self/fd/{}", parent.as_raw_fd())) {
                    Ok(parent_path) => {
                        return Ok(parent_path.join(std::ffi::OsString::from_vec(name.to_vec())));
                    }
                    Err(error) => last_error = Some(error),
                }
            }
            Ok(_) => last_error = Some(invalid_data("fanotify parent handle is not a directory")),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no handle anchor available"))
        .into())
}

fn resolve_event_or_resync(
    group: &WatchGroup,
    record: &[u8],
) -> Result<Option<PathBuf>, WatchError> {
    match resolve_event_name(group, record) {
        Ok(path) => Ok(Some(path)),
        Err(WatchError::Io(error)) if is_stale_handle_error(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_stale_handle_error(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(ENOENT | ENOTDIR | ESTALE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_parent_handle_errors_are_resyncable() {
        assert!(is_stale_handle_error(&io::Error::from_raw_os_error(ESTALE)));
        assert!(is_stale_handle_error(&io::Error::from_raw_os_error(ENOENT)));
        assert!(is_stale_handle_error(&io::Error::from_raw_os_error(
            ENOTDIR
        )));
        assert!(!is_stale_handle_error(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "permission denied"
        )));
    }
}

fn close_event_fd(fd: i32) {
    if fd >= 0 && fd != FAN_NOFD {
        // SAFETY: fanotify transfers ownership of positive event descriptors.
        unsafe {
            close(fd);
        }
    }
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
