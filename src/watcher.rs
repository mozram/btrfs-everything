use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;

use crate::index::{matches_query, PathSet};
use crate::linux::{
    close, fanotify_init, fanotify_mark, open_by_handle_at, poll, read, FanotifyEventInfoHeader,
    FanotifyEventMetadata, FileHandle, PollFd, EINTR, FANOTIFY_METADATA_VERSION, FAN_CLASS_NOTIF,
    FAN_CREATE, FAN_DELETE, FAN_EVENT_INFO_TYPE_DFID_NAME, FAN_EVENT_INFO_TYPE_NEW_DFID_NAME,
    FAN_EVENT_INFO_TYPE_OLD_DFID_NAME, FAN_MARK_ADD, FAN_MARK_FILESYSTEM, FAN_MOVED_FROM,
    FAN_MOVED_TO, FAN_NOFD, FAN_Q_OVERFLOW, FAN_RENAME, FAN_REPORT_DFID_NAME, O_RDONLY, POLLERR,
    POLLHUP, POLLIN, POLLNVAL,
};
use crate::signals;

const EVENT_BUFFER_SIZE: usize = 64 * 1024;
const FILE_HANDLE_HEADER_SIZE: usize = 8;
const FID_HANDLE_OFFSET: usize = 12;

pub fn watch(mount_fd: RawFd, search: Option<&str>, paths: &mut PathSet) -> io::Result<()> {
    // SAFETY: fanotify_init has no pointer arguments and returns a new file descriptor.
    let fanotify_fd =
        unsafe { fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME, O_RDONLY as u32) };
    if fanotify_fd < 0 {
        return Err(io::Error::new(
            io::Error::last_os_error().kind(),
            format!(
                "fanotify_init (DFID_NAME support may require a newer kernel): {}",
                io::Error::last_os_error()
            ),
        ));
    }
    // SAFETY: fanotify_fd is a newly returned owned descriptor.
    let fanotify = unsafe { File::from_raw_fd(fanotify_fd) };

    let required_mask = FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO;
    let mut event_mask = required_mask | FAN_RENAME;
    if mark_filesystem(fanotify.as_raw_fd(), mount_fd, event_mask).is_err() {
        eprintln!("FAN_RENAME unsupported; watching paired move events");
        event_mask = required_mask;
        mark_filesystem(fanotify.as_raw_fd(), mount_fd, event_mask).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("fanotify_mark (filesystem monitoring may require privileges): {error}"),
            )
        })?;
    }

    let mut buffer = vec![0_u8; EVENT_BUFFER_SIZE];
    while !signals::requested() {
        let mut descriptor = PollFd {
            fd: fanotify.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: descriptor points to one valid pollfd; a finite timeout makes
        // signal handling responsive even when the signal restarts poll().
        let poll_result = unsafe { poll(&mut descriptor, 1, 500) };
        if poll_result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(EINTR) {
                continue;
            }
            return Err(error);
        }
        if poll_result == 0 {
            continue;
        }
        if descriptor.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
            return Err(io::Error::other("fanotify descriptor reported an error"));
        }

        // SAFETY: buffer is writable and its length matches the requested read.
        let bytes_read = unsafe {
            read(
                fanotify.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if bytes_read < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(EINTR) {
                continue;
            }
            return Err(error);
        }
        if bytes_read == 0 {
            continue;
        }
        process_events(mount_fd, search, paths, &buffer[..bytes_read as usize])?;
    }
    Ok(())
}

