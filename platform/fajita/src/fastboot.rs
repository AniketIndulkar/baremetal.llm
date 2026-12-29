//! Takes a model and questions from a computer over USB, in the fastboot
//! protocol, so that the computer needs no program of ours:
//!
//! ```text
//! fastboot -s bmllm-fajita stage MODEL.gguf
//! fastboot -s bmllm-fajita oem ask "What is an operating system?"
//! fastboot -s bmllm-fajita get_staged RECORDING   (the screen since the last one)
//! fastboot -s bmllm-fajita oem clear              (an empty screen, a new recording)
//! ```
//!
//! Nothing here can write to the phone's storage: this kernel has no code for
//! that.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::Layout;

use platform_qemu_virt::heap;
use platform_qemu_virt::worker::WorkerPool;

use crate::board::{self, Numbers};
use crate::log::log;
use crate::model::{self, rate, Loaded};
use crate::record::Recording;
use crate::screen::*;
use crate::usb::{Fault, Usb, REPLY, SEND};
use crate::{clock, count_down, hw, log as kernel_log, speed, Page};

/// Nothing charges the battery here: without a command for this long, restart.
const IDLE_SECONDS: u64 = 15 * 60;
/// A computer that stops in the middle of a file.
const FILE_MS: u64 = 10_000;
/// Memory kept free beside the model, for the engine.
const RESERVE: u64 = 512 << 20;
const TOKENS: usize = 512;
const ANSWER_SECONDS: u64 = 300;

/// Memory for a model file, aligned as its tensors want.
struct File(*mut u8, Layout);
impl File {
    fn new(len: usize) -> Option<Self> {
        let layout = Layout::from_size_align(len, 64).ok().filter(|_| len > 0)?;
        // SAFETY: the size is not zero. Zeroed, as it is read as bytes.
        let start = unsafe { alloc::alloc::alloc_zeroed(layout) };
        (!start.is_null()).then_some(Self(start, layout))
    }
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: our own memory of this size, all written.
        unsafe { core::slice::from_raw_parts_mut(self.0, self.1.size()) }
    }
}
impl Drop for File {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { alloc::alloc::dealloc(self.0, self.1) };
    }
}

struct Service {
    usb: Usb,
    flow: Flow,
    recording: Recording,
    /// Whether the screen says that a computer is there; `None`: neither.
    online: Option<bool>,
    idle_ms: u64,
}

/// Shows the text between two pairs of stars in green, without the stars.
#[derive(Default)]
struct Bold {
    on: bool,
    star: bool,
}
impl Bold {
    fn push(&mut self, flow: &mut Flow, text: &str) {
        for c in text.chars() {
            let star = core::mem::take(&mut self.star);
            if c == '*' && star {
                self.on = !self.on;
                continue;
            }
            if c == '*' {
                self.star = true;
                continue;
            }
            if star {
                flow.push("*", WHITE);
            }
            let colour = if self.on { GREEN } else { WHITE };
            flow.push(c.encode_utf8(&mut [0; 4]), colour);
        }
    }
}

impl Service {
    fn reply(&mut self, kind: &str, text: &str) -> bool {
        let mut line = [0u8; REPLY];
        let len = text.len().min(REPLY - 4);
        line[..4].copy_from_slice(&kind.as_bytes()[..4]);
        line[4..4 + len].copy_from_slice(&text.as_bytes()[..len]);
        self.usb.send(&line[..4 + len])
    }

    /// A message in as many replies as it needs. `TEXT` comes out as it is,
    /// `INFO` as lines of their own.
    fn say(&mut self, kind: &str, mut text: &str) -> bool {
        while !text.is_empty() {
            let mut len = text.len().min(REPLY - 4);
            while !text.is_char_boundary(len) {
                len -= 1;
            }
            if !self.reply(kind, &text[..len]) {
                return false;
            }
            text = &text[len..];
        }
        true
    }

