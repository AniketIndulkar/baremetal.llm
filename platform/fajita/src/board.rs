//! The screen of the USB image: which model runs, how big it is, how fast it
//! answers. Every number on it is measured or read from the model file.

use alloc::format;
use alloc::string::String;

use crate::button::Event;
use crate::model::{rate, About};
use crate::screen::*;
use crate::speed;

const PANEL: u32 = 0x12_2018;
const LEFT: usize = 48;
const RIGHT: usize = 600;
const MODEL: usize = 340;
const SPEED: usize = 584;
/// The line that says what is going on, and the bar below it.
pub const STATUS: usize = 900;
/// The question and the answer.
pub const TALK: usize = 990;

fn cell(x: usize, y: usize, scale: usize, colour: u32, width: usize, what: &str) {
    text(x, y, scale, colour, PANEL, format_args!("{what:<width$}"));
}

/// 1 881 825 088 as "1.88 billion", 24 407 712 as "24.4 million", rounded.
fn count(n: u64) -> String {
    match n {
        1_000_000_000.. => format!("{} billion", hundredths(n / 10_000_000 + n / 5_000_000 % 2)),
        _ => format!("{} million", tenths(n / 100_000 + n / 50_000 % 2)),
    }
}

fn hundredths(n: u64) -> String {
    format!("{}.{:02}", n / 100, n % 100)
}

fn tenths(n: u64) -> String {
    format!("{}.{}", n / 10, n % 10)
}

pub fn draw() {
    fill(0, 0, WIDTH, HEIGHT, BLACK);
    text(24, 110, 3, GREEN, BLACK, format_args!("AI ON BARE METAL"));
    machine(speed::core_mhz() as u32);
    text(
        24,
        258,
        1,
        GREY,
        BLACK,
        format_args!("No Android. No Linux. The model runs right on the chip."),
    );
    text(
        24,
        294,
        1,
        GREY,
        BLACK,
        format_args!("Built on github.com/quanliew28/baremetal.llm"),
    );
    fill(24, MODEL, WIDTH - 48, 230, PANEL);
    fill(24, SPEED, WIDTH - 48, 300, PANEL);
    cell(LEFT, MODEL + 18, 1, GREY, 0, "MODEL");
    cell(LEFT, SPEED + 18, 1, GREY, 0, "SPEED");
    cell(LEFT, SPEED + 224, 2, GREY, 0, "tokens a second");
    model(None);
    numbers(&Numbers::default());
}

pub fn machine(mhz: u32) {
    text(
        24,
        222,
        1,
        GREY,
        BLACK,
        format_args!("OnePlus 6T, Snapdragon 845, CPU only: 4 cores at {mhz} MHz  "),
    );
}

pub fn model(about: Option<&About>) {
    let (name, what) = match about {
        None => ("none yet", String::from("send one over USB")),
        Some(a) => (
            a.name.as_str(),
            format!(
                "{} parameters, {}, {} layers, {} GB",
                count(a.parameters),
                a.kind,
                a.layers,
                hundredths((a.bytes as u64 + 5_000_000) / 10_000_000)
            ),
        ),
    };
    cell(LEFT, MODEL + 52, 3, WHITE, 20, name);
    cell(LEFT, MODEL + 168, 1, WHITE, 61, &what);
}

/// About the answer under way, or the last one.
#[derive(Default)]
pub struct Numbers {
    pub tokens: usize,
    /// Since the first token was written.
    pub write_ms: u64,
    /// From the question to the first word.
    pub first_ms: Option<u64>,
    pub total_ms: u64,
}

pub fn numbers(n: &Numbers) {
    let known = n.tokens > 1 && n.write_ms > 0;
    let speed = if known {
        tenths(rate(n.tokens, n.write_ms))
    } else {
        String::from("-")
    };
    cell(LEFT, SPEED + 56, 5, GREEN, 6, &speed);
    let hot = speed::temperatures().into_iter().flatten().max();
    let seconds = |ms: u64| format!("{} s", tenths(ms / 100));
    let rows = [
        ("wait", n.first_ms.map(seconds)),
        ("total", (n.total_ms > 0).then(|| seconds(n.total_ms))),
        ("tokens", (n.tokens > 0).then(|| format!("{}", n.tokens))),
        ("chip", hot.map(|t| format!("{} C", t / 10))),
    ];
    for (i, (name, value)) in rows.into_iter().enumerate() {
        let y = SPEED + 18 + 68 * i;
        cell(RIGHT, y, 2, GREY, 7, name);
        cell(RIGHT + 7 * 32, y, 2, WHITE, 7, &value.unwrap_or_default());
    }
}

pub fn status(colour: u32, what: core::fmt::Arguments<'_>) {
    fill(0, STATUS, WIDTH, 70, BLACK);
    text(24, STATUS, 1, colour, BLACK, what);
}

/// The volume button is held, and the microphone hears nothing yet.
pub fn button(event: Event) {
    match event {
        Event::Held(ms) => held(ms, "VOLUME UP HELD"),
        Event::Released => status(GREY, format_args!("no microphone: phone.sh sound")),
    }
}

/// Somebody holds the button and speaks, as loud as this.
pub fn listening(ms: u64, loudest: u16) {
    held(ms, "LISTENING");
    level(loudest);
}

fn held(ms: u64, what: &str) {
    if ms == 0 {
        fill(0, STATUS, WIDTH, 40, RED);
    }
    let seconds = tenths(ms / 100);
    text(
        24,
        STATUS + 3,
        1,
        WHITE,
        RED,
        format_args!("{what}  {seconds} s "),
    );
}

/// How loud it is, 0 to 32768, as a bar: each doubling is as long.
fn level(loudest: u16) {
    let doublings = |v: usize| (v.max(1) * v.max(1)).ilog2() as usize;
    bar(doublings(loudest.into()).saturating_sub(8), 30 - 8);
}

pub fn bar(part: usize, whole: usize) {
    let width = WIDTH - 48;
    let done = width * part.min(whole) / whole.max(1);
    fill(24, STATUS + 44, done, 16, GREEN);
    fill(24 + done, STATUS + 44, width - done, 16, 0x30_3030);
}