fn mark_filesystem(fanotify_fd: RawFd, mount_fd: RawFd, mask: u64) -> io::Result<()> {
    // SAFETY: NULL pathname is required for a filesystem mark; mount_fd is open.
    let result = unsafe {
        fanotify_mark(
            fanotify_fd,
            FAN_MARK_ADD | FAN_MARK_FILESYSTEM,
            mask,
            mount_fd,
            ptr::null(),
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn process_events(
    mount_fd: RawFd,
    search: Option<&str>,
    paths: &mut PathSet,
    buffer: &[u8],
) -> io::Result<()> {
    let mut position = 0_usize;
    while position < buffer.len() {
        let metadata_end = position
            .checked_add(size_of::<FanotifyEventMetadata>())
            .filter(|end| *end <= buffer.len())
            .ok_or_else(|| invalid_data("truncated fanotify event metadata"))?;
        // SAFETY: the length check ensures the entire fixed header is present.
        let metadata: FanotifyEventMetadata =
            unsafe { ptr::read_unaligned(buffer[position..metadata_end].as_ptr().cast()) };
        if metadata.vers != FANOTIFY_METADATA_VERSION
            || (metadata.metadata_len as usize) < size_of::<FanotifyEventMetadata>()
            || metadata.event_len < metadata.metadata_len as u32
            || metadata.event_len as usize > buffer.len() - position
        {
            close_event_fd(metadata.fd);
            return Err(invalid_data("invalid fanotify event metadata"));
        }

        let event_end = position + metadata.event_len as usize;
        let event_data = &buffer[position..event_end];
        let result = process_event(mount_fd, search, paths, &metadata, event_data);
        close_event_fd(metadata.fd);
        result?;
        position = event_end;
    }
    Ok(())
}

fn process_event(
    mount_fd: RawFd,
    search: Option<&str>,
    paths: &mut PathSet,
    metadata: &FanotifyEventMetadata,
    event: &[u8],
) -> io::Result<()> {
    if metadata.mask & FAN_Q_OVERFLOW != 0 {
        eprintln!("fanotify queue overflow: live index may be incomplete");
        return Ok(());
    }

    let mut position = metadata.metadata_len as usize;
    let mut single_path = None;
    let mut old_path = None;
    let mut new_path = None;
    while position < event.len() {
        let header_end = position
            .checked_add(size_of::<FanotifyEventInfoHeader>())
            .filter(|end| *end <= event.len())
            .ok_or_else(|| invalid_data("truncated fanotify info header"))?;
        // SAFETY: the length check ensures the complete info header is present.
        let header: FanotifyEventInfoHeader =
            unsafe { ptr::read_unaligned(event[position..header_end].as_ptr().cast()) };
        let record_end = position
            .checked_add(header.len as usize)
            .filter(|end| *end <= event.len() && header.len as usize >= header_end - position)
            .ok_or_else(|| invalid_data("invalid fanotify info record length"))?;

        if matches!(
            header.info_type,
            FAN_EVENT_INFO_TYPE_DFID_NAME
                | FAN_EVENT_INFO_TYPE_OLD_DFID_NAME
                | FAN_EVENT_INFO_TYPE_NEW_DFID_NAME
        ) {
            let resolved = resolve_event_name(mount_fd, &event[position..record_end])?;
            let destination = match header.info_type {
                FAN_EVENT_INFO_TYPE_OLD_DFID_NAME => &mut old_path,
                FAN_EVENT_INFO_TYPE_NEW_DFID_NAME => &mut new_path,
                _ => &mut single_path,
            };
            *destination = Some(resolved);
        }
        position = record_end;
    }

    if let (Some(old), Some(new)) = (&old_path, &new_path) {
        paths.rename(old, new);
        if matches_query(old, search) || matches_query(new, search) {
            println!("RENAME {} -> {}", old.display(), new.display());
        }
        return Ok(());
    }

    for (path, info_type) in [
        (old_path, FAN_EVENT_INFO_TYPE_OLD_DFID_NAME),
        (new_path, FAN_EVENT_INFO_TYPE_NEW_DFID_NAME),
        (single_path, FAN_EVENT_INFO_TYPE_DFID_NAME),
    ] {
        let Some(path) = path else {
            continue;
        };
        let remove = info_type == FAN_EVENT_INFO_TYPE_OLD_DFID_NAME
            || (info_type == FAN_EVENT_INFO_TYPE_DFID_NAME
                && metadata.mask & (FAN_DELETE | FAN_MOVED_FROM) != 0);
        let add = info_type == FAN_EVENT_INFO_TYPE_NEW_DFID_NAME
            || (info_type == FAN_EVENT_INFO_TYPE_DFID_NAME
                && metadata.mask & (FAN_CREATE | FAN_MOVED_TO) != 0);
        if remove {
            paths.remove(&path);
        }
        if add {
            paths.add(path.clone());
        }

        if matches_query(&path, search) {
            let event_name = match info_type {
                FAN_EVENT_INFO_TYPE_OLD_DFID_NAME => "RENAME_FROM",
                FAN_EVENT_INFO_TYPE_NEW_DFID_NAME => "RENAME_TO",
                _ if metadata.mask & FAN_CREATE != 0 => "CREATE",
                _ if metadata.mask & FAN_DELETE != 0 => "DELETE",
                _ if metadata.mask & FAN_MOVED_FROM != 0 => "MOVED_FROM",
                _ if metadata.mask & FAN_MOVED_TO != 0 => "MOVED_TO",
                _ => "EVENT",
            };
            println!("{event_name} {}", path.display());
        }
    }
    Ok(())
}

fn resolve_event_name(mount_fd: RawFd, record: &[u8]) -> io::Result<PathBuf> {
    let minimum_size = FID_HANDLE_OFFSET + FILE_HANDLE_HEADER_SIZE;
    if record.len() < minimum_size {
        return Err(invalid_data("truncated fanotify DFID_NAME record"));
    }
    let handle_bytes = u32::from_ne_bytes(
        record[FID_HANDLE_OFFSET..FID_HANDLE_OFFSET + size_of::<u32>()]
            .try_into()
            .expect("validated file-handle length field"),
    ) as usize;
    let handle_type = i32::from_ne_bytes(
        record[FID_HANDLE_OFFSET + size_of::<u32>()..minimum_size]
            .try_into()
            .expect("validated file-handle type field"),
    );
    let handle_end = minimum_size
        .checked_add(handle_bytes)
        .filter(|end| *end < record.len())
        .ok_or_else(|| invalid_data("fanotify file handle exceeds its record"))?;
    let name = &record[handle_end..];
    let name_end = name
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| invalid_data("unterminated fanotify event name"))?;
    let name = &name[..name_end];
    if name.is_empty() || name.contains(&b'/') {
        return Err(invalid_data("invalid fanotify event name"));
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
            record[minimum_size..handle_end].as_ptr(),
            (handle.cast::<u8>()).add(offset_of!(FileHandle, f_handle)),
            handle_bytes,
        );
    }

    // SAFETY: handle points to the initialized variable-sized file_handle.
    let parent_fd = unsafe { open_by_handle_at(mount_fd, handle, O_RDONLY) };
    if parent_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: parent_fd is owned after a successful open_by_handle_at call.
    let parent = unsafe { File::from_raw_fd(parent_fd) };
    if !parent.metadata()?.is_dir() {
        return Err(invalid_data("fanotify parent handle is not a directory"));
    }
    let parent_path = std::fs::read_link(format!("/proc/self/fd/{}", parent.as_raw_fd()))?;
    Ok(parent_path.join(std::ffi::OsString::from_vec(name.to_vec())))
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
