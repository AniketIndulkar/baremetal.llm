//! The SLIMbus of the SDM845: the two wires between the chip and the WCD9340
//! audio codec, for its registers and for sound.
//!
//! The audio DSP is the bus's manager. We are a "satellite" beside it: it
//! gives the bus power when asked, and we send and receive messages through a
//! controller of our own (NGD) and two pipes of a DMA engine (BAM) that the
//! DSP runs. Both live only while the DSP does. The order and the numbers are
//! those of Linux's `qcom-ngd-ctrl.c` and `bam_dma.c`, read as documentation.
//!
//! No interrupt is taken: every wait looks at the pipes, and is bounded.

use core::sync::atomic::{AtomicBool, Ordering};

use alloc::vec::Vec;

use lpass_dsp::dsp::{Dsp, Hw};
use lpass_dsp::smmu;

use crate::adsp::{flush, read32, write32, Pages, Phone, PAGE};
use crate::hw::{now_ms, pet_watchdog};
use crate::log::log;
use crate::usb;

const CONTROLLER: usize = 0x171c_0000;
const NGD: usize = CONTROLLER + 0x1000;
const CONFIG: usize = NGD;
const STATUS: usize = NGD + 0x04;
const RX_CONFIG: usize = NGD + 0x08;
const INT_ENABLE: usize = NGD + 0x10;
const INT_STATUS: usize = NGD + 0x14;
const INT_CLEAR: usize = NGD + 0x18;
/// Sent, received, and what can go wrong with either.
const INTERRUPTS: u32 = 0x7f << 25;
const ERRORS: u32 = 1 << 25 | 1 << 26 | 1 << 27 | 1 << 29;

const BAM: usize = 0x1718_4000;
/// The pipes' masks of our "execution environment", number 1.
const BAM_MASK: usize = BAM + 0x4004;
const RX: usize = 3;
const TX: usize = 4;
const PIPE_CONTROL: usize = BAM + 0x1_3000;
const PIPE_RESET: usize = BAM + 0x1_3004;
const PIPE_INT: usize = BAM + 0x1_3018;
const PIPE_DONE: usize = BAM + 0x1_3800;
const PIPE_GIVEN: usize = BAM + 0x1_3818;
const PIPE_RING: usize = BAM + 0x1_381c;
const PIPE_RING_SIZE: usize = BAM + 0x1_3820;
const fn pipe(register: usize, n: usize) -> usize {
    register + 0x1000 * n
}

/// Everything above, for the memory map.
pub const DEVICE: usize = CONTROLLER;

/// The DSP's service for this bus, and what it is asked.
const SERVICE: u32 = 0x301;
const SELECT: u16 = 0x20;
const POWER: u16 = 0x21;
const ANSWER_MS: u64 = 1000;

/// Each ring has this many entries of 8 bytes, and this many buffers.
const ENTRIES: usize = 256;
const BUFFERS: usize = 32;
const RING_BYTES: usize = ENTRIES * 8;
/// A message has 40 bytes at most. A cache line each, so that dropping one
/// from the caches leaves the others alone.
const MESSAGE: usize = 40;
const SLOT: usize = 64;
const RX_RING: usize = 0;
const TX_RING: usize = RING_BYTES;
const RX_BUFFERS: usize = PAGE;
const TX_BUFFERS: usize = RX_BUFFERS + BUFFERS * SLOT;
const _: () = assert!(TX_RING + RING_BYTES == PAGE && TX_BUFFERS + BUFFERS * SLOT == 2 * PAGE);
/// "Tell us when this one is done."
const NOTIFY: u32 = 1 << 31;

static SHARED: Pages<2> = Pages::new();
static TABLES: Pages<3> = Pages::new();
static TAKEN: AtomicBool = AtomicBool::new(false);

/// The bus's manager, as an address.
pub const MANAGER: u8 = 0xff;
// Kinds of messages.
const CORE: u8 = 0;
const TO_MANAGER: u8 = 2;
const FROM_MANAGER: u8 = 6;
// What they say.
const CAPABILITY: u8 = 0x00;
const SATELLITE: u8 = 0x01;
const START_CHANNEL: u8 = 0x21;
const START_NOW: u8 = 0x24;
const CONNECT_SOURCE: u8 = 0x2c;
const ADDRESS_QUERY: u8 = 0x0d;
const ADDRESS_REPLY: u8 = 0x0e;
const ACKNOWLEDGE: u8 = 0x25;
const REQUEST_VALUE: u8 = 0x60;
const REPLY_VALUE: u8 = 0x64;
const CHANGE_VALUE: u8 = 0x68;

