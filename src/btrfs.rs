use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr;

use crate::linux::{ioc, ioctl, BTRFS_IOCTL_MAGIC, EOVERFLOW, IOC_READ, IOC_WRITE};
use crate::signals;

const SEARCH_BUFFER_SIZE: usize = 64 * 1024;
const ROOT_TREE_ID: u64 = 1;
const FS_TREE_ROOT_INODE: u64 = 256;
const ROOT_REF_KEY: u32 = 156;
const ROOT_ITEM_KEY: u32 = 132;
const INODE_REF_KEY: u32 = 12;
const INODE_ITEM_KEY: u32 = 1;
const ROOT_SUBVOL_RDONLY: u64 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SearchKey {
    tree_id: u64,
    min_objectid: u64,
    max_objectid: u64,
    min_offset: u64,
    max_offset: u64,
    min_transid: u64,
    max_transid: u64,
    min_type: u32,
    max_type: u32,
    nr_items: u32,
    unused: u32,
    unused1: u64,
    unused2: u64,
    unused3: u64,
    unused4: u64,
}

#[repr(C)]
struct SearchArgsV2 {
    key: SearchKey,
    buffer_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SearchHeader {
    transid: u64,
    objectid: u64,
    offset: u64,
    item_type: u32,
    len: u32,
}

#[repr(C, packed)]
struct InodeRefDisk {
    index: u64,
    name_len: u16,
}

#[repr(C, packed)]
struct RootRefDisk {
    dirid: u64,
    sequence: u64,
    name_len: u16,
}

#[repr(C, packed)]
struct BtrfsTimespecDisk {
    sec: u64,
    nsec: u32,
}

#[repr(C, packed)]
struct BtrfsInodeItemDisk {
    generation: u64,
    transid: u64,
    size: u64,
    nbytes: u64,
    block_group: u64,
    nlink: u32,
    uid: u32,
    gid: u32,
    mode: u32,
    rdev: u64,
    flags: u64,
    sequence: u64,
    reserved: [u64; 4],
    atime: BtrfsTimespecDisk,
    ctime: BtrfsTimespecDisk,
    mtime: BtrfsTimespecDisk,
    otime: BtrfsTimespecDisk,
}

#[repr(C, packed)]
struct RootItemFlagsPrefix {
    inode: BtrfsInodeItemDisk,
    generation: u64,
    root_dirid: u64,
    bytenr: u64,
    byte_limit: u64,
    bytes_used: u64,
    last_snapshot: u64,
    flags: u64,
}

#[repr(C)]
struct BtrfsIoctlTimespec {
    sec: u64,
    nsec: u32,
    reserved: u32,
}

#[repr(C)]
struct GetSubvolumeInfo {
    tree_id: u64,
    name: [i8; 256],
    parent_id: u64,
    dir_id: u64,
    generation: u64,
    flags: u64,
    uuid: [u8; 16],
    parent_uuid: [u8; 16],
    received_uuid: [u8; 16],
    ctransid: u64,
    otransid: u64,
    stransid: u64,
    rtransid: u64,
    ctime: BtrfsIoctlTimespec,
    otime: BtrfsIoctlTimespec,
    stime: BtrfsIoctlTimespec,
    rtime: BtrfsIoctlTimespec,
    reserved: [u64; 8],
}

#[repr(C)]
struct InodeLookupArgs {
    tree_id: u64,
    object_id: u64,
    name: [i8; 4080],
}

#[repr(C)]
struct FsInfoArgs {
    max_id: u64,
    num_devices: u64,
    fsid: [u8; 16],
    nodesize: u32,
    sectorsize: u32,
    clone_alignment: u32,
    csum_type: u16,
    csum_size: u16,
    flags: u64,
    generation: u64,
    metadata_uuid: [u8; 16],
    reserved: [u8; 944],
}

const IOC_TREE_SEARCH_V2: std::ffi::c_ulong = ioc(
    IOC_READ | IOC_WRITE,
    BTRFS_IOCTL_MAGIC,
    17,
    size_of::<SearchArgsV2>(),
);
const IOC_INO_LOOKUP: std::ffi::c_ulong = ioc(
    IOC_READ | IOC_WRITE,
    BTRFS_IOCTL_MAGIC,
    18,
    size_of::<InodeLookupArgs>(),
);
const IOC_GET_SUBVOL_INFO: std::ffi::c_ulong = ioc(
    IOC_READ,
    BTRFS_IOCTL_MAGIC,
    60,
    size_of::<GetSubvolumeInfo>(),
);
const IOC_FS_INFO: std::ffi::c_ulong =
    ioc(IOC_READ, BTRFS_IOCTL_MAGIC, 31, size_of::<FsInfoArgs>());
const ROOT_ITEM_FLAGS_OFFSET: usize = offset_of!(RootItemFlagsPrefix, flags);
const INODE_ITEM_MODE_OFFSET: usize = offset_of!(BtrfsInodeItemDisk, mode);

#[derive(Clone, Debug)]
pub struct RootRef {
    pub parent_tree_id: u64,
    pub tree_id: u64,
    pub parent_inode: u64,
    pub name: OsString,
}

#[derive(Clone, Debug)]
pub struct Subvolume {
    pub tree_id: u64,
    pub read_only: bool,
    pub prefix: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub tree_id: u64,
    pub inode: u64,
    pub parent_inode: u64,
    pub name: OsString,
    pub path: Option<PathBuf>,
}

pub trait EntrySink {
    fn set_scan_auxiliary_bytes(&mut self, bytes: usize) -> io::Result<()>;
    fn add_entry(
        &mut self,
        tree_id: u64,
        inode: u64,
        parent_inode: u64,
        name: &[u8],
        is_directory: bool,
    ) -> io::Result<()>;
}

pub fn scan_entries_into<S: EntrySink>(
    mount_fd: RawFd,
    subvolumes: &[Subvolume],
    scan_directory_types: bool,
    sink: &mut S,
) -> io::Result<()> {
    for subvolume in subvolumes {
        let mut directory_inodes = Vec::new();
        if scan_directory_types {
            scan_tree(
                mount_fd,
                subvolume.tree_id,
                INODE_ITEM_KEY,
                0,
                u64::MAX,
                |header, data| {
                    let mode_end = INODE_ITEM_MODE_OFFSET + size_of::<u32>();
                    if data.len() < mode_end {
                        return Err(invalid_data("truncated Btrfs inode item"));
                    }
                    let mode = u32::from_le_bytes(
                        data[INODE_ITEM_MODE_OFFSET..mode_end]
                            .try_into()
                            .expect("validated inode mode"),
                    );
                    if mode & 0o170000 == 0o040000 {
                        directory_inodes.try_reserve(1).map_err(|error| {
                            io::Error::other(format!(
                                "directory metadata allocation failed: {error}"
                            ))
                        })?;
                        directory_inodes.push(header.objectid);
                        sink.set_scan_auxiliary_bytes(
                            directory_inodes.capacity().saturating_mul(size_of::<u64>()),
                        )?;
                    }
                    Ok(())
                },
            )?;
        }
        scan_tree(
            mount_fd,
            subvolume.tree_id,
            INODE_REF_KEY,
            0,
            u64::MAX,
            |header, data| {
                visit_inode_refs(header, data, |inode, parent, name| {
                    sink.add_entry(
                        subvolume.tree_id,
                        inode,
                        parent,
                        name,
                        directory_inodes.binary_search(&inode).is_ok(),
                    )
                })
            },
        )?;
        sink.set_scan_auxiliary_bytes(0)?;
    }
    Ok(())
}

pub fn mounted_tree_id(mount_fd: RawFd) -> io::Result<u64> {
    let mut info = unsafe { std::mem::zeroed::<GetSubvolumeInfo>() };
    // SAFETY: info is the correctly laid out output structure for this ioctl.
    let result = unsafe { ioctl(mount_fd, IOC_GET_SUBVOL_INFO, &mut info) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.tree_id)
}

pub fn filesystem_id(mount_fd: RawFd) -> io::Result<[u8; 16]> {
    let mut info = unsafe { std::mem::zeroed::<FsInfoArgs>() };
    // SAFETY: info matches the fixed 1 KiB BTRFS_IOC_FS_INFO structure.
    let result = unsafe { ioctl(mount_fd, IOC_FS_INFO, &mut info) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.fsid)
}

fn scan_tree<F>(
    mount_fd: RawFd,
    tree_id: u64,
    item_type: u32,
    min_objectid: u64,
    max_objectid: u64,
    mut callback: F,
) -> io::Result<()>
where
    F: FnMut(&SearchHeader, &[u8]) -> io::Result<()>,
{
    let allocation_size = size_of::<SearchArgsV2>() + SEARCH_BUFFER_SIZE;
    let word_count = allocation_size.div_ceil(size_of::<u64>());
    let mut storage = vec![0_u64; word_count];
    let args_ptr = storage.as_mut_ptr().cast::<SearchArgsV2>();

    let mut cursor_objectid = min_objectid;
    let mut cursor_type = item_type;
    let mut cursor_offset = 0_u64;
    loop {
        if signals::requested() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "interrupted during Btrfs metadata scan",
            ));
        }

        let args = SearchArgsV2 {
            key: SearchKey {
                tree_id,
                min_objectid: cursor_objectid,
                max_objectid,
                min_offset: cursor_offset,
                max_offset: u64::MAX,
                min_transid: 0,
                max_transid: u64::MAX,
                min_type: cursor_type,
                max_type: item_type,
                nr_items: u32::MAX,
                ..SearchKey::default()
            },
            buffer_size: SEARCH_BUFFER_SIZE as u64,
        };
        // SAFETY: storage is suitably aligned and large enough for the fixed
        // ioctl header followed by the 64 KiB flexible result buffer.
        unsafe {
            ptr::write(args_ptr, args);
            let result = ioctl(mount_fd, IOC_TREE_SEARCH_V2, args_ptr);
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(EOVERFLOW) {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("Btrfs search item exceeds the {SEARCH_BUFFER_SIZE}-byte buffer"),
                    ));
                }
                return Err(error);
            }
        }

        // SAFETY: the ioctl has completed and initialized the key output.
        let result_key = unsafe { ptr::read(ptr::addr_of!((*args_ptr).key)) };
        if result_key.nr_items == 0 {
            return Ok(());
        }
        if result_key.nr_items as usize > SEARCH_BUFFER_SIZE / size_of::<SearchHeader>() {
            return Err(invalid_data("Btrfs returned an invalid item count"));
        }

        // SAFETY: the flexible array starts directly after SearchArgsV2 and
        // remains within the storage allocation.
        let buffer = unsafe {
            std::slice::from_raw_parts(
                storage.as_ptr().cast::<u8>().add(size_of::<SearchArgsV2>()),
                SEARCH_BUFFER_SIZE,
            )
        };
        let mut position = 0_usize;
        let mut last_header = None;
        for _ in 0..result_key.nr_items {
            let header_end = position
                .checked_add(size_of::<SearchHeader>())
                .filter(|end| *end <= buffer.len())
                .ok_or_else(|| invalid_data("truncated Btrfs search header"))?;
            // SAFETY: the bounds above ensure a complete header is available;
            // read_unaligned handles the kernel buffer's byte alignment.
            let header: SearchHeader =
                unsafe { ptr::read_unaligned(buffer[position..header_end].as_ptr().cast()) };
            position = header_end;
            let data_end = position
                .checked_add(header.len as usize)
                .filter(|end| *end <= buffer.len())
                .ok_or_else(|| invalid_data("truncated Btrfs search item"))?;
            if header.objectid < min_objectid || header.objectid > max_objectid {
                return Err(invalid_data("Btrfs returned an out-of-range key"));
            }
            if header.item_type == item_type {
                callback(&header, &buffer[position..data_end])?;
            }
            position = data_end;
            last_header = Some(header);
        }
        let last = last_header.ok_or_else(|| invalid_data("Btrfs search made no progress"))?;

        if last.item_type > item_type {
            if last.objectid == max_objectid {
                return Ok(());
            }
            cursor_objectid = last.objectid + 1;
            cursor_type = item_type;
            cursor_offset = 0;
        } else if last.offset == u64::MAX {
            if last.item_type < item_type {
                cursor_objectid = last.objectid;
                cursor_type = last.item_type + 1;
                cursor_offset = 0;
            } else if last.objectid == max_objectid {
                return Ok(());
            } else {
                cursor_objectid = last.objectid + 1;
                cursor_type = item_type;
                cursor_offset = 0;
            }
        } else {
            cursor_objectid = last.objectid;
            cursor_type = last.item_type;
            cursor_offset = last.offset + 1;
        }
    }
}