    fn command(&mut self) -> String {
        let start = hw::now_ms();
        loop {
            let online = self.usb.connected_to_computer();
            if self.online != Some(online) {
                self.online = Some(online);
                match online {
                    true => board::status(GREEN, format_args!("connected to a computer")),
                    false => board::status(YELLOW, format_args!("plug the phone into a computer")),
                }
            }
            if let Some(first) = self.usb.receive(512, 200, false) {
                let mut line = first.to_vec();
                // Whole packets have no end of their own: see if more follows.
                while line.len().is_multiple_of(512) && line.len() < 4096 {
                    match self.usb.receive(512, 50, false) {
                        Some(more) => line.extend_from_slice(more),
                        None => break,
                    }
                }
                return String::from_utf8_lossy(&line).into_owned();
            }
            if hw::now_ms() - start > self.idle_ms {
                log!("no command for {} s", self.idle_ms / 1000);
                self.usb.stop();
                count_down(self.flow.end().min(HEIGHT - 160) + 40, GREEN, 5);
            }
        }
    }

    /// Follows the computer's commands until it wants to send a file, and
    /// returns the length of that.
    fn commands(&mut self, model: Option<&Loaded<'_>>) -> usize {
        loop {
            let command = self.command();
            let command = command.trim_end_matches(['\0', '\n']);
            if let Some(size) = command.strip_prefix("download:") {
                match usize::from_str_radix(size, 16) {
                    Ok(size) => return size,
                    Err(_) => self.reply("FAIL", "bad length"),
                };
            } else if let Some(name) = command.strip_prefix("getvar:") {
                let value = match name {
                    "version" => "0.4",
                    "product" => "OnePlus 6T on bare metal",
                    "serialno" => "bmllm-fajita",
                    "max-download-size" => &format!("{:#x}", most()),
                    _ => {
                        self.reply("FAIL", "unknown variable");
                        continue;
                    }
                };
                self.reply("OKAY", value);
            } else if let Some(question) = command.strip_prefix("oem ask ") {
                match model {
                    Some(model) => self.ask(model, question.trim()),
                    None => {
                        self.reply("FAIL", "no model yet: fastboot stage MODEL.gguf");
                    }
                }
            } else if command == "oem log" {
                let log = kernel_log::read();
                let log = String::from_utf8_lossy(&log);
                if log.lines().all(|line| self.say("INFO", line)) {
                    self.reply("OKAY", "");
                }
            } else if command == "oem speed" {
                speed::report(&mut |line| {
                    log!("{line}");
                    self.say("INFO", line);
                });
                self.reply("OKAY", "");
            } else if let Some(step) = command.strip_prefix("oem step ") {
                self.step(step.trim());
            } else if command == "oem clear" {
                self.clear();
                self.reply("OKAY", "");
            } else if command == "upload" {
                self.upload();
            } else if command == "reboot" {
                log!("restart asked for over USB");
                self.reply("OKAY", "");
                hw::wait_ms(200);
                self.usb.stop();
                hw::reset();
            } else {
                self.reply(
                    "FAIL",
                    "only: stage, get_staged, oem ask, oem clear, oem log, oem speed, oem step, reboot",
                );
            }
        }
    }