/// The bus's way to our memory.
struct Way;
impl smmu::Regs for Way {
    const STREAM: u32 = 0x1806;
    const SIZE: u32 = usb::SMMU_SIZE as u32;
    fn read(&mut self, at: u32) -> u32 {
        if at < Self::SIZE {
            read32(usb::SMMU + at as usize)
        } else {
            0
        }
    }
    fn write(&mut self, at: u32, value: u32) {
        if at < Self::SIZE {
            write32(usb::SMMU + at as usize, value);
        }
    }
}

type Outcome<T> = Result<T, &'static str>;

/// Has the DSP switch the bus on. Without that, its registers do not answer.
pub fn power(dsp: &mut Dsp<Phone>, on: bool) -> Outcome<()> {
    if on {
        let (instance, manager) = (0u32.to_le_bytes(), 2u32.to_le_bytes());
        let fields: [(u8, &[u8]); 2] = [(0x01, &instance), (0x10, &manager)];
        dsp.request(SERVICE, SELECT, &fields, ANSWER_MS)?;
    }
    let state = if on { 2u32 } else { 1 }.to_le_bytes();
    dsp.request(SERVICE, POWER, &[(0x01, &state)], ANSWER_MS)
}

/// The controller's version and state, only read.
pub fn look() {
    let version = read32(CONTROLLER);
    log!("slim: controller {version:#x}");
    log!(
        "slim: config {:#x} status {:#x}",
        read32(CONFIG),
        read32(STATUS)
    );
}

struct Message {
    kind: u8,
    code: u8,
    /// Which question it answers.
    id: u8,
    data: Vec<u8>,
}

pub struct Bus {
    way: smmu::Attached,
    received: usize,
    sent: usize,
    id: u8,
}

impl Bus {
    /// Gives the pipes memory, joins the bus and greets its manager.
    pub fn join() -> Outcome<Self> {
        if TAKEN.swap(true, Ordering::AcqRel) {
            return Err("the bus is in use");
        }
        let (shared, tables) = (SHARED.at(), TABLES.at());
        // SAFETY: both are ours alone while `TAKEN` is set, and nothing else
        // reaches them yet. `TABLES` is 3 pages of 512 words.
        let entries = unsafe {
            core::ptr::write_bytes(shared as *mut u8, 0, 2 * PAGE);
            &mut *(tables as *mut [u64; smmu::TABLE_ENTRIES])
        };
        let built = smmu::build_tables(entries, tables as u64, shared as u64, 2);
        flush(shared, shared + 2 * PAGE);
        flush(tables, tables + 3 * PAGE);
        let way = if built {
            smmu::attach(&mut Way, tables as u64)
        } else {
            Err(smmu::SmmuError::Geometry)
        };
        let way = way.map_err(|e| {
            log!("slim: SMMU: {e:?}");
            TAKEN.store(false, Ordering::Release);
            "the SMMU does not give the bus our buffers"
        })?;
        let mut bus = Bus {
            way,
            received: 0,
            sent: 0,
            id: 0,
        };
        match bus.greet() {
            Ok(()) => Ok(bus),
            Err(why) => {
                bus.state();
                bus.leave();
                Err(why)
            }
        }
    }

    fn greet(&mut self) -> Outcome<()> {
        log!("slim: about to set up the pipes {RX} and {TX}");
        self.open(RX, RX_RING, 1 << 3);
        self.open(TX, TX_RING, 0);
        for n in 0..BUFFERS {
            self.lend(n);
        }
        log!("slim: about to switch our controller on");
        write32(INT_ENABLE, INTERRUPTS);
        write32(RX_CONFIG, read32(RX_CONFIG) | 0x1_0000);
        write32(CONFIG, read32(CONFIG) | 0b111);
        let end = now_ms() + 1000;
        while now_ms() < end {
            let Some(m) = self.take() else { continue };
            if (m.kind, m.code) == (FROM_MANAGER, CAPABILITY) {
                self.send(FROM_MANAGER, SATELLITE, MANAGER, &[0xd9, 0xc5, 1, 1])?;
                log!("slim: joined, status {:#x}", read32(STATUS));
                return Ok(());
            }
        }
        Err("the bus's manager does not greet us")
    }

