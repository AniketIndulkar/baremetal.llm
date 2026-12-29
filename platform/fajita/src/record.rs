//! Records the screen: every change with its time, in memory, until a computer
//! asks for it (`fastboot get_staged`). `tools/fajita/video.py` makes a video
//! of it.
//!
//! The file, all numbers 32 bits and little endian: `BMREC001`, width, height,
//! colours, frames; the colours; then per frame its time in ms, the number of
//! strips, and per strip its first row, its rows and one byte per pixel.

use alloc::vec::Vec;

use crate::hw::now_ms;
use crate::screen::{self, HEIGHT, WIDTH};

/// Thirty pictures a second at most.
const FRAME_MS: u64 = 33;
const MOST: usize = 512 << 20;

#[derive(Default)]
pub struct Recording {
    frames: Vec<Vec<u8>>,
    bytes: usize,
    start: u64,
    last: u64,
    /// A computer has it: the next question starts a new one.
    pub fetched: bool,
}

impl Recording {
    /// Goes on with the recording. Starts over, with the whole screen as it is,
    /// if there is none, or a computer has it already, or it is full.
    pub fn go_on(&mut self) {
        if !self.frames.is_empty() && !self.fetched && self.bytes <= MOST {
            self.frame(true);
            return;
        }
        *self = Self {
            start: now_ms(),
            ..Self::default()
        };
        screen::touch_all();
        self.frame(true);
    }

    /// Keeps what changed since the last time, unless that was just now.
    pub fn frame(&mut self, always: bool) {
        let now = now_ms();
        if (!always && now - self.last < FRAME_MS) || self.bytes > MOST {
            return;
        }
        self.last = now;
        let mut frame = Vec::new();
        frame.extend_from_slice(&((now - self.start) as u32).to_le_bytes());
        frame.extend_from_slice(&[0; 4]);
        let mut strips = 0u32;
        screen::take_changes(&mut |row, pixels| {
            strips += 1;
            frame.extend_from_slice(&(row as u32).to_le_bytes());
            frame.extend_from_slice(&((pixels.len() / WIDTH) as u32).to_le_bytes());
            frame.extend_from_slice(pixels);
        });
        frame[4..8].copy_from_slice(&strips.to_le_bytes());
        self.bytes += frame.len();
        self.frames.push(frame);
    }

    /// The file in pieces, or `None` if nothing was recorded.
    pub fn file(&self) -> Option<(usize, impl Iterator<Item = &[u8]>)> {
        if self.frames.is_empty() {
            return None;
        }
        let colours = screen::colours();
        let mut head = Vec::from(*b"BMREC001");
        for n in [WIDTH, HEIGHT, colours.len(), self.frames.len()] {
            head.extend_from_slice(&(n as u32).to_le_bytes());
        }
        for colour in colours {
            head.extend_from_slice(&colour.to_le_bytes());
        }
        let head: &[u8] = head.leak();
        let size = head.len() + self.bytes;
        Some((
            size,
            core::iter::once(head).chain(self.frames.iter().map(Vec::as_slice)),
        ))
    }
}
