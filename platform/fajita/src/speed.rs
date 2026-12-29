//! What decides how fast a model runs: the cores' real clock, the memory, the
//! temperature, and the chip's own tables of clock speeds. Only reads;
//! `clock.rs` changes the clock.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::asm;

use platform_api::WorkerPool as _;
use platform_qemu_virt::worker::WorkerPool;

use crate::hw::now_us;

/// The clock hardware (OSM) of the L3 cache, the small and the fast cores.
pub const FAST: usize = 0x17d4_5800;
const CLOCKS: [(&str, usize); 3] = [
    ("fast cores", FAST),
    ("small cores", 0x17d4_3000),
    ("L3 cache", 0x17d4_1000),
];
/// Temperature sensors of the cores (`tsens`, measuring part).
const SENSORS: usize = 0x0c26_3000;
/// Everything read here, for the memory map.
pub const DEVICES: [usize; 2] = [FAST, SENSORS];

const MEMORY: usize = 64 << 20;
const PARTS: usize = 64;

pub fn read(register: usize) -> u32 {
    // SAFETY: called with registers of these blocks only, mapped as Device memory.
    unsafe { (register as *const u32).read_volatile() }
}

/// Clock of this core in MHz: each addition waits for the one before, and
/// takes one cycle.
pub fn core_mhz() -> u64 {
    const ROUNDS: u64 = 1_000_000;
    let mut best = u64::MAX;
    for _ in 0..3 {
        let start = now_us();
        // SAFETY: counts in registers of its own.
        unsafe {
            asm!(
                "2:",
                "add {x}, {x}, #1", "add {x}, {x}, #1", "add {x}, {x}, #1", "add {x}, {x}, #1",
                "add {x}, {x}, #1", "add {x}, {x}, #1", "add {x}, {x}, #1", "add {x}, {x}, #1",
                "add {x}, {x}, #1", "add {x}, {x}, #1",
                "subs {n}, {n}, #1",
                "b.ne 2b",
                x = inout(reg) 0u64 => _,
                n = inout(reg) ROUNDS => _,
                options(nomem, nostack),
            );
        }
        best = best.min(now_us() - start);
    }
    ROUNDS * 10 / best.max(1)
}

fn read_all(bytes: &[u8]) {
    // SAFETY: reads whole blocks of 64 bytes inside the slice.
    unsafe {
        asm!(
            "2:",
            "ldp q0, q1, [{at}], #32",
            "ldp q2, q3, [{at}], #32",
            "subs {left}, {left}, #64",
            "b.hi 2b",
            at = inout(reg) bytes.as_ptr() => _,
            left = inout(reg) bytes.len() & !63 => _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            options(readonly, nostack),
        );
    }
}

/// MB/s that one core and all of the model's cores read, from more memory than
/// the caches hold.
fn memory_speed() -> (u64, u64) {
    let memory: Vec<u8> = alloc::vec![0; MEMORY];
    let time = |work: &dyn Fn()| {
        let start = now_us();
        work();
        MEMORY as u64 / (now_us() - start).max(1)
    };
    let one = time(&|| read_all(&memory));
    let all = time(&|| {
        WorkerPool::new().run(PARTS, &|i| {
            read_all(&memory[i * (MEMORY / PARTS)..][..MEMORY / PARTS]);
        });
    });
    (one, all)
}

/// The cores' temperatures in tenths of a degree, small ones first.
pub fn temperatures() -> [Option<i32>; 8] {
    [1, 2, 3, 4, 7, 8, 9, 10].map(|sensor| {
        let start = now_us();
        loop {
            let status = read(SENSORS + 0xa0 + 4 * sensor);
            if status >> 21 & 1 != 0 {
                return Some((status << 20) as i32 >> 20);
            }
            // Not valid for a moment while the sensor writes a new value.
            if now_us() - start > 50 {
                return None;
            }
        }
    })
}

/// A row of a clock's table of steps.
pub fn row(clock: usize, step: usize) -> u32 {
    read(clock + 0x110 + 32 * step)
}

pub fn row_mhz(row: u32) -> u32 {
    if row >> 30 == 0 {
        300
    } else {
        (row & 0xff) * 192 / 10
    }
}

/// Reports line by line, so that the last line tells what was read if the
/// phone restarts.
pub fn report(say: &mut dyn FnMut(&str)) {
    say(&format!("this core runs at {} MHz", core_mhz()));
    let (one, all) = memory_speed();
    say(&format!(
        "memory: one core reads {one} MB/s, all together {all} MB/s"
    ));
    say("temperatures next");
    let mut line = String::from("cores:");
    for t in temperatures() {
        line += &match t {
            Some(t) => format!(" {}.{}", t / 10, (t % 10).abs()),
            None => String::from(" ?"),
        };
    }
    say(&(line + " degrees C"));
    for (name, base) in CLOCKS {
        say(&format!("clock of the {name} next"));
        // (The register Linux takes the present clock from, 0x704, shows
        // impossible values on this chip: `core_mhz` measures it instead.)
        let (on, asked) = (read(base), read(base + 0x920));
        say(&format!("{name}: on {on:#x}, step asked for {asked}"));
        let (mut line, mut last) = (String::from("  steps:"), None);
        for step in 0..40 {
            let row = row(base, step);
            if last == Some(row) {
                break;
            }
            last = Some(row);
            line += &format!(" {}", row_mhz(row));
            let cores = row >> 16 & 7;
            if cores != 4 {
                line += &format!("({cores} cores)");
            }
        }
        say(&line);
    }
}