    /// Takes our controller off the bus and the memory back.
    pub fn leave(self) {
        write32(CONFIG, read32(CONFIG) & !0b111);
        for n in [RX, TX] {
            write32(pipe(PIPE_CONTROL, n), 0);
            write32(pipe(PIPE_RESET, n), 1);
            write32(pipe(PIPE_RESET, n), 0);
        }
        smmu::detach(&mut Way, &self.way);
        TAKEN.store(false, Ordering::Release);
    }

    /// What there is to know when something does not answer.
    pub fn state(&mut self) {
        let status = read32(INT_STATUS);
        log!(
            "slim: status {:#x} interrupts {status:#x} faults {:x?}",
            read32(STATUS),
            smmu::faults(&mut Way, &self.way)
        );
        for n in [RX, TX] {
            log!(
                "slim: pipe {n}: control {:#x} given {:#x} done {:#x}",
                read32(pipe(PIPE_CONTROL, n)),
                read32(pipe(PIPE_GIVEN, n)),
                read32(pipe(PIPE_DONE, n))
            );
        }
        write32(INT_CLEAR, status);
    }

    fn open(&self, n: usize, ring: usize, direction: u32) {
        write32(pipe(PIPE_RESET, n), 1);
        write32(pipe(PIPE_RESET, n), 0);
        write32(pipe(PIPE_RING, n), (smmu::IOVA as usize + ring) as u32);
        write32(pipe(PIPE_RING_SIZE, n), RING_BYTES as u32);
        write32(pipe(PIPE_INT, n), 0b11_0001);
        write32(BAM_MASK, read32(BAM_MASK) | 1 << n);
        // On, and driven by us through a ring.
        write32(pipe(PIPE_CONTROL, n), 1 << 1 | 1 << 5 | direction);
    }

    /// Puts buffer `at`, of `len` bytes, into place `n` of a ring.
    fn give(&self, number: usize, ring: usize, n: usize, at: usize, len: usize) {
        let entry = SHARED.at() + ring + n % ENTRIES * 8;
        let words = [(smmu::IOVA as usize + at) as u32, len as u32 | NOTIFY];
        // SAFETY: inside the ring, which is ours; the pipe reads this entry
        // only after the register write below.
        unsafe { (entry as *mut [u32; 2]).write_volatile(words) };
        flush(entry, entry + 8);
        let next = (n + 1) % ENTRIES * 8;
        write32(pipe(PIPE_GIVEN, number), next as u32);
    }

    /// Gives receive buffer `n` (counted on without end) to the bus.
    fn lend(&self, n: usize) {
        let at = RX_BUFFERS + n % BUFFERS * SLOT;
        self.give(RX, RX_RING, n, at, MESSAGE);
    }

    fn done(number: usize) -> usize {
        (read32(pipe(PIPE_DONE, number)) & 0xffff) as usize / 8
    }

    /// The next message, if one has come.
    fn take(&mut self) -> Option<Message> {
        pet_watchdog();
        if self.received % ENTRIES == Self::done(RX) {
            return None;
        }
        let from = SHARED.at() + RX_BUFFERS + self.received % BUFFERS * SLOT;
        flush(from, from + SLOT);
        // SAFETY: a buffer of ours that the pipe has filled and handed back.
        let bytes = unsafe { (from as *const [u8; MESSAGE]).read_volatile() };
        self.lend(self.received + BUFFERS);
        self.received += 1;
        let len = usize::from(bytes[0] & 0x1f);
        let message = Message {
            kind: bytes[0] >> 5,
            code: bytes[1] & 0x7f,
            id: bytes[3],
            data: bytes[4..len.clamp(4, MESSAGE)].to_vec(),
        };
        let usual = message.kind == CORE && message.code == REPLY_VALUE;
        if !usual {
            log!("slim: got {len} bytes {:x?}", &bytes[..len.clamp(4, 16)]);
        }
        Some(message)
    }

