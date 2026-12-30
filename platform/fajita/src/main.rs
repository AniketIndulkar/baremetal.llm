//! The first thing to run on a OnePlus 6T instead of Android: it writes what it
//! finds on the screen, counts down and restarts the phone.
//!
//! It runs from RAM (`fastboot boot`) and has no storage code at all. The only
//! writes outside its own memory are the splash picture and the watchdog.
#![no_std]
#![no_main]

extern crate alloc;

mod adsp;
mod board;
mod button;
mod clock;
mod codec;
mod cores;
mod fastboot;
mod hw;
mod log;
mod memory;
mod model;
mod record;
mod screen;
mod slim;
mod speed;
mod stage2;
mod usb;
mod voice;

use core::cell::UnsafeCell;
use core::fmt::Arguments;
use hw::sysreg;
use platform_qemu_virt::fdt;
use screen::*;

core::arch::global_asm!(include_str!("entry.S"));

/// Empty until the second stage finds the free memory; the first stage never
/// allocates.
#[global_allocator]
static HEAP: platform_qemu_virt::heap::HeapAllocator = platform_qemu_virt::heap::HeapAllocator;

const HOLD_SECONDS: u64 = 60;
const CRASH_SECONDS: u64 = 30;

/// Kryo 385 (gold 0x802, silver 0x803): the SDM845. On any other chip the
/// addresses here would mean something else, so nothing may be written.
fn is_sdm845(midr: u64) -> bool {
    midr >> 24 & 0xff == 0x51 && matches!(midr >> 4 & 0xfff, 0x802 | 0x803)
}

/// Lines of text down the screen.
struct Page(usize);
impl Page {
    fn line(&mut self, colour: u32, args: Arguments<'_>) {
        text(24, self.0, 1, colour, BLACK, args);
        self.0 += 38;
    }
}

#[no_mangle]
extern "C" fn kernel_main(dtb: usize, el: u64, sctlr: u64) -> ! {
    let midr = sysreg!("midr_el1");
    if !is_sdm845(midr) {
        hw::reset();
    }

    screen::claim();
    fill(0, 0, WIDTH, HEIGHT, BLACK);
    text(
        24,
        130,
        2,
        GREEN,
        BLACK,
        format_args!("ONEPLUS 6T ON BARE METAL"),
    );
    text(
        24,
        200,
        1,
        WHITE,
        BLACK,
        format_args!("No Android, no Linux. This is our own kernel."),
    );

    let bars = [
        ("RED", 0xff_0000, WHITE),
        ("GREEN", 0x00_ff00, BLACK),
        ("BLUE", 0x00_00ff, WHITE),
        ("WHITE", 0xff_ffff, BLACK),
    ];
    for (i, (name, colour, ink)) in bars.into_iter().enumerate() {
        fill(i * 270, 270, 270, 120, colour);
        text(i * 270 + 24, 314, 1, ink, colour, format_args!("{name}"));
    }

    let mut page = Page(430);
    page.line(YELLOW, format_args!("PROCESSOR"));
    page.line(WHITE, format_args!("core id        {midr:#x}"));
    page.line(
        WHITE,
        format_args!(
            "started at     EL{el}, MMU {}",
            if sctlr & 1 == 0 {
                "off"
            } else {
                "ON (unexpected)"
            }
        ),
    );
    page.line(
        WHITE,
        format_args!("clock counter  {} Hz", hw::ticks_per_second()),
    );
    let isar = sysreg!("id_aa64isar0_el1");
    page.line(
        WHITE,
        format_args!(
            "dotprod        {}",
            if isar >> 44 & 0xf == 0 { "no" } else { "yes" }
        ),
    );
    let psci = hw::psci_version();
    page.line(
        WHITE,
        format_args!("firmware PSCI  {}.{}", psci >> 16 & 0x7fff, psci & 0xffff),
    );

    page.0 += 20;
    page.line(YELLOW, format_args!("DEVICE TREE FROM THE BOOTLOADER"));
    page.line(WHITE, format_args!("address        {dtb:#x}"));
    let plausible = (0x8000_0000..0x3_0000_0000).contains(&dtb) && dtb % 8 == 0;
    let info = if plausible {
        // SAFETY: ABL passes the device tree in x0; the address is in DRAM and
        // the parser checks the magic number and stays within the stated size.
        unsafe { fdt::parse(dtb) }.ok()
    } else {
        None
    };
    let mut hold = HOLD_SECONDS;
    let mut test = "";
    let mut second_stage = false;
    match &info {
        None => page.line(YELLOW, format_args!("not readable; carrying on without it")),
        Some(info) => {
            let model = info.model.as_ref().map_or("unknown", |m| m.as_str());
            page.line(WHITE, format_args!("model          {model}"));
            for m in &info.memory[..info.memory_count] {
                page.line(
                    WHITE,
                    format_args!("memory         {:#x} + {} MB", m.base, m.size >> 20),
                );
            }
            page.line(
                WHITE,
                format_args!("total          {} MB", info.ram_total_bytes() >> 20),
            );
            // The arguments hold the serial number: never on the screen, which
            // is meant to be photographed.
            let args = info.bootargs.as_ref().map_or("", |a| a.as_str());
            page.line(WHITE, format_args!("arguments      {} bytes", args.len()));
            for arg in args.split_ascii_whitespace() {
                if let Some(s) = arg
                    .strip_prefix("fajita.hold=")
                    .and_then(|v| v.parse().ok())
                {
                    hold = s;
                }
                second_stage |= arg == "fajita.stage=2";
                test = arg.strip_prefix("fajita.test=").unwrap_or(test);
            }
        }
    }

    page.0 += 20;
    page.line(YELLOW, format_args!("SAFETY"));
    page.line(WHITE, format_args!("arming the watchdog ..."));
    // SAFETY: the vectors are installed, so a system error now shows a report.
    unsafe { core::arch::asm!("msr daifclr, #4", "isb", options(nostack)) };
    hw::arm_watchdog();
    page.0 -= 38;
    page.line(
        GREEN,
        format_args!(
            "watchdog armed: a hang restarts the phone in {} s",
            hw::BITE_SECONDS
        ),
    );
    page.line(WHITE, format_args!("storage is never touched"));

    match test {
        "fault" => {
            // SAFETY: not safe on purpose: nothing is at this address, so the read shows the crash report.
            let _ = unsafe { (0x10_0000_0000 as *const u32).read_volatile() };
        }
        "panic" => panic!("asked for by fajita.test"),
        "hang" => {
            page.line(YELLOW, format_args!("test: hanging now, on purpose"));
            loop {
                core::hint::spin_loop();
            }
        }
        _ => {}
    }

    if let (true, Some(info)) = (second_stage, &info) {
        let arguments = info.bootargs.as_ref().map_or("", |a| a.as_str());
        stage2::run(info, arguments, hold);
    }
    let y = page.0 + 40;
    count_down(y, GREEN, hold)
}

