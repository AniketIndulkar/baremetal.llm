//! The volume up button, to hold while talking: GPIO 6 of the PM8998, read
//! through an observer channel of the PMIC's arbiter (version 5). The way is
//! that of `platform/alioth/src/spmi`, which read the same pin of another PMIC
//! on the POCO F3.
//!
//! No PMIC register is ever written: the only store here is the observer
//! channel's command word, and [`Button::read`] can only say "read one byte".
//! At the first surprise the button is given up, and the log says why.

use core::arch::asm;

use crate::hw::{now_ms, now_us};
use crate::log::log;

const ARBITER: usize = 0x0c44_0000;
const CHANNELS: usize = ARBITER + 0x900;
/// Who may use a channel; we are 0.
const OWNERS: usize = 0x0c40_a700;
const OBSERVER: usize = 0x0e60_0000;
/// Everything touched here, for the memory map.
pub const DEVICES: [usize; 2] = [ARBITER, OBSERVER];

/// PMIC 0, peripheral 0xc5: its GPIO 6.
const PIN: u32 = 0x0c5;
const SUBTYPE: u8 = 0x05;
const STATUS: u8 = 0x10;
const MODE: u8 = 0x40;
const ENABLE: u8 = 0x46;

/// An answer takes some microseconds. Generous, as the button is lost after it.
const TIMEOUT_US: u64 = 100_000;
/// Two equal looks this far apart make a change: contacts bounce for a few
/// milliseconds.
const LOOK_MS: u64 = 20;

fn load(register: usize) -> u32 {
    let value;
    // SAFETY: called with registers of `DEVICES` only, mapped as Device
    // memory. A plain load: one that also moves its pointer could not be
    // completed by a hypervisor that traps it.
    unsafe {
        asm!("ldr {:w}, [{}]", out(reg) value, in(reg) register, options(nostack, readonly));
    }
    value
}

#[derive(Clone, Copy)]
pub enum Event {
    /// Held for so many milliseconds, told at every look.
    Held(u64),
    /// Let go.
    Released,
}

pub struct Button {
    /// The observer channel of the pin; `None`: there is no button.
    channel: Option<usize>,
    looked: u64,
    last: bool,
    /// Down, and since when.
    since: Option<u64>,
    /// Must be let go before it counts.
    stale: bool,
}

impl Button {
    pub fn new() -> Self {
        let mut this = Self {
            channel: None,
            looked: 0,
            last: false,
            since: None,
            stale: true,
        };
        log!("volume up: asking the PMIC");
        match this.find() {
            Ok(held) => {
                let now = if held { ", held now" } else { "" };
                log!("volume up works{now}");
            }
            Err(why) => this.give_up(why),
        }
        this
    }

    fn give_up(&mut self, why: &str) {
        log!("volume up: given up, {why}");
        self.channel = None;
        self.since = None;
    }

    fn find(&mut self) -> Result<bool, &'static str> {
        let version = load(ARBITER);
        log!("arbiter version {version:#x}");
        if version >> 28 != 5 {
            return Err("unknown arbiter");
        }
        // Several channels may lead to one peripheral: ours, else the first,
        // as anyone may look through an observer channel.
        let ours = |n: &usize| load(OWNERS + 4 * n) & 7 == 0;
        let mut channels = (0..512).filter(|n| load(CHANNELS + 4 * n) >> 8 & 0xfff == PIN);
        let first = channels.clone().next();
        let channel = channels
            .find(ours)
            .or(first)
            .ok_or("no channel for the pin")?;
        self.channel = Some(OBSERVER + 0x80 * channel);
        let (subtype, mode, enable) = (self.read(SUBTYPE)?, self.read(MODE)?, self.read(ENABLE)?);
        log!("channel {channel}, pin subtype {subtype:#x} mode {mode:#x} enable {enable:#x}");
        // The kinds of pin of this PMIC, where mode 0 is input and 2 both ways.
        let input = matches!(subtype, 0x10..=0x13) && matches!(mode & 3, 0 | 2);
        if !input || enable & 0x80 == 0 {
            return Err("the pin is not an input");
        }
        self.down()
    }

    fn read(&self, register: u8) -> Result<u8, &'static str> {
        let channel = self.channel.ok_or("no channel for the pin")?;
        // Operation 1, "extended read long", of one byte.
        let command = 1u32 << 27 | u32::from(register) << 4;
        // SAFETY: the command register of the pin's observer channel, mapped
        // as Device memory. Such a channel can only read.
        unsafe {
            asm!("str {:w}, [{}]", in(reg) command, in(reg) channel, options(nostack));
        }
        let start = now_us();
        loop {
            match load(channel + 0x08) & 0xf {
                0b0001 => return Ok(load(channel + 0x18) as u8),
                status if status & 1 != 0 => return Err("the PMIC refused"),
                _ if now_us() - start > TIMEOUT_US => return Err("the PMIC does not answer"),
                _ => core::hint::spin_loop(),
            }
        }
    }

    /// The button pulls the pin low.
    fn down(&self) -> Result<bool, &'static str> {
        Ok(self.read(STATUS)? & 1 == 0)
    }

    /// To be called often. Says what the button does, if anything.
    pub fn poll(&mut self) -> Option<Event> {
        let now = now_ms();
        if self.channel.is_none() || now - self.looked < LOOK_MS {
            return None;
        }
        self.looked = now;
        let down = match self.down() {
            Ok(down) => down,
            Err(why) => {
                let held = self.since.map(|_| Event::Released);
                self.give_up(why);
                return held;
            }
        };
        let steady = down == self.last;
        self.last = down;
        match (steady, down, self.since) {
            (true, true, None) if !self.stale => {
                log!("volume up: held");
                self.since = Some(now);
                Some(Event::Held(0))
            }
            (true, false, Some(since)) => {
                self.since = None;
                log!("volume up: let go after {} ms", now - since);
                Some(Event::Released)
            }
            (true, false, None) => {
                self.stale = false;
                None
            }
            (_, _, Some(since)) => Some(Event::Held(now - since)),
            _ => None,
        }
    }

    /// Drops a press under way: the phone is about to do something else.
    pub fn forget(&mut self) {
        self.since = None;
        self.stale = true;
    }
}
