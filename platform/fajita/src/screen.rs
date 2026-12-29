//! Text and boxes on the picture ABL leaves on the panel ("continuous
//! splash"). The display hardware keeps scanning this memory out by itself, so
//! no display driver is needed.

use alloc::vec::Vec;
use core::fmt;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

#[allow(dead_code)]
#[path = "../../../crates/tui/src/render/font_data.rs"]
mod font_data;
use font_data::{FALLBACK_INDEX, GLYPH_CODEPOINTS, SPLEEN_16X32};

pub const BASE: usize = 0x9d40_0000;
pub const REGION: usize = 0x0240_0000;
pub const WIDTH: usize = 1080;
pub const HEIGHT: usize = 2340;
const BYTES: usize = WIDTH * HEIGHT * 4;
const _: () = assert!(BYTES <= REGION);

pub const BLACK: u32 = 0x00_0000;
pub const WHITE: u32 = 0xff_ffff;
pub const GREY: u32 = 0xa0_a0a0;
pub const GREEN: u32 = 0x40_ff40;
pub const YELLOW: u32 = 0xff_e040;
pub const RED: u32 = 0xc0_0000;

/// Writes back and drops what the caches still hold of the picture, so that no
/// old line lands on top of our uncached writes later.
pub fn claim() {
    for line in (BASE..BASE + BYTES).step_by(64) {
        // SAFETY: cache maintenance on the reserved splash memory changes no
        // values.
        unsafe { core::arch::asm!("dc civac, {}", in(reg) line, options(nostack)) };
    }
    // SAFETY: a barrier.
    unsafe { core::arch::asm!("dsb sy", options(nostack)) };
}

/// A copy of the picture in ordinary memory, one byte (the number of its
/// colour) per pixel, for the recorder: the picture itself is uncached, and
/// slow to read. Null until `shadow`. Loads and stores only, as the first
/// stage draws with the MMU off.
static SHADOW: AtomicPtr<u8> = AtomicPtr::new(null_mut());
/// The rows changed since `take_changes`, a bit each.
static CHANGED: [AtomicU64; HEIGHT.div_ceil(64)] =
    [const { AtomicU64::new(0) }; HEIGHT.div_ceil(64)];
static COLOURS: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];
static COLOUR_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Starts the copy. Clear the screen next: the copy begins black.
pub fn shadow() {
    number(BLACK);
    let copy = alloc::vec![0u8; WIDTH * HEIGHT].leak();
    SHADOW.store(copy.as_mut_ptr(), Relaxed);
}

/// The number of a colour in the copy; new ones are added.
fn number(colour: u32) -> u8 {
    let count = COLOUR_COUNT.load(Relaxed);
    if let Some(n) = COLOURS[..count]
        .iter()
        .position(|c| c.load(Relaxed) == colour)
    {
        return n as u8;
    }
    if count == COLOURS.len() {
        return 0;
    }
    COLOURS[count].store(colour, Relaxed);
    COLOUR_COUNT.store(count + 1, Relaxed);
    count as u8
}

pub fn colours() -> Vec<u32> {
    let count = COLOUR_COUNT.load(Relaxed);
    COLOURS[..count].iter().map(|c| c.load(Relaxed)).collect()
}

pub fn touch_all() {
    CHANGED.iter().for_each(|c| c.store(!0, Relaxed));
}

/// Hands every strip of rows that changed to `take`: its first row, and its
/// pixels as numbers of colours.
pub fn take_changes(take: &mut dyn FnMut(usize, &[u8])) {
    let shadow = SHADOW.load(Relaxed);
    if shadow.is_null() {
        return;
    }
    let changed = |y: usize| y < HEIGHT && CHANGED[y / 64].load(Relaxed) >> (y % 64) & 1 != 0;
    let mut y = 0;
    while y < HEIGHT {
        let start = y;
        while changed(y) {
            y += 1;
        }
        if y > start {
            // SAFETY: rows of the copy, which only this core writes, and not now.
            let rows = unsafe {
                core::slice::from_raw_parts(shadow.add(start * WIDTH), (y - start) * WIDTH)
            };
            take(start, rows);
        }
        y += 1;
    }
    CHANGED.iter().for_each(|c| c.store(0, Relaxed));
}

/// Fills a rectangle, clipped to the screen.
pub fn fill(x: usize, y: usize, w: usize, h: usize, colour: u32) {
    let shadow = SHADOW.load(Relaxed);
    let n = if shadow.is_null() { 0 } else { number(colour) };
    paint(x, y, w, h, colour, shadow, n);
}

fn paint(x: usize, y: usize, w: usize, h: usize, colour: u32, shadow: *mut u8, n: u8) {
    let (right, bottom) = ((x + w).min(WIDTH), (y + h).min(HEIGHT));
    for y in y..bottom {
        for x in x..right {
            // SAFETY: `x` and `y` are on the screen, so the pixel lies in the
            // splash memory, which only this one core writes.
            unsafe {
                ((BASE + (y * WIDTH + x) * 4) as *mut u32).write_volatile(0xff00_0000 | colour)
            };
        }
        if !shadow.is_null() && x < right {
            // SAFETY: the same pixels of the copy.
            unsafe { shadow.add(y * WIDTH + x).write_bytes(n, right - x) };
            let word = &CHANGED[y / 64];
            word.store(word.load(Relaxed) | 1 << (y % 64), Relaxed);
        }
    }
}

