//! A text log in the memory Android keeps for the last kernel's messages, in
//! the form it reads back (`/sys/fs/pstore`). It may survive a restart.

use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::memory::LOG;

const HEADER: usize = 12;
const CAPACITY: usize = 0x4_0000 - HEADER;
static LENGTH: AtomicUsize = AtomicUsize::new(0);

struct Log;
impl fmt::Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut n = LENGTH.load(Ordering::Relaxed);
        for &b in s.as_bytes().iter().take(CAPACITY - n) {
            // SAFETY: inside the log's memory, mapped before the first use.
            // Only the core that runs the main program writes.
            unsafe { ((LOG + HEADER + n) as *mut u8).write_volatile(b) };
            n += 1;
        }
        LENGTH.store(n, Ordering::Relaxed);
        for (i, word) in [0x4347_4244, 0, n as u32].into_iter().enumerate() {
            // SAFETY: the header, as above.
            unsafe { ((LOG + 4 * i) as *mut u32).write_volatile(word) };
        }
        Ok(())
    }
}

pub fn write(args: fmt::Arguments<'_>) {
    let _ = fmt::write(&mut Log, args);
}

/// What the log holds so far.
pub fn read() -> alloc::vec::Vec<u8> {
    (0..LENGTH.load(Ordering::Relaxed))
        // SAFETY: the part of the log's memory that has been written.
        .map(|n| unsafe { ((LOG + HEADER + n) as *const u8).read_volatile() })
        .collect()
}

macro_rules! log {
    ($($t:tt)*) => { $crate::log::write(format_args!("{}\n", format_args!($($t)*))) };
}
pub(crate) use log;
