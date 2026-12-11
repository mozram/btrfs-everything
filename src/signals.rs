use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::linux::{signal, SIGINT, SIGTERM};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn signal_handler(_: i32) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

pub fn install() -> io::Result<()> {
    let handler = signal_handler as *const () as usize;
    for signal_number in [SIGINT, SIGTERM] {
        // SAFETY: the handler has the required C signal-handler ABI.
        let previous = unsafe { signal(signal_number, handler) };
        if previous == usize::MAX {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn requested() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}