fn glyph(c: char) -> &'static [u8] {
    let i = GLYPH_CODEPOINTS
        .binary_search(&(c as u32))
        .unwrap_or(FALLBACK_INDEX);
    &SPLEEN_16X32[i * 64..(i + 1) * 64]
}

/// A line of text being written, one character cell at a time. What does not
/// fit on the screen is dropped.
pub struct Line {
    x: usize,
    y: usize,
    scale: usize,
    fg: u32,
    bg: u32,
}

impl fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let shadow = SHADOW.load(Relaxed);
        let numbers = if shadow.is_null() {
            [0; 2]
        } else {
            [number(self.bg), number(self.fg)]
        };
        for c in s.chars() {
            if self.x + 16 * self.scale > WIDTH {
                break;
            }
            for (row, bits) in glyph(c).chunks_exact(2).enumerate() {
                let bits = u16::from_be_bytes([bits[0], bits[1]]);
                let ink = |col: usize| bits << col & 0x8000 != 0;
                let mut col = 0;
                while col < 16 {
                    // As many pixels of one colour as there are.
                    let start = col;
                    while col < 16 && ink(col) == ink(start) {
                        col += 1;
                    }
                    paint(
                        self.x + start * self.scale,
                        self.y + row * self.scale,
                        (col - start) * self.scale,
                        self.scale,
                        if ink(start) { self.fg } else { self.bg },
                        shadow,
                        numbers[usize::from(ink(start))],
                    );
                }
            }
            self.x += 16 * self.scale;
        }
        Ok(())
    }
}

pub fn text(x: usize, y: usize, scale: usize, fg: u32, bg: u32, args: fmt::Arguments<'_>) {
    let _ = fmt::write(
        &mut Line {
            x,
            y,
            scale,
            fg,
            bg,
        },
        args,
    );
}

/// Text that arrives in pieces and wraps at the edge of the screen, from `top`
/// to the bottom; then the oldest rows make room.
pub struct Flow {
    top: usize,
    scale: usize,
    /// What is on the screen, with its colours. Never empty.
    rows: Vec<Vec<(char, u32)>>,
    /// Characters of the word being written, which moves to the next row if it
    /// gets too long.
    word: usize,
}

const MARGIN: usize = 24;
/// Rows that go at once: moving the text takes time from the model.
const SCROLL: usize = 5;

impl Flow {
    pub fn new(top: usize) -> Self {
        Self::sized(top, 1)
    }

    pub fn sized(top: usize, scale: usize) -> Self {
        Self {
            top,
            scale,
            rows: alloc::vec![Vec::new()],
            word: 0,
        }
    }

    fn row_height(&self) -> usize {
        32 * self.scale + 6
    }

    /// Where a row begins.
    fn y(&self, row: usize) -> usize {
        self.top + row * self.row_height()
    }

    fn draw_row(&self, row: usize) {
        let (y, scale) = (self.y(row), self.scale);
        fill(0, y, WIDTH, self.row_height(), BLACK);
        for (i, &(c, colour)) in self.rows[row].iter().enumerate() {
            text(
                MARGIN + 16 * scale * i,
                y,
                scale,
                colour,
                BLACK,
                format_args!("{c}"),
            );
        }
    }

    fn new_row(&mut self) {
        self.rows.push(Vec::new());
        // The glass is round at the bottom.
        if self.y(self.rows.len()) + 20 * (self.scale - 1) <= HEIGHT {
            self.draw_row(self.rows.len() - 1);
            return;
        }
        let old = self.rows.len() - 1;
        self.rows.drain(..SCROLL.min(old));
        for row in 0..self.rows.len() {
            self.draw_row(row);
        }
        fill(
            0,
            self.y(self.rows.len()),
            WIDTH,
            (old + 1 - self.rows.len()) * self.row_height(),
            BLACK,
        );
    }

    fn put(&mut self, c: char, colour: u32) {
        let row = self.rows.len() - 1;
        let x = MARGIN + 16 * self.scale * self.rows[row].len();
        text(
            x,
            self.y(row),
            self.scale,
            colour,
            BLACK,
            format_args!("{c}"),
        );
        self.rows[row].push((c, colour));
    }

    pub fn push(&mut self, text: &str, colour: u32) {
        let columns = (WIDTH - 2 * MARGIN) / (16 * self.scale);
        for c in text.chars() {
            if c == '\n' {
                self.word = 0;
                self.new_row();
                continue;
            }
            let row = self.rows.len() - 1;
            let used = self.rows[row].len();
            if used >= columns {
                if c != ' ' && self.word < used {
                    let word = self.rows[row].split_off(used - self.word);
                    self.draw_row(row);
                    self.new_row();
                    word.into_iter().for_each(|(c, colour)| self.put(c, colour));
                } else {
                    self.word = 0;
                    self.new_row();
                }
            }
            if c == ' ' {
                self.word = 0;
                if self.rows[self.rows.len() - 1].is_empty() {
                    continue;
                }
            } else {
                self.word += 1;
            }
            self.put(c, colour);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(Vec::is_empty)
    }

    /// Where the row after the text begins.
    pub fn end(&self) -> usize {
        self.y(self.rows.len())
    }
}