pub fn discover_subvolumes(
    mount_fd: RawFd,
    mounted_tree_id: u64,
    mount_path: &Path,
    include_snapshots: bool,
) -> io::Result<(Vec<RootRef>, Vec<Subvolume>)> {
    let mut root_refs = Vec::new();
    scan_tree(
        mount_fd,
        ROOT_TREE_ID,
        ROOT_REF_KEY,
        0,
        u64::MAX,
        |header, data| {
            if data.len() < size_of::<RootRefDisk>() {
                return Err(invalid_data("truncated Btrfs root reference"));
            }
            // SAFETY: the preceding length check ensures the packed header is
            // present. read_unaligned is required for this disk structure.
            let disk = unsafe { ptr::read_unaligned(data.as_ptr().cast::<RootRefDisk>()) };
            let name_len = u16::from_le(disk.name_len) as usize;
            let name_end = size_of::<RootRefDisk>()
                .checked_add(name_len)
                .filter(|end| *end <= data.len())
                .ok_or_else(|| invalid_data("Btrfs root-ref name exceeds its item"))?;
            let name = &data[size_of::<RootRefDisk>()..name_end];
            validate_component(name)?;
            root_refs.push(RootRef {
                parent_tree_id: header.objectid,
                tree_id: header.offset,
                parent_inode: u64::from_le(disk.dirid),
                name: OsString::from_vec(name.to_vec()),
            });
            Ok(())
        },
    )?;

    let mut subvolumes = vec![Subvolume {
        tree_id: mounted_tree_id,
        read_only: false,
        prefix: mount_path.to_path_buf(),
    }];
    let mut resolved = HashMap::from([(mounted_tree_id, 0_usize)]);

    loop {
        let mut progress = false;
        for root_ref in &root_refs {
            if resolved.contains_key(&root_ref.tree_id) {
                continue;
            }
            let Some(parent_index) = resolved.get(&root_ref.parent_tree_id).copied() else {
                continue;
            };
            let parent_prefix = subvolumes[parent_index].prefix.clone();
            let relative_parent =
                lookup_inode_path(mount_fd, root_ref.parent_tree_id, root_ref.parent_inode)?;
            let mut prefix = parent_prefix;
            prefix.push(relative_parent);
            prefix.push(&root_ref.name);
            let index = subvolumes.len();
            subvolumes.push(Subvolume {
                tree_id: root_ref.tree_id,
                read_only: false,
                prefix,
            });
            resolved.insert(root_ref.tree_id, index);
            progress = true;
        }
        if !progress || signals::requested() {
            break;
        }
    }

    for subvolume in &mut subvolumes {
        subvolume.read_only =
            read_subvolume_flags(mount_fd, subvolume.tree_id)? & ROOT_SUBVOL_RDONLY != 0;
    }
    if !include_snapshots {
        subvolumes.retain(|subvolume| !subvolume.read_only);
    }
    if signals::requested() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "interrupted during subvolume discovery",
        ));
    }
    Ok((root_refs, subvolumes))
}