/// Shows the seconds left and a bar, then restarts.
fn count_down(y: usize, colour: u32, seconds: u64) -> ! {
    for left in (1..=seconds).rev() {
        text(
            24,
            y,
            2,
            colour,
            BLACK,
            format_args!("Restarting in {left} s  "),
        );
        let done = (seconds - left) as usize * (WIDTH - 48) / seconds as usize;
        fill(24, y + 90, done, 24, colour);
        for _ in 0..10 {
            hw::wait_ms(100);
        }
    }
    fill(24, y + 90, WIDTH - 48, 24, colour);
    text(
        24,
        y,
        2,
        colour,
        BLACK,
        format_args!("Restarting now ...    "),
    );
    hw::reset()
}

/// The core that is showing a crash, plus one. Plain loads and stores: a crash
/// can come before the MMU is on, and then nothing else is safe.
struct Crashed(UnsafeCell<usize>);
// SAFETY: accessed with volatile single-word reads and writes. Two cores that
// crash at the same moment may both draw, which harms nothing.
unsafe impl Sync for Crashed {}
static CRASHED: Crashed = Crashed(UnsafeCell::new(0));

/// The red crash screen. A core that crashes while showing one restarts at once.
fn crash(what: Arguments<'_>, detail: &[Arguments<'_>]) -> ! {
    let me = hw::core() + 1;
    // SAFETY: see `Crashed`.
    unsafe {
        match CRASHED.0.get().read_volatile() {
            0 => CRASHED.0.get().write_volatile(me),
            first if first == me => hw::reset(),
            // Another core is showing its crash and will restart the phone.
            _ => loop {
                core::hint::spin_loop();
            },
        }
    }
    clock::rest();
    let top = 1500;
    fill(0, top, WIDTH, HEIGHT - top, BLACK);
    fill(0, top, WIDTH, 90, RED);
    text(
        24,
        top + 13,
        2,
        WHITE,
        RED,
        format_args!("CORE {} CRASHED", me - 1),
    );
    let mut page = Page(top + 110);
    page.line(YELLOW, what);
    for line in detail {
        page.line(WHITE, *line);
    }
    page.line(GREY, format_args!("Please take a photo of this."));
    let y = page.0 + 40;
    count_down(y, YELLOW, CRASH_SECONDS)
}

#[no_mangle]
extern "C" fn kernel_fault(vector: u64, esr: u64, elr: u64, far: u64, lr: u64, base: u64) -> ! {
    let kind = ["synchronous", "irq", "fiq", "system error"][vector as usize & 3];
    crash(
        format_args!("{kind} exception, class {:#x}", esr >> 26 & 0x3f),
        &[
            format_args!("vector {vector}  esr {esr:#x}"),
            format_args!(
                "at image+{:#x}  from image+{:#x}",
                elr.wrapping_sub(base),
                lr.wrapping_sub(base)
            ),
            format_args!("address {far:#x}"),
        ],
    )
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let (file, line) = info.location().map_or(("?", 0), |l| (l.file(), l.line()));
    crash(
        format_args!("panic: {}", info.message()),
        &[format_args!("{file}:{line}")],
    )
}
