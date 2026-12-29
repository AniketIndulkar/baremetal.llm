//! Raises the clock of the fast cores while a model works, and lowers it when
//! they get hot.
//!
//! The bootloader leaves them at the lowest step. The clock hardware (OSM) has
//! a table of steps and sets the voltage of each by itself; the only register
//! written here is the one for the wanted step, as the phone's own kernel does
//! (`clk-cpu-osm.c`). That kernel also asks for more voltage on a supply shared
//! with other parts, but only for the L3 cache and the small cores, so those
//! stay as they are.
//!
//! `tend` runs wherever the watchdog is fed: a kernel that stops looking at the
//! temperature is restarted.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::hw::{self, now_ms};
use crate::log::log;
use crate::speed;

/// Tenths of a degree. (Android stops cores at 110 degrees.)
const RISE_BELOW: i32 = 700;
const LOWER_FROM: i32 = 750;
const STOP_FROM: i32 = 850;
const REST_UNTIL: i32 = 600;
/// Between two looks at the temperature, and so between two steps.
const PACE_MS: u64 = 10;

const OSM: usize = speed::FAST;
const ENABLE: usize = OSM;
/// Bit 0: every core has a wanted step of its own.
const CORE_CONTROL: usize = OSM + 0xbc;
const WANTED: usize = OSM + 0x920;

/// The highest step a model may use. Measured with Qwen3.5 2B: 9.1 tokens/s at
/// 1920 MHz (this step) and 63 degrees, 9.2 at 2169 MHz and 69 degrees, and
/// less above that.
static CEILING: AtomicUsize = AtomicUsize::new(13);
static WORKING: AtomicBool = AtomicBool::new(false);
/// The core that looks after the clock.
static HOME: AtomicUsize = AtomicUsize::new(0);
static STEP: AtomicUsize = AtomicUsize::new(0);
static LAST: AtomicU64 = AtomicU64::new(0);
/// It got too hot, or a sensor said nothing: the lowest step until it is cool.
static RESTING: AtomicBool = AtomicBool::new(false);
static HOTTEST: AtomicI32 = AtomicI32::new(i32::MIN);
static HIGHEST: AtomicUsize = AtomicUsize::new(0);
static LOWERED: AtomicUsize = AtomicUsize::new(0);

fn set(step: usize) {
    let cores = if speed::read(CORE_CONTROL) & 1 != 0 {
        4
    } else {
        1
    };
    for core in 0..cores {
        // SAFETY: the register for the wanted step, mapped as Device memory; the
        // step is one of the table's (`last_step`).
        unsafe { ((WANTED + 4 * core) as *mut u32).write_volatile(step as u32) };
    }
    // Reading makes sure that the write arrived.
    speed::read(ENABLE);
    STEP.store(step, Relaxed);
}

/// The highest step that all four cores may use at once.
pub fn last_step() -> usize {
    let row = |step| {
        let row = speed::row(OSM, step);
        (speed::row_mhz(row), row >> 16 & 7)
    };
    let mut last = 0;
    while last < 39 && row(last + 1).0 > row(last).0 && row(last + 1).1 == 4 {
        last += 1;
    }
    last
}

pub fn allow(step: usize) {
    CEILING.store(step.min(last_step()), Relaxed);
}

/// The clock the hardware was asked for, in MHz.
pub fn mhz() -> u32 {
    speed::row_mhz(speed::row(OSM, STEP.load(Relaxed)))
}

/// The hottest core, or `None` if any sensor has nothing to say.
fn hottest() -> Option<i32> {
    speed::temperatures()
        .into_iter()
        .try_fold(i32::MIN, |hot, t| Some(hot.max(t?)))
}

/// Raises or lowers the clock by a step, or stops the hurry at once.
pub fn tend() {
    let now = now_ms();
    if !WORKING.load(Relaxed)
        || HOME.load(Relaxed) != hw::core()
        || now - LAST.load(Relaxed) < PACE_MS
    {
        return;
    }
    LAST.store(now, Relaxed);
    let step = STEP.load(Relaxed);
    let hot = hottest();
    HOTTEST.fetch_max(hot.unwrap_or(i32::MIN), Relaxed);
    let next = match hot {
        Some(t) if t < STOP_FROM => {
            if t < REST_UNTIL && RESTING.load(Relaxed) {
                RESTING.store(false, Relaxed);
            }
            if RESTING.load(Relaxed) {
                0
            } else if t >= LOWER_FROM {
                // One step, and one more for every degree above that.
                step.saturating_sub(1 + (t - LOWER_FROM) as usize / 10)
            } else if t < RISE_BELOW && step < CEILING.load(Relaxed) {
                step + 1
            } else {
                step
            }
        }
        _ => {
            if !RESTING.load(Relaxed) {
                RESTING.store(true, Relaxed);
                match hot {
                    Some(t) => log!("clock: too hot, {} degrees C: lowest step", t / 10),
                    None => log!("clock: a temperature sensor is silent: lowest step"),
                }
            }
            0
        }
    };
    if next < step {
        LOWERED.fetch_add(1, Relaxed);
    }
    if next != step {
        set(next);
        HIGHEST.fetch_max(next, Relaxed);
    }
}

/// While this lives, the cores hurry.
pub struct Work(());

impl Work {
    pub fn begin() -> Self {
        allow(CEILING.load(Relaxed));
        HOME.store(hw::core(), Relaxed);
        HOTTEST.store(i32::MIN, Relaxed);
        HIGHEST.store(0, Relaxed);
        LOWERED.store(0, Relaxed);
        set(0);
        WORKING.store(true, Relaxed);
        Self(())
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let hot = HOTTEST.load(Relaxed).max(0);
        log!(
            "clock: up to {} MHz, hottest core {}.{} degrees C, lowered {} times",
            speed::row_mhz(speed::row(OSM, HIGHEST.load(Relaxed))),
            hot / 10,
            hot % 10,
            LOWERED.load(Relaxed)
        );
        rest();
    }
}

/// Back to the lowest step. Also for a crash: loads and stores only, and no
/// clock register unless `Work` used them before.
pub fn rest() {
    if WORKING.load(Relaxed) {
        WORKING.store(false, Relaxed);
        set(0);
    }
}
