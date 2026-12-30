//! The few pieces of SDM845 hardware the first boot uses.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

macro_rules! sysreg {
    ($name:literal) => {{
        let value: u64;
        // SAFETY: reads an identification or counter register.
        unsafe { core::arch::asm!(concat!("mrs {}, ", $name), out(reg) value, options(nostack)) };
        value
    }};
}
pub(crate) use sysreg;

/// The application processors' watchdog (`qcom,apss-wdt-sdm845`), counting the
/// 32 kHz sleep clock. Its registers hold 20 bits: at most 32 s.
pub const WDT: usize = 0x1798_0000;
const WDT_RST: usize = WDT + 0x04;
const WDT_EN: usize = WDT + 0x08;
const WDT_BARK: usize = WDT + 0x10;
const WDT_BITE: usize = WDT + 0x14;
pub const BITE_SECONDS: u32 = 20;

/// Loads and stores only: while the MMU is off, memory is Device memory, where
/// exclusive access (and so any atomic read-modify-write) is not guaranteed.
static ARMED: AtomicBool = AtomicBool::new(false);

fn write(register: usize, value: u32) {
    // SAFETY: called with the watchdog registers above only.
    unsafe {
        asm!("dsb sy", options(nostack));
        (register as *mut u32).write_volatile(value);
        asm!("dsb sy", options(nostack));
    }
}

/// From here on the phone resets itself if this kernel stops running.
pub fn arm_watchdog() {
    write(WDT_EN, 0);
    write(WDT_RST, 1);
    // No interrupt handler runs here, so the bark (an interrupt) comes with
    // the bite (the reset).
    write(WDT_BARK, BITE_SECONDS * 32_768);
    write(WDT_BITE, BITE_SECONDS * 32_768);
    write(WDT_EN, 1);
    write(WDT_RST, 1);
    ARMED.store(true, Ordering::Relaxed);
}

/// Tells the watchdog that this kernel still runs.
pub fn pet_watchdog() {
    crate::clock::tend();
    if ARMED.load(Ordering::Relaxed) {
        write(WDT_RST, 1);
    }
}

/// This core's number, 0 to 7 (affinity level 1 on this chip).
pub fn core() -> usize {
    (sysreg!("mpidr_el1") >> 8 & 7) as usize
}

pub fn ticks_per_second() -> u64 {
    match sysreg!("cntfrq_el0") {
        0 => 19_200_000,
        hz => hz,
    }
}

pub fn now_ms() -> u64 {
    sysreg!("cntvct_el0") / (ticks_per_second() / 1000)
}

pub fn now_us() -> u64 {
    sysreg!("cntvct_el0") * 1000 / (ticks_per_second() / 1000)
}

/// Waits while keeping the watchdog quiet.
pub fn wait_ms(ms: u64) {
    let start = sysreg!("cntvct_el0");
    let ticks = ticks_per_second() * ms / 1000;
    pet_watchdog();
    while sysreg!("cntvct_el0").wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

/// Copies out of or into uncached memory, 64 bytes at a time, and carries the CRC-32
/// on. In assembly, because this target may assume no alignment: the compiler
/// turned the same loop into single-byte loads, each a trip to the memory, and
/// 90 % of a model's loading time went there.
#[target_feature(enable = "neon,crc")]
pub fn copy(from: &[u8], to: &mut [u8], mut crc: u32) -> u32 {
    let len = from.len().min(to.len());
    let whole = len & !63;
    if whole > 0 {
        // SAFETY: `whole` bytes on either side, a multiple of 64 and not zero.
        // Both are normal memory, where these instructions need no alignment.
        unsafe {
            asm!(
                "2:",
                "ldp q0, q1, [{from}], #32",
                "ldp q2, q3, [{from}], #32",
                "stp q0, q1, [{to}], #32",
                "stp q2, q3, [{to}], #32",
                "fmov {a}, d0",
                "mov {b}, v0.d[1]",
                "crc32x {crc:w}, {crc:w}, {a}",
                "crc32x {crc:w}, {crc:w}, {b}",
                "fmov {a}, d1",
                "mov {b}, v1.d[1]",
                "crc32x {crc:w}, {crc:w}, {a}",
                "crc32x {crc:w}, {crc:w}, {b}",
                "fmov {a}, d2",
                "mov {b}, v2.d[1]",
                "crc32x {crc:w}, {crc:w}, {a}",
                "crc32x {crc:w}, {crc:w}, {b}",
                "fmov {a}, d3",
                "mov {b}, v3.d[1]",
                "crc32x {crc:w}, {crc:w}, {a}",
                "crc32x {crc:w}, {crc:w}, {b}",
                "subs {left}, {left}, #64",
                "b.ne 2b",
                from = inout(reg) from.as_ptr() => _,
                to = inout(reg) to.as_mut_ptr() => _,
                left = inout(reg) whole => _,
                crc = inout(reg) crc,
                a = out(reg) _,
                b = out(reg) _,
                out("v0") _, out("v1") _, out("v2") _, out("v3") _,
                options(nostack),
            );
        }
    }
    for (from, to) in from[whole..len].iter().zip(&mut to[whole..len]) {
        *to = *from;
        crc = core::arch::aarch64::__crc32b(crc, *from);
    }
    crc
}

fn smc(function: u32) -> i64 {
    let result: i64;
    // SAFETY: a PSCI call without arguments; the firmware follows the SMC
    // calling convention.
    unsafe {
        asm!("smc #0", inout("x0") u64::from(function) => result, in("x1") 0, in("x2") 0,
             in("x3") 0, clobber_abi("C"), options(nostack));
    }
    result
}

pub fn psci_version() -> i64 {
    smc(0x8400_0000)
}

/// Restarts the phone. If the firmware refuses, the watchdog does it.
pub fn reset() -> ! {
    crate::clock::rest();
    crate::adsp::quiesce();
    smc(0x8400_0009);
    loop {
        core::hint::spin_loop();
    }
}