    fn ask(&mut self, model: &Loaded<'_>, question: &str) {
        log!("question of {} bytes", question.len());
        // Like a chat: below what was said before.
        if !self.flow.is_empty() {
            self.flow.push("\n\n", WHITE);
        }
        self.flow.push(question, YELLOW);
        self.flow.push("\n", WHITE);
        board::numbers(&Numbers::default());
        board::status(WHITE, format_args!("reading the question"));
        self.recording.go_on();
        let work = clock::Work::begin();
        let start = hw::now_ms();
        let (mut numbers, mut bold) = (Numbers::default(), Bold::default());
        let mut shown = 0;
        let result = model.answer(
            &WorkerPool::new(),
            question,
            TOKENS,
            ANSWER_SECONDS,
            &mut |what| log!("{what}"),
            &mut |s, progress| {
                let now = hw::now_ms();
                if numbers.first_ms.is_none() {
                    numbers.first_ms = Some(now - start);
                    board::status(WHITE, format_args!("writing"));
                }
                bold.push(&mut self.flow, s);
                numbers.tokens = progress.tokens;
                numbers.write_ms = progress.write_ms;
                numbers.total_ms = now - start;
                // The numbers would be a blur if they changed with every word.
                if now - shown > 250 {
                    shown = now;
                    board::machine(clock::mhz());
                    board::numbers(&numbers);
                }
                self.recording.frame(false);
                self.say("TEXT", s)
            },
        );
        drop(work);
        self.online = None;
        match result {
            Ok(a) => {
                let (read, write) = (rate(a.prompt_tokens, a.read_ms), rate(a.tokens, a.write_ms));
                let speed = format!(
                    "reads {}.{}, writes {}.{} tokens a second",
                    read / 10,
                    read % 10,
                    write / 10,
                    write % 10
                );
                log!("DONE wrote {} tokens, {speed}", a.tokens);
                numbers.tokens = a.tokens;
                numbers.write_ms = a.write_ms;
                numbers.total_ms = hw::now_ms() - start;
                board::numbers(&numbers);
                board::status(GREEN, format_args!("done: {speed}"));
                self.online = Some(true);
                self.recording.frame(true);
                if self.say("TEXT", "\n") && self.say("INFO", &speed) {
                    self.reply("OKAY", "");
                }
            }
            Err(e) => {
                log!("FAILED {e}");
                self.reply("FAIL", &e);
            }
        }
    }

    /// Sets how high the clock may go while a model works, and tries it for a
    /// second.
    fn step(&mut self, step: &str) {
        let last = clock::last_step();
        let Some(step) = step.parse().ok().filter(|s| *s <= last) else {
            self.reply("FAIL", &format!("a step from 0 to {last}"));
            return;
        };
        clock::allow(step);
        let work = clock::Work::begin();
        for _ in 0..100 {
            hw::wait_ms(10);
        }
        let (asked, real) = (clock::mhz(), speed::core_mhz());
        drop(work);
        let said = format!("step {step}: asked for {asked} MHz, runs at {real} MHz");
        log!("{said}");
        if self.say("INFO", &said) {
            self.reply("OKAY", "");
        }
    }

    /// Forgets the questions and answers on the screen and in the recording.
    fn clear(&mut self) {
        fill(0, board::TALK, WIDTH, HEIGHT - board::TALK, BLACK);
        self.flow = Flow::sized(board::TALK, 2);
        board::numbers(&Numbers::default());
        self.recording = Recording::default();
    }

    /// Sends the recording of the questions since the last time.
    fn upload(&mut self) {
        let Some((size, pieces)) = self.recording.file() else {
            self.usb
                .send(b"FAILnothing recorded yet: ask something first");
            return;
        };
        log!("recording of {size} bytes");
        let mut sent = self.usb.send(format!("DATA{size:08x}").as_bytes());
        // One stream of full pieces: a short packet in the middle would end
        // the computer's reading.
        let mut piece = Vec::with_capacity(SEND);
        for mut part in pieces {
            while sent && !part.is_empty() {
                let (now, later) = part.split_at(part.len().min(SEND - piece.len()));
                piece.extend_from_slice(now);
                part = later;
                if piece.len() == SEND {
                    sent = self.usb.send(&piece);
                    piece.clear();
                }
            }
        }
        sent = sent && (piece.is_empty() || self.usb.send(&piece));
        if sent {
            self.usb.send(b"OKAY");
            self.recording.fetched = true;
        }
    }