    /// Sends one message and waits until the bus has taken it.
    fn send(&mut self, kind: u8, code: u8, to: u8, data: &[u8]) -> Outcome<()> {
        let len = 3 + data.len();
        if len > 31 {
            return Err("a message is too long");
        }
        let mut bytes = [0; MESSAGE];
        bytes[..3].copy_from_slice(&[len as u8 | kind << 5, code, to]);
        bytes[3..len].copy_from_slice(data);
        let at = TX_BUFFERS + self.sent % BUFFERS * SLOT;
        let place = SHARED.at() + at;
        // SAFETY: a buffer of ours: the pipe is done with all it was given,
        // as every message is waited for below.
        unsafe { (place as *mut [u8; MESSAGE]).write_volatile(bytes) };
        flush(place, place + SLOT);
        self.give(TX, TX_RING, self.sent, at, len.next_multiple_of(4));
        self.sent += 1;
        let end = now_ms() + 1000;
        while Self::done(TX) != self.sent % ENTRIES {
            if now_ms() > end {
                return Err("the bus does not take a message");
            }
        }
        let status = read32(INT_STATUS);
        write32(INT_CLEAR, status);
        if status & ERRORS != 0 {
            log!("slim: message {kind} {code:#x} to {to:#x}: {status:#x}");
            return Err("the bus reports an error");
        }
        Ok(())
    }

    fn next_id(&mut self) -> u8 {
        self.id = self.id % 255 + 1;
        self.id
    }

    /// Waits for the answer to question `id`.
    fn answer(&mut self, id: u8, code: u8) -> Outcome<Vec<u8>> {
        let end = now_ms() + 1000;
        while now_ms() < end {
            if let Some(m) = self.take() {
                if m.id == id && m.code == code {
                    return Ok(m.data);
                }
            }
        }
        Err("no answer on the bus")
    }

    /// Asks the manager for something and waits for its acknowledgement. The
    /// question's number goes to place `id_at` of `data`.
    fn manage(&mut self, code: u8, data: &[u8], id_at: usize) -> Outcome<()> {
        let mut data = data.to_vec();
        let id = self.next_id();
        data.insert(id_at.min(data.len()), id);
        self.send(TO_MANAGER, code, MANAGER, &data)?;
        self.answer(id, ACKNOWLEDGE).map(drop)
    }

    /// Carries what the device sends into its `port` on the bus's `channel`:
    /// 48000 samples a second of 16 bits.
    pub fn stream(&mut self, device: u8, port: u8, channel: u8) -> Outcome<()> {
        self.manage(CONNECT_SOURCE, &[device, port, channel], 3)?;
        // 16 bits in slots of 4; 48000 is 3 (bit 5) times 2 to the power of 2
        // times the 4000 frames a second of the bus, in step with it (0x80);
        // and the bus's code for 48000.
        let format = [device, (16 / 4) | (1 << 5), 2 << 4, 3 | 0x80, channel];
        self.manage(START_CHANNEL, &format, 4)?;
        self.manage(START_NOW, &[device], 0)
    }

    /// The short address of a device on the bus, if it is there.
    pub fn address(&mut self, device: [u8; 6]) -> Outcome<Option<u8>> {
        let id = self.next_id();
        let mut data = [id; 7];
        data[1..].copy_from_slice(&device);
        self.send(TO_MANAGER, ADDRESS_QUERY, MANAGER, &data)?;
        let answer = self.answer(id, ADDRESS_REPLY)?;
        let known = answer.iter().take(6).any(|&b| b != 0);
        Ok(answer.get(6).copied().filter(|_| known))
    }

    /// Which byte of a device a message is about.
    fn element(register: u16) -> [u8; 2] {
        (register << 4 | 1 << 3).to_le_bytes()
    }

    pub fn read(&mut self, device: u8, register: u16) -> Outcome<u8> {
        let id = self.next_id();
        let [low, high] = Self::element(register);
        self.send(CORE, REQUEST_VALUE, device, &[id, low, high])?;
        let answer = self.answer(id, REPLY_VALUE)?;
        answer.first().copied().ok_or("an empty answer on the bus")
    }

    pub fn write(&mut self, device: u8, register: u16, value: u8) -> Outcome<()> {
        let [low, high] = Self::element(register);
        self.send(CORE, CHANGE_VALUE, device, &[low, high, value])
    }
}

/// Gives the bus back to the DSP. The log says if that does not work.
pub fn power_off(dsp: &mut Dsp<Phone>) {
    if let Err(why) = power(dsp, false) {
        dsp.hw().log(format_args!("slim: power off: {why}"));
    }
}