fn read_subvolume_flags(mount_fd: RawFd, tree_id: u64) -> io::Result<u64> {
    let mut latest = None;
    scan_tree(
        mount_fd,
        ROOT_TREE_ID,
        ROOT_ITEM_KEY,
        tree_id,
        tree_id,
        |header, data| {
            let end = ROOT_ITEM_FLAGS_OFFSET + size_of::<u64>();
            if data.len() < end {
                return Err(invalid_data("truncated Btrfs root item"));
            }
            let flags = u64::from_le_bytes(
                data[ROOT_ITEM_FLAGS_OFFSET..end]
                    .try_into()
                    .expect("validated root-item flags"),
            );
            if latest.is_none_or(|(offset, _)| header.offset >= offset) {
                latest = Some((header.offset, flags));
            }
            Ok(())
        },
    )?;
    latest
        .map(|(_, flags)| flags)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Btrfs root item not found"))
}

fn lookup_inode_path(mount_fd: RawFd, tree_id: u64, inode: u64) -> io::Result<PathBuf> {
    let mut args = InodeLookupArgs {
        tree_id,
        object_id: inode,
        name: [0; 4080],
    };
    // SAFETY: args matches the BTRFS_IOC_INO_LOOKUP ABI.
    let result = unsafe { ioctl(mount_fd, IOC_INO_LOOKUP, &mut args) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes = args.name.iter().map(|byte| *byte as u8).collect::<Vec<_>>();
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| invalid_data("Btrfs inode lookup returned an unterminated path"))?;
    Ok(PathBuf::from(OsString::from_vec(bytes[..end].to_vec())))
}

