//! Starts the other seven cores and picks the ones the model runs on.

use core::sync::atomic::{AtomicU32, Ordering};

use platform_qemu_virt::psci::{Conduit, Psci};
use platform_qemu_virt::{uart, worker};

pub const COUNT: usize = 8;
const STACK: usize = 0x4_0000;
/// At the far end of every stack: gone if a stack ever grew too large.
const MARK: u64 = 0x6b63_6174_735f_6f6b;

extern "C" {
    fn secondary_entry();
    static mut __stacks: u8;
}

fn stack_end(core: usize) -> *mut u64 {
    // SAFETY: only an address inside the stacks' section.
    unsafe { (&raw mut __stacks).add(core * STACK).cast() }
}

/// Panics if a stack overflowed.
pub fn check_stacks() {
    for core in 0..COUNT {
        // SAFETY: the last word of that core's stack.
        let mark = unsafe { stack_end(core).read_volatile() };
        assert!(mark == MARK, "stack of core {core} overflowed");
    }
}

/// Starts every core. Returns the running ones and, of those, the fast ones
/// (Cortex-A75 class), a bit each. With the MMU on.
pub fn start() -> (u64, u64) {
    for core in 0..COUNT {
        // SAFETY: the far end of a stack; core 0's is not that deep here.
        unsafe { stack_end(core).write_volatile(MARK) };
    }
    // The pool reports a core that does not start to a serial port, which
    // this phone does not have: give it plain memory instead.
    static NO_UART: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];
    NO_UART[0].store(0, Ordering::Relaxed);
    uart::set_base(NO_UART.as_ptr() as usize);

    let psci = Psci::new(
        Conduit::Smc,
        0xc400_0003,
        0x8400_0002,
        0xc400_0005,
        0x8400_0008,
    );
    let targets: [(u64, usize); COUNT] = core::array::from_fn(|n| ((n as u64) << 8, n));
    worker::record_core_midr(0, crate::hw::sysreg!("midr_el1"));
    worker::bring_up_mapped(&psci, &targets, secondary_entry as *const () as usize);
    let online = worker::online_mask();
    let fast = (0..COUNT)
        .filter(|&n| online >> n & 1 != 0)
        .filter(|&n| worker::core_midr(n).is_some_and(|midr| midr >> 4 & 0xfff == 0x802))
        .fold(0, |mask, n| mask | 1 << n);
    (online, fast)
}
