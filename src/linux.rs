use std::ffi::{c_int, c_ulong};

pub const O_RDONLY: c_int = 0;
pub const O_DIRECTORY: c_int = 0o200000;

pub const fn ioc(direction: u32, kind: u32, number: u32, size: usize) -> c_ulong {
    ((direction << 30) | ((size as u32) << 16) | (kind << 8) | number) as c_ulong
}

pub const IOC_READ: u32 = 2;
pub const IOC_WRITE: u32 = 1;
pub const BTRFS_IOCTL_MAGIC: u32 = 0x94;

unsafe extern "C" {
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn signal(signal_number: c_int, handler: usize) -> usize;
}

pub const SIGINT: c_int = 2;
pub const SIGTERM: c_int = 15;
pub const EOVERFLOW: i32 = 75;
