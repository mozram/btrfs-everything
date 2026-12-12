use std::ffi::{c_int, c_uint, c_ulong, c_void};

pub const O_RDONLY: c_int = 0;
pub const O_DIRECTORY: c_int = 0o200000;
pub const O_NONBLOCK: c_int = 0o4000;
pub const O_CLOEXEC: c_int = 0o2000000;

pub const FAN_CLASS_NOTIF: c_uint = 0;
pub const FAN_CLOEXEC: c_uint = 0x0000_0001;
pub const FAN_NONBLOCK: c_uint = 0x0000_0002;
pub const FAN_REPORT_DFID_NAME: c_uint = 0x0000_0c00;
pub const FAN_MARK_ADD: c_uint = 0x0000_0001;
pub const FAN_MARK_ONLYDIR: c_uint = 0x0000_0008;
pub const FAN_MARK_MOUNT: c_uint = 0x0000_0010;
pub const FAN_MARK_FILESYSTEM: c_uint = 0x0000_0100;
pub const FAN_UNLIMITED_MARKS: c_uint = 0x0000_0020;
pub const FAN_CREATE: u64 = 0x0000_0100;
pub const FAN_DELETE: u64 = 0x0000_0200;
pub const FAN_MOVED_FROM: u64 = 0x0000_0040;
pub const FAN_MOVED_TO: u64 = 0x0000_0080;
pub const FAN_Q_OVERFLOW: u64 = 0x0000_4000;
pub const FAN_RENAME: u64 = 0x1000_0000;
pub const FAN_EVENT_ON_CHILD: u64 = 0x0800_0000;
pub const FAN_EVENT_INFO_TYPE_DFID_NAME: u8 = 2;
pub const FAN_EVENT_INFO_TYPE_OLD_DFID_NAME: u8 = 10;
pub const FAN_EVENT_INFO_TYPE_NEW_DFID_NAME: u8 = 12;
pub const FANOTIFY_METADATA_VERSION: u8 = 3;
pub const FAN_NOFD: c_int = -1;

pub const POLLIN: i16 = 0x0001;
pub const POLLERR: i16 = 0x0008;
pub const POLLHUP: i16 = 0x0010;
pub const POLLNVAL: i16 = 0x0020;
pub const EAGAIN: i32 = 11;
pub const EINTR: i32 = 4;

#[repr(C)]
pub struct FileHandle {
    pub handle_bytes: u32,
    pub handle_type: c_int,
    pub f_handle: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FanotifyEventMetadata {
    pub event_len: u32,
    pub vers: u8,
    pub reserved: u8,
    pub metadata_len: u16,
    pub mask: u64,
    pub fd: c_int,
    pub pid: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FanotifyEventInfoHeader {
    pub info_type: u8,
    pub pad: u8,
    pub len: u16,
}

pub const fn ioc(direction: u32, kind: u32, number: u32, size: usize) -> c_ulong {
    ((direction << 30) | ((size as u32) << 16) | (kind << 8) | number) as c_ulong
}

pub const IOC_READ: u32 = 2;
pub const IOC_WRITE: u32 = 1;
pub const BTRFS_IOCTL_MAGIC: u32 = 0x94;

unsafe extern "C" {
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn fanotify_init(flags: c_uint, event_f_flags: c_uint) -> c_int;
    pub fn fanotify_mark(
        fd: c_int,
        flags: c_uint,
        mask: u64,
        dirfd: c_int,
        pathname: *const i8,
    ) -> c_int;
    pub fn open_by_handle_at(mount_fd: c_int, handle: *mut FileHandle, flags: c_int) -> c_int;
    pub fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
    pub fn read(fd: c_int, buffer: *mut c_void, count: usize) -> isize;
    pub fn close(fd: c_int) -> c_int;
    pub fn signal(signal_number: c_int, handler: usize) -> usize;
}

pub const SIGINT: c_int = 2;
pub const SIGTERM: c_int = 15;
pub const EOVERFLOW: i32 = 75;