    /// Fills `to` with the file the computer sends. Returns its CRC-32.
    fn file(&mut self, to: &mut [u8]) -> Option<u32> {
        let (size, start) = (to.len(), hw::now_ms());
        let (mut crc, mut at, mut shown) = (!0, 0, 0);
        let (mut parts, mut copy_us) = (0, 0);
        while at < size {
            let part = self.usb.receive(size - at, FILE_MS, true)?;
            let part = &part[..part.len().min(size - at)];
            let before = hw::now_us();
            // SAFETY: every ARMv8.1 core has both features, and so the SDM845.
            crc = unsafe { hw::copy(part, &mut to[at..], crc) };
            copy_us += hw::now_us() - before;
            parts += 1;
            at += part.len();
            if at >> 24 != shown || at == size {
                shown = at >> 24;
                let ms = (hw::now_ms() - start).max(1);
                board::status(
                    WHITE,
                    format_args!(
                        "receiving a model, {} of {} MB, {} MB/s",
                        at / 1_000_000,
                        size / 1_000_000,
                        at as u64 / 1000 / ms
                    ),
                );
                board::bar(at, size);
            }
        }
        log!(
            "received {size} bytes in {} ms: {parts} parts, {} ms on the wire, {} ms copying",
            hw::now_ms() - start,
            self.usb.take_wire_us() / 1000,
            copy_us / 1000
        );
        Some(!crc)
    }
}

/// The largest file there is room for. The protocol's lengths have 32 bits.
fn most() -> u64 {
    (heap::stats().largest_free_block.saturating_sub(RESERVE) & !511).min(0xffff_fe00)
}

pub fn run(mut page: Page, shared: usize, arguments: &str, hold: u64) -> ! {
    let line = page.0;
    let mut step = |what: &str| {
        log!("{what}");
        fill(0, line, WIDTH, 38, BLACK);
        text(24, line, 1, GREY, BLACK, format_args!("now     {what}"));
        // Long enough to be read, or filmed, if the phone restarts here.
        hw::wait_ms(700);
    };
    let usb = match Usb::new(shared, &mut step) {
        Ok(usb) => usb,
        Err(Fault(what, value)) => {
            log!("FAILED {what} {value:#x}");
            fill(0, line, WIDTH, 38, BLACK);
            page.line(YELLOW, format_args!("failed  {what}"));
            page.line(YELLOW, format_args!("        {value:#x}"));
            page.line(GREY, format_args!("Please take a photo of this."));
            let log = kernel_log::read();
            let mut flow = Flow::new(page.0 + 200);
            flow.push(&String::from_utf8_lossy(&log), GREY);
            count_down(page.0 + 40, YELLOW, hold)
        }
    };
    let idle = arguments
        .split_ascii_whitespace()
        .filter_map(|a| a.strip_prefix("fajita.idle="))
        .find_map(|v| v.parse().ok())
        .unwrap_or(IDLE_SECONDS);
    shadow();
    board::draw();
    let mut service = Service {
        usb,
        flow: Flow::sized(board::TALK, 2),
        recording: Recording::default(),
        online: None,
        idle_ms: idle * 1000,
    };
    let mut size = service.commands(None);
    loop {
        size = service.serve(size);
    }
}

impl Service {
    /// Receives a model of `size` bytes and answers with it, until the next
    /// one comes: returns that one's length.
    fn serve(&mut self, size: usize) -> usize {
        log!("model of {size} bytes");
        let fits = size as u64 <= most();
        let Some(mut file) = fits.then_some(size).and_then(File::new) else {
            self.reply("FAIL", "no room for a file of this length");
            return self.commands(None);
        };
        board::model(None);
        self.reply("DATA", &format!("{size:08x}"));
        let Some(crc) = self.file(file.bytes()) else {
            log!("the file broke off");
            return self.commands(None);
        };
        self.say("INFO", &format!("crc32 {crc:08x}"));
        let mut step = |what: &str| {
            log!("{what}");
            board::status(WHITE, format_args!("{what}"));
            self.say("INFO", what);
        };
        let work = clock::Work::begin();
        let loaded = model::load(file.bytes(), &mut step);
        drop(work);
        match loaded {
            Ok(model) => {
                log!("ready");
                board::model(Some(&model.about));
                board::status(GREEN, format_args!("ready: ask something"));
                self.online = Some(true);
                self.reply("OKAY", "");
                self.commands(Some(&model))
            }
            Err(e) => {
                log!("FAILED {e}");
                self.reply("FAIL", &e);
                self.commands(None)
            }
        }
    }
}
