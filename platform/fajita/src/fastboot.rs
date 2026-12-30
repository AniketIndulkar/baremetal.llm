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

use platform_qemu_virt::fdt::MemoryRegion;
use platform_qemu_virt::heap;
use platform_qemu_virt::worker::WorkerPool;

use crate::adsp;
use crate::board::{self, Numbers};
use crate::button::{Button, Event};
use crate::log::log;
use crate::model::{self, rate, Ask, Ears, Loaded};
use crate::record::Recording;
use crate::screen::*;
use crate::usb::{Fault, Usb, REPLY, SEND};
use crate::voice::{self, Voice};
use crate::{clock, count_down, hw, log as kernel_log, speed, Page};

/// Nothing charges the battery here: without a command for this long, restart.
const IDLE_SECONDS: u64 = 15 * 60;
/// A computer that stops in the middle of a file.
const FILE_MS: u64 = 10_000;
/// Memory kept free beside the model, for the engine.
const RESERVE: u64 = 512 << 20;
/// What the screen says when the phone can be spoken to.
const SPEAK: &str = "hold VOLUME UP and speak";
const TOKENS: usize = 512;
const ANSWER_SECONDS: u64 = 300;
/// A smaller file is taken beside the model that is there: it may be the part
/// that lets it hear, or the sound processor's firmware.
const BESIDE: usize = 512 << 20;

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

/// What comes next, once a model is done.
enum Next {
    /// A computer wants to send a file of this length.
    Wanted(usize),
    /// It has sent one.
    Got(File),
}

/// What somebody asks of us.
enum Input {
    Command(String),
    /// Spoken, while the button was held: it is in `heard`.
    Spoken,
}

/// The model that is there, and what lets it hear.
#[derive(Clone, Copy, Default)]
struct Mind<'m> {
    model: Option<&'m Loaded<'m>>,
    ears: Option<&'m Ears<'m>>,
}

struct Service<'a> {
    usb: Usb,
    /// What the boot device tree reserves.
    reserved: &'a [MemoryRegion],
    voice: Option<Voice>,
    /// What the microphone heard last, until a computer has it.
    heard: Vec<i16>,
    button: Button,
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
    fn push(&mut self, flow: &mut Flow, text: &str, usual: u32) {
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
                flow.push("*", usual);
            }
            let colour = if self.on { GREEN } else { usual };
            flow.push(c.encode_utf8(&mut [0; 4]), colour);
        }
    }
}