pub fn scan_entries(mount_fd: RawFd, subvolumes: &[Subvolume]) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for subvolume in subvolumes {
        scan_tree(
            mount_fd,
            subvolume.tree_id,
            INODE_REF_KEY,
            0,
            u64::MAX,
            |header, data| append_inode_refs(&mut entries, subvolume.tree_id, header, data),
        )?;
    }
    Ok(entries)
}

fn append_inode_refs(
    entries: &mut Vec<Entry>,
    tree_id: u64,
    header: &SearchHeader,
    data: &[u8],
) -> io::Result<()> {
    visit_inode_refs(header, data, |inode, parent_inode, name| {
        entries.push(Entry {
            tree_id,
            inode,
            parent_inode,
            name: OsString::from_vec(name.to_vec()),
            path: None,
        });
        Ok(())
    })
}

fn visit_inode_refs<F>(header: &SearchHeader, data: &[u8], mut callback: F) -> io::Result<()>
where
    F: FnMut(u64, u64, &[u8]) -> io::Result<()>,
{
    let mut position = 0_usize;
    while position < data.len() {
        let header_end = position
            .checked_add(size_of::<InodeRefDisk>())
            .filter(|end| *end <= data.len())
            .ok_or_else(|| invalid_data("truncated Btrfs inode reference"))?;
        // SAFETY: the length check ensures the complete packed header is
        // available; disk fields are decoded as little-endian.
        let inode_ref = unsafe {
            ptr::read_unaligned(data[position..header_end].as_ptr().cast::<InodeRefDisk>())
        };
        let name_len = u16::from_le(inode_ref.name_len) as usize;
        position = header_end;
        let name_end = position
            .checked_add(name_len)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| invalid_data("Btrfs inode-ref name exceeds its item"))?;
        let name = &data[position..name_end];
        position = name_end;

        if header.objectid == FS_TREE_ROOT_INODE || name == b"." || name == b".." {
            continue;
        }
        validate_component(name)?;
        callback(header.objectid, header.offset, name)?;
    }
    Ok(())
}

fn validate_component(name: &[u8]) -> io::Result<()> {
    if name.is_empty() || name.contains(&0) || name.contains(&b'/') {
        return Err(invalid_data("malformed Btrfs name"));
    }
    Ok(())
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
