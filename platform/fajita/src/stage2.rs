//! The second stage: caches, all cores, and a language model if the
//! bootloader loaded one as the ramdisk.

use core::sync::atomic::Ordering;

use platform_qemu_virt::fdt::FdtInfo;
use platform_qemu_virt::heap;
use platform_qemu_virt::worker::{self, WorkerPool};

use crate::log::log;
use crate::model::{self, rate, Ask};
use crate::screen::*;
use crate::{cores, count_down, fastboot, hw, memory, Page};

const QUESTION: &str = "Explain in two or three sentences what an operating system does.";
/// For a model that only carries on a text, such as Stories15M.
const OPENING: &str = "Once upon a time, a little phone woke up without its system.";
const TOKENS: usize = 160;
const SECONDS: u64 = 180;

#[inline(never)]
pub fn run(info: &FdtInfo, arguments: &str, hold: u64) -> ! {
    // Instead of a model from the bootloader or the kernel: one over USB.
    let usb = arguments
        .split_ascii_whitespace()
        .any(|a| a == "fajita.usb=1");
    let shared = memory::init(info, usb);
    log!("6T stage 2");
    hw::pet_watchdog();

    fill(0, 0, WIDTH, HEIGHT, BLACK);
    text(24, 130, 2, GREEN, BLACK, format_args!("AI ON BARE METAL"));
    let mut page = Page(210);
    let free = heap::stats().free_bytes >> 20;
    page.line(WHITE, format_args!("memory  caches on, {free} MB free"));
    page.line(WHITE, format_args!("cores   starting ..."));
    page.0 -= 38;
    let (online, fast) = cores::start();
    let fast = if fast == 0 { online } else { fast };
    page.line(
        WHITE,
        format_args!(
            "cores   {} running, {} fast ones for the model",
            online.count_ones(),
            fast.count_ones()
        ),
    );
    log!("free {free} MB, cores {online:#x}, fast {fast:#x}");

    let model = info.initrd_start as usize..info.initrd_end as usize;
    // The main program moves to a fast core, and the fast cores are the pool.
    let work = || {
        worker::set_participants(fast);
        if usb {
            let reserved = &info.reserved[..info.reserved_count];
            fastboot::run(Page(page.0), shared, arguments, hold, reserved);
        }
        // The model the bootloader loaded, else the one built in.
        let (bytes, question) = if model.is_empty() {
            // SAFETY: this closure runs once.
            (unsafe { model::embedded() }, OPENING)
        } else {
            // SAFETY: the loaded ramdisk: mapped, outside the heap, and this
            // closure runs once.
            let bytes =
                unsafe { core::slice::from_raw_parts_mut(model.start as *mut u8, model.len()) };
            (bytes, QUESTION)
        };
        main_program(Page(page.0), bytes, question, arguments, hold)
    };
    let me = hw::core();
    let target = (0..cores::COUNT).find(|n| fast >> n & 1 != 0).unwrap_or(me);
    if target != me {
        worker::handoff_main(target, &work);
    }
    work();
    unreachable!()
}

fn main_program(mut page: Page, bytes: &mut [u8], question: &str, arguments: &str, hold: u64) {
    log!("main program on core {}", hw::core());
    if arguments
        .split_ascii_whitespace()
        .any(|a| a == "fajita.test=core")
    {
        use platform_api::WorkerPool as _;
        let me = hw::core();
        WorkerPool::new().run(1000, &|_| {
            while hw::core() != me {
                // SAFETY: not safe on purpose: another core reads where nothing is.
                let _ = unsafe { (0x10_0000_0000 as *const u32).read_volatile() };
            }
            hw::wait_ms(1);
        });
    }
    if bytes.is_empty() {
        page.line(YELLOW, format_args!("model   none loaded"));
        check_cores(&mut page);
        count_down(page.0 + 40, GREEN, hold);
    }
    page.line(WHITE, format_args!("model   {} MB", bytes.len() >> 20));
    let mut question = alloc::string::String::from(question);
    let (mut limit, mut seconds) = (TOKENS, SECONDS);
    for arg in arguments.split_ascii_whitespace() {
        if let Some(q) = arg.strip_prefix("fajita.ask=") {
            question = q.replace('_', " ");
        }
        if let Some(n) = arg
            .strip_prefix("fajita.tokens=")
            .and_then(|v| v.parse().ok())
        {
            limit = core::cmp::Ord::clamp(n, 1, 512);
        }
        if let Some(n) = arg
            .strip_prefix("fajita.seconds=")
            .and_then(|v| v.parse().ok())
        {
            seconds = n;
        }
    }

    let status = page.0;
    let mut flow = Flow::new(status + 160);
    flow.push(&question, YELLOW);
    flow.push("\n\n", WHITE);
    let mut step = |what: &str| {
        fill(0, status, WIDTH, 38, BLACK);
        text(24, status, 1, GREY, BLACK, format_args!("now     {what}"));
        log!("{what}");
    };
    let result = model::load(bytes, &mut step).and_then(|model| {
        let mut show = |s: &str, _| {
            flow.push(s, WHITE);
            true
        };
        let pool = WorkerPool::new();
        model.answer(
            &pool,
            Ask::Text(&question),
            limit,
            seconds,
            &mut step,
            &mut show,
        )
    });
    page.0 = status;
    fill(0, status, WIDTH, 38, BLACK);
    match result {
        Ok(a) => {
            let read = rate(a.prompt_tokens, a.read_ms);
            let write = rate(a.tokens, a.write_ms);
            page.line(
                GREEN,
                format_args!(
                    "speed   reads {}.{}, writes {}.{} tokens a second",
                    read / 10,
                    read % 10,
                    write / 10,
                    write % 10
                ),
            );
            page.line(
                GREY,
                format_args!(
                    "        loaded in {} ms, wrote {} tokens",
                    a.load_ms, a.tokens
                ),
            );
            log!(
                "DONE load {} ms, read {} tokens in {} ms, wrote {} in {} ms",
                a.load_ms,
                a.prompt_tokens,
                a.read_ms,
                a.tokens,
                a.write_ms
            );
        }
        Err(e) => {
            page.line(YELLOW, format_args!("failed  {e}"));
            log!("FAILED {e}");
        }
    }
    count_down(flow.end().min(HEIGHT - 160) + 40, GREEN, hold)
}

/// Without a model: every core of the pool adds up numbers in shared memory.
fn check_cores(page: &mut Page) {
    use core::sync::atomic::AtomicU64;
    use platform_api::WorkerPool as _;
    let sum = AtomicU64::new(0);
    WorkerPool::new().run(1000, &|i| {
        sum.fetch_add(i as u64, Ordering::Relaxed);
    });
    let ok = sum.into_inner() == 499_500;
    page.line(
        if ok { GREEN } else { YELLOW },
        format_args!(
            "check   cores {}",
            if ok {
                "share memory correctly"
            } else {
                "DISAGREE"
            }
        ),
    );
    log!("cores check {ok}");
}