impl Service<'_> {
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

    /// Waits for a command, or for somebody to speak if `hears`.
    fn input(&mut self, hears: bool) -> Input {
        let mut start = hw::now_ms();
        if hears {
            self.heard.clear();
        }
        let mut speaking = false;
        loop {
            let event = self.button.poll();
            if event.is_some() {
                start = hw::now_ms();
            }
            match (&mut self.voice, event) {
                (Some(voice), event) if hears && voice.hears() => match event {
                    Some(Event::Held(ms)) => {
                        if ms == 0 {
                            voice.discard();
                            self.heard.clear();
                            speaking = true;
                        }
                        self.online = None;
                        if speaking && !voice::full(&self.heard) {
                            let loudest = voice.read(&mut self.heard);
                            board::listening(ms, loudest.unwrap_or(0));
                        }
                    }
                    Some(Event::Released) if speaking => {
                        if voice::enough(&self.heard) {
                            return Input::Spoken;
                        }
                        speaking = false;
                        self.heard.clear();
                    }
                    // Between two looks at the button.
                    _ if speaking => {}
                    _ => voice.discard(),
                },
                (voice, event) => {
                    if let Some(voice) = voice {
                        voice.discard();
                    }
                    if let Some(event) = event {
                        board::button(event);
                    }
                }
            }
            if speaking {
                continue;
            }
            let online = self.usb.connected_to_computer();
            if self.online != Some(online) {
                self.online = Some(online);
                match online {
                    _ if hears => board::status(GREEN, format_args!("{SPEAK}")),
                    true => board::status(GREEN, format_args!("connected to a computer")),
                    false => board::status(YELLOW, format_args!("plug the phone into a computer")),
                }
            }
            if let Some(first) = self.usb.receive(512, 10, false) {
                let mut line = first.to_vec();
                // Whole packets have no end of their own: see if more follows.
                while line.len().is_multiple_of(512) && line.len() < 4096 {
                    match self.usb.receive(512, 50, false) {
                        Some(more) => line.extend_from_slice(more),
                        None => break,
                    }
                }
                return Input::Command(String::from_utf8_lossy(&line).into_owned());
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
    fn commands(&mut self, mind: Mind<'_>) -> usize {
        loop {
            let hears = mind.ears.is_some() && self.voice.as_ref().is_some_and(Voice::hears);
            let command = match self.input(hears) {
                Input::Command(command) => command,
                Input::Spoken => {
                    if let Err(why) = self.spoken(mind, false) {
                        log!("FAILED {why}");
                        board::status(YELLOW, format_args!("{why}"));
                    }
                    continue;
                }
            };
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
                match mind.model {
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
            } else if let Some(how) = command.strip_prefix("oem listen") {
                self.listen(how);
            } else if let Some(seconds) = command.strip_prefix("oem hear") {
                self.hear(mind, seconds.trim().parse().unwrap_or(5));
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
                    "only: stage, get_staged, oem ask, oem clear, oem log, oem speed, oem step, oem listen, oem hear, reboot",
                );
            }
        }
    }

    /// Like a chat: below what was said before.
    fn next_question(&mut self) {
        self.button.forget();
        if !self.flow.is_empty() {
            self.flow.push("\n\n", WHITE);
        }
        board::numbers(&Numbers::default());
        self.recording.go_on();
    }

    fn ask(&mut self, model: &Loaded<'_>, question: &str) {
        log!("question of {} bytes", question.len());
        self.next_question();
        self.flow.push(question, YELLOW);
        self.flow.push("\n", WHITE);
        let work = clock::Work::begin();
        let start = hw::now_ms();
        let answered = self.write(model, Ask::Text(question), WHITE, start, true);
        drop(work);
        self.end(answered.map(|(_, speed)| speed));
    }

    /// Tells the computer how a question ended.
    fn end(&mut self, result: Result<String, String>) {
        match result {
            Ok(speed) => {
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

    /// Writes down what was heard, then answers that. `start`: when whoever
    /// spoke was done.
    fn spoken(&mut self, mind: Mind<'_>, told: bool) -> Result<String, String> {
        let (Some(model), Some(ears)) = (mind.model, mind.ears) else {
            return Err(String::from("no speech model yet"));
        };
        let start = hw::now_ms();
        self.next_question();
        board::status(WHITE, format_args!("listening to what you said"));
        let work = clock::Work::begin();
        let samples = voice::for_model(&self.heard)?;
        let (words, _) = self.write(model, Ask::Sound(ears, &samples), YELLOW, start, told)?;
        log!("written down after {} ms", hw::now_ms() - start);
        if words.trim().is_empty() {
            return Err(String::from("no words in it"));
        }
        self.flow.push("\n", WHITE);
        if told {
            self.say("TEXT", "\n");
        }
        let (_, speed) = self.write(model, Ask::Text(words.trim()), WHITE, start, told)?;
        drop(work);
        Ok(speed)
    }

    /// Has the model write, on the screen and, if it is to be `told`, to the
    /// computer. Returns the text, and how fast it was.
    fn write(
        &mut self,
        model: &Loaded<'_>,
        ask: Ask<'_>,
        colour: u32,
        start: u64,
        told: bool,
    ) -> Result<(String, String), String> {
        board::status(WHITE, format_args!("reading the question"));
        let (mut numbers, mut bold) = (Numbers::default(), Bold::default());
        let (mut shown, mut text) = (0, String::new());
        let result = model.answer(
            &WorkerPool::new(),
            ask,
            TOKENS,
            ANSWER_SECONDS,
            &mut |what| log!("{what}"),
            &mut |s, progress| {
                let now = hw::now_ms();
                if numbers.first_ms.is_none() {
                    numbers.first_ms = Some(now - start);
                    board::status(WHITE, format_args!("writing"));
                }
                text.push_str(s);
                bold.push(&mut self.flow, s, colour);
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
                !told || self.say("TEXT", s)
            },
        );
        self.online = None;
        let a = result?;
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
        Ok((text, speed))
    }

    /// Listens for so many seconds and answers, as if the button were held.
    fn hear(&mut self, mind: Mind<'_>, seconds: u32) {
        let result = self
            .record(seconds)
            .map_err(String::from)
            .and_then(|()| self.spoken(mind, true));
        self.end(result);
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

    /// Records one microphone for the computer to look at: which, how many
    /// seconds, and how much louder.
    fn listen(&mut self, how: &str) {
        let mut words = how.split_ascii_whitespace().map(|w| w.parse().ok());
        let mut next = |usual| words.next().unwrap_or(Some(usual));
        let how = (next(voice::INPUT), next(5), next(voice::GAIN));
        let result = match (how, &mut self.voice) {
            (_, None) => Err("start the sound processor first: phone.sh sound"),
            ((Some(input), Some(seconds), Some(gain)), Some(voice)) => voice
                .choose(input, gain)
                .and_then(|()| self.record(seconds)),
            _ => Err("oem listen INPUT SECONDS GAIN"),
        };
        match result {
            Ok(()) => self.reply("OKAY", ""),
            Err(why) => self.reply("FAIL", why),
        };
    }

    /// Records for so many seconds, with a bar that follows the sound.
    fn record(&mut self, seconds: u32) -> Result<(), &'static str> {
        let voice = self.voice.as_mut().filter(|v| v.hears());
        let voice = voice.ok_or("the microphone is not on: phone.sh sound")?;
        self.heard.clear();
        self.online = None;
        voice.discard();
        let start = hw::now_ms();
        loop {
            hw::pet_watchdog();
            let ms = hw::now_ms() - start;
            if ms >= u64::from(seconds) * 1000 || voice::full(&self.heard) {
                return Ok(());
            }
            if let Some(loudest) = voice.read(&mut self.heard) {
                board::listening(ms, loudest);
            }
            if !voice.hears() {
                return Err("the DSP gave up");
            }
        }
    }

    /// Sends the last sound, if there is one: 16 bits, 48000 a second.
    fn upload_sound(&mut self) {
        let sound = core::mem::take(&mut self.heard);
        let bytes: Vec<u8> = sound.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut sent = self.usb.send(format!("DATA{:08x}", bytes.len()).as_bytes());
        for piece in bytes.chunks(SEND) {
            sent = sent && self.usb.send(piece);
        }
        if sent {
            self.usb.send(b"OKAY");
        }
    }

    /// Sends the recording of the questions since the last time.
    fn upload(&mut self) {
        if !self.heard.is_empty() {
            return self.upload_sound();
        }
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

pub fn run(
    mut page: Page,
    shared: usize,
    arguments: &str,
    hold: u64,
    reserved: &[MemoryRegion],
) -> ! {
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
        reserved,
        voice: None,
        heard: Vec::new(),
        button: Button::new(),
        flow: Flow::sized(board::TALK, 2),
        recording: Recording::default(),
        online: None,
        idle_ms: idle * 1000,
    };
    let mut next = Next::Wanted(service.commands(Mind::default()));
    loop {
        let file = match next {
            Next::Got(file) => Some(file),
            Next::Wanted(size) => service.take(size),
        };
        next = match file {
            Some(file) => service.serve(file),
            None => Next::Wanted(service.commands(Mind::default())),
        };
    }
}

impl Service<'_> {
    /// Starts the audio DSP with its firmware, or starts it again.
    fn start_sound(&mut self, file: &[u8]) {
        board::status(WHITE, format_args!("starting the sound processor"));
        self.online = Some(true);
        if self.voice.take().is_some_and(|old| !old.stop()) {
            self.reply("FAIL", "the old sound processor does not stop");
            return;
        }
        let failed = match Voice::start(file, self.reserved) {
            Ok((voice, microphone)) => {
                let what = match &voice {
                    Some(voice) if voice.hears() => "the microphone works",
                    Some(_) => "the sound processor runs",
                    None => "those steps went well",
                };
                board::status(GREEN, format_args!("{what}"));
                self.voice = voice;
                microphone.map_err(String::from)
            }
            Err(why) => Err(why),
        };
        match failed {
            Ok(()) => self.reply("OKAY", ""),
            Err(why) => {
                board::status(YELLOW, format_args!("sound: {why}"));
                self.reply("FAIL", &why)
            }
        };
    }

    /// Receives a file of `size` bytes.
    fn take(&mut self, size: usize) -> Option<File> {
        log!("file of {size} bytes");
        self.button.forget();
        let fits = size as u64 <= most();
        let Some(mut file) = fits.then_some(size).and_then(File::new) else {
            self.reply("FAIL", "no room for a file of this length");
            return None;
        };
        self.reply("DATA", &format!("{size:08x}"));
        let Some(crc) = self.file(file.bytes()) else {
            log!("the file broke off");
            return None;
        };
        self.say("INFO", &format!("crc32 {crc:08x}"));
        Some(file)
    }

    /// Answers with the model in `file` until something else is to be done.
    fn serve(&mut self, mut file: File) -> Next {
        if file.bytes().starts_with(adsp::MAGIC) {
            self.start_sound(file.bytes());
            drop(file);
            return Next::Wanted(self.commands(Mind::default()));
        }
        board::model(None);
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
                self.serve_model(&model)
            }
            Err(e) => {
                log!("FAILED {e}");
                self.reply("FAIL", &e);
                Next::Wanted(self.commands(Mind::default()))
            }
        }
    }

    /// As [`Self::serve`], taking small files beside the model.
    fn serve_model(&mut self, model: &Loaded<'_>) -> Next {
        let mind = Mind {
            model: Some(model),
            ears: None,
        };
        loop {
            let mut file = match self.beside(mind) {
                Ok(file) => file,
                Err(next) => return next,
            };
            if !model.can_hear() || !model::is_ears(file.bytes()) {
                return Next::Got(file);
            }
            let ears = match Ears::load(file.bytes()) {
                Ok(ears) => ears,
                Err(e) => {
                    log!("FAILED {e}");
                    self.reply("FAIL", &e);
                    continue;
                }
            };
            log!("the model can hear");
            self.online = None;
            self.reply("OKAY", "");
            let mind = Mind {
                ears: Some(&ears),
                ..mind
            };
            return match self.beside(mind) {
                Ok(file) => Next::Got(file),
                Err(next) => next,
            };
        }
    }

    /// Follows commands until there is a file that is not only for the sound
    /// processor. Large ones are left to be received when the model is gone.
    fn beside(&mut self, mind: Mind<'_>) -> Result<File, Next> {
        loop {
            let size = self.commands(mind);
            if size > BESIDE {
                return Err(Next::Wanted(size));
            }
            let Some(mut file) = self.take(size) else {
                continue;
            };
            if !file.bytes().starts_with(adsp::MAGIC) {
                return Ok(file);
            }
            self.start_sound(file.bytes());
        }
    }
}
