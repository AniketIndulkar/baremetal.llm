//! The audio DSP of the SDM845, as `lpass_dsp` starts and speaks to it: the
//! shared memory, its lock, the doorbell, the always-on processor's mailbox,
//! the rails, the secure world and the DSP's memory; and our sample buffers
//! behind the SMMU.
//!
//! Addresses are from the SDM845 and OnePlus 6T device trees. Nothing here
//! runs until a computer has sent the DSP's firmware, which is the phone's own
//! and signed: only the secure world can start it.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use alloc::vec::Vec;

use lpass_dsp::audio::Audio;
use lpass_dsp::dsp::{self, Dsp, Hw, Image, Stopped};
use lpass_dsp::scm::PasCall;
use lpass_dsp::session::{DspMemory, Session, MEMORY_BYTES};
use lpass_dsp::shared::{Shared, SMEM_SIZE};
use lpass_dsp::{smem, smmu, smp2p};
use platform_qemu_virt::fdt::MemoryRegion;
use sm8250::rpmh;

use crate::hw::{now_ms, now_us, pet_watchdog};
use crate::log::log;
use crate::{codec, slim, usb};

const MEMORY: usize = 0x8c50_0000;
const MEMORY_SIZE: usize = 0x1a0_0000;
const SMEM: usize = 0x8600_0000;
/// The third lock of the TCSR mutexes is the shared memory's.
const LOCK: usize = 0x01f4_3000;
/// Our number in that lock.
const APPS: u32 = 1;
/// Rings the other processors: a bit each, no answer.
const DOORBELL: usize = 0x1799_000c;
const RING_AOP: u32 = 1 << 0;
const RING_GLINK: u32 = 1 << 8;
const RING_SMP2P: u32 = 1 << 10;
const AOSS: usize = 0x0c30_0000;
const AOSS_SIZE: u32 = 0x400;
/// Holds the address and size of the command database.
const DATABASE_POINTER: usize = 0x0c3f_000c;
const DATABASE_BLOCK: usize = 0x85e0_0000;
const RSC: usize = 0x179e_0000;
const RSC_TCS: usize = RSC + 0xd00;
/// The first of the two request slots for "now".
const ACTIVE_TCS: usize = 0;
/// The rails and their level while the DSP starts (`qcom,vdd_cx-uV-uA`). The
/// first carries the second, so it goes first.
const RAILS: [&str; 2] = ["mx.lvl", "cx.lvl"];
const LEVEL: u16 = 0x180;
/// The power switch of the SMMU's part that serves the DSP.
const AUDIO_TBU: usize = 0x0017_d030;
const MAX_RESUMES: usize = 1_000_000;
pub const PAGE: usize = 4096;
const METADATA_PAGES: usize = 4;
const AUDIO_PAGES: usize = MEMORY_BYTES as usize / PAGE;
const BLOCK: usize = 2 << 20;

/// Registers and memory to map as Device memory: that is never read ahead,
/// which matters beside what the secure world protects.
pub fn devices() -> impl Iterator<Item = usize> {
    [
        LOCK,
        AOSS,
        DATABASE_BLOCK,
        SMEM,
        slim::DEVICE,
        codec::DEVICE,
    ]
    .into_iter()
    .chain((MEMORY & !(BLOCK - 1)..MEMORY + MEMORY_SIZE).step_by(BLOCK))
}
/// The page of the clock controller with that power switch.
pub const GCC_PAGE: usize = AUDIO_TBU & !(PAGE - 1);

#[repr(C, align(4096))]
pub struct Pages<const N: usize>(UnsafeCell<[[u8; PAGE]; N]>);
// SAFETY: each is used by the one `Adsp` there is (`TAKEN`), on one core.
unsafe impl<const N: usize> Sync for Pages<N> {}
impl<const N: usize> Pages<N> {
    pub const fn new() -> Self {
        Pages(UnsafeCell::new([[0; PAGE]; N]))
    }
    pub fn at(&self) -> usize {
        self.0.get() as usize
    }
}

static METADATA: Pages<METADATA_PAGES> = Pages::new();
static AUDIO: Pages<AUDIO_PAGES> = Pages::new();
static TABLES: Pages<3> = Pages::new();
/// One DSP at a time.
static TAKEN: AtomicBool = AtomicBool::new(false);
/// Out of reset and not yet shut down: what `quiesce` looks at.
static RUNNING: AtomicBool = AtomicBool::new(false);

fn dsb() {
    // SAFETY: a barrier without memory operands.
    unsafe { asm!("dsb sy", options(nostack)) };
}

/// Loads and stores in the plainest form: the hypervisor watches some of these
/// registers and only understands that one.
pub fn read32(at: usize) -> u32 {
    let value: u32;
    // SAFETY: called with registers of the blocks named above, mapped as
    // Device memory.
    unsafe { asm!("ldr {:w}, [{}]", out(reg) value, in(reg) at, options(nostack)) };
    value
}
pub fn write32(at: usize, value: u32) {
    // SAFETY: as `read32`.
    unsafe {
        asm!("dsb sy", "str {:w}, [{}]", "dsb sy", in(reg) value, in(reg) at, options(nostack))
    };
}

/// Writes back and drops what the caches hold of this memory.
pub fn flush(from: usize, to: usize) {
    dsb();
    for line in (from & !63..to).step_by(64) {
        // SAFETY: of our own memory or the DSP's, both mapped.
        unsafe { asm!("dc civac, {}", in(reg) line, options(nostack)) };
    }
    dsb();
}

/// The memory attribute of the page at `address` (MAIR's byte), if mapped.
fn attribute(address: u64) -> Option<u8> {
    let par: u64;
    // SAFETY: translates an address; touches PAR_EL1 and no memory.
    unsafe {
        asm!("at s1e1r, {}", "isb", "mrs {}, par_el1",
            in(reg) address, out(reg) par, options(nostack));
    }
    (par & 1 == 0).then_some((par >> 56) as u8)
}

/// The hardware, as the steps touch it.
pub struct Phone {
    /// What the boot device tree reserves.
    reserved: Vec<MemoryRegion>,
}

/// The command database, which knows the numbers of the chip's rails and
/// clocks: its size, a way to read it, and the layout of the registers that
/// take the requests.
fn database() -> Result<(usize, impl Fn(usize) -> u8 + Copy, rpmh::RscLayout), &'static str> {
    let (at, size) = (read32(DATABASE_POINTER), read32(DATABASE_POINTER + 4));
    let version = read32(RSC);
    log!("adsp: command database {at:#x} + {size:#x}, RSC version {version:#x}");
    let (at, size) = (at as usize, (size as usize).min(0x2_0000));
    if at % 4 != 0 || at < DATABASE_BLOCK || at + size > DATABASE_BLOCK + BLOCK {
        return Err("the command database is not where expected");
    }
    let layout = if version >> 16 & 0xff >= 3 {
        rpmh::RscLayout::V3
    } else {
        rpmh::RscLayout::V2
    };
    // SAFETY: the offset is below `size`, inside the mapped block.
    let read = move |off: usize| unsafe { ((at + off) as *const u8).read_volatile() };
    Ok((size, read, layout))
}

/// Asks the chip's power manager for `vote`, and waits until it is done.
fn vote_now(layout: rpmh::RscLayout, name: &str, vote: &[(u32, u32)]) -> Result<(), &'static str> {
    rpmh::send_active(
        layout,
        ACTIVE_TCS,
        vote,
        |off| read32(RSC_TCS + off),
        |off, v| write32(RSC_TCS + off, v),
        1_000_000,
    )
    .map_err(|e| {
        log!("adsp: {name}: {e:?}");
        "RPMh did not take a vote"
    })
}

impl Phone {
    /// The codec's 19.2 MHz clock, from the PMIC.
    pub fn codec_clock(&mut self, on: bool) -> Result<(), &'static str> {
        const CLOCK: &str = "lnbclka2";
        let (size, read, layout) = database()?;
        let address = rpmh::cmd_db_lookup(size, read, CLOCK).map_err(|e| {
            log!("adsp: {CLOCK}: {e:?}");
            "no such clock in the command database"
        })?;
        vote_now(layout, CLOCK, &[(address + rpmh::VRM_ENABLE, on.into())])
    }
}

impl Shared for Phone {
    fn read(&mut self, at: u32, out: &mut [u8]) {
        if u64::from(at) + out.len() as u64 > u64::from(SMEM_SIZE) {
            return out.fill(0);
        }
        let from = SMEM + at as usize;
        for (i, b) in out.iter_mut().enumerate() {
            // SAFETY: inside the shared memory, checked above.
            *b = unsafe { ((from + i) as *const u8).read_volatile() };
        }
    }
    fn write32(&mut self, at: u32, value: u32) {
        if at <= SMEM_SIZE - 4 && at.is_multiple_of(4) {
            write32(SMEM + at as usize, value);
        }
    }
    fn barrier(&mut self) {
        dsb();
    }
}

impl Hw for Phone {
    const MEMORY_BASE: u64 = MEMORY as u64;
    const MEMORY_SIZE: u32 = MEMORY_SIZE as u32;
    const SMEM_BASE: u64 = SMEM as u64;

    fn now_ms(&mut self) -> u64 {
        now_ms()
    }
    fn pause_us(&mut self, us: u32) {
        let end = now_us() + u64::from(us);
        while now_us() < end {
            core::hint::spin_loop();
        }
        pet_watchdog();
    }
    fn log(&mut self, line: fmt::Arguments<'_>) {
        log!("{line}");
    }
    fn reserved(&mut self, base: u64, size: u64) -> bool {
        self.reserved
            .iter()
            .any(|r| r.base <= base && base + size <= r.base.saturating_add(r.size))
    }
    fn uncached(&mut self, base: u64, size: u64) -> bool {
        (base..base + size)
            .step_by(PAGE)
            .all(|a| matches!(attribute(a), Some(0x44 | 0x00 | 0x04)))
    }
    fn lock(&mut self, take: bool) -> bool {
        if !take {
            write32(LOCK, 0);
            return true;
        }
        let end = now_ms() + 1000;
        loop {
            write32(LOCK, APPS);
            if read32(LOCK) == APPS {
                return true;
            }
            if now_ms() > end {
                return false;
            }
            self.pause_us(10);
        }
    }
    fn ring(&mut self, signal: u16) {
        write32(DOORBELL, if signal == 0 { RING_GLINK } else { RING_SMP2P });
    }
    fn ring_aop(&mut self) {
        write32(DOORBELL, RING_AOP);
    }
    /// We look at the shared memory instead: no interrupt is taken.
    fn listen(&mut self, _on: bool) {}

    /// These rails feed the whole chip, not only the DSP as on other phones:
    /// raised once and never lowered, as what the bootloader needs of them is
    /// not known. A restart puts them back.
    fn rails(&mut self, on: bool) -> Result<(), &'static str> {
        if !on {
            return Ok(());
        }
        let (size, read, layout) = database()?;
        for name in RAILS {
            let rail = rpmh::cmd_db_levels(size, read, name).map_err(|e| {
                let entry = rpmh::cmd_db_entry(size, read, name);
                log!("adsp: rail {name}: {e:?}, {entry:x?}");
                if let Ok(entry) = entry {
                    let words: Vec<u16> = (0..entry.aux_len.min(64) / 2)
                        .map(|i| entry.aux_offset + 2 * i)
                        .filter(|at| at + 2 <= 0x2_0000)
                        .map(|at| u16::from_le_bytes([read(at), read(at + 1)]))
                        .collect();
                    log!("adsp: its levels {words:x?}");
                }
                "no such rail in the command database"
            })?;
            let level = rail
                .levels()
                .iter()
                .position(|&l| l >= LEVEL)
                .ok_or("the rail has no such level")?;
            let vote = [(rail.addr, level as u32)];
            log!("adsp: rail {name} {:x?}: vote {vote:x?}", rail.levels());
            vote_now(layout, name, &vote)?;
        }
        Ok(())
    }

    fn aoss_read(&mut self, at: u32) -> u32 {
        if at < AOSS_SIZE {
            read32(AOSS + at as usize)
        } else {
            0
        }
    }
    fn aoss_write(&mut self, at: u32, value: u32) {
        if at < AOSS_SIZE {
            write32(AOSS + at as usize, value);
        }
    }

    fn scm(&mut self, call: &PasCall) -> (i32, u64) {
        let mut x0 = u64::from(call.function_id);
        let mut session = 0u64;
        let [a, b, c] = call.args;
        pet_watchdog();
        for _ in 0..MAX_RESUMES {
            let result: u64;
            dsb();
            // SAFETY: a secure monitor call by the SMC calling convention; the
            // caller-saved registers are declared. The one buffer it names is
            // `METADATA`, and the DSP's memory, which nothing else uses.
            unsafe {
                asm!("smc #0",
                    inout("x0") x0,
                    inout("x1") call.arg_info => result,
                    inout("x2") a => _,
                    inout("x3") b => _,
                    inout("x4") c => _,
                    inout("x5") 0u64 => _,
                    inout("x6") session,
                    clobber_abi("C"), options(nostack));
            }
            match x0 {
                // Interrupted: call again with 1 and the same session.
                1 => {}
                0 => {
                    if result == 0 {
                        match call.function_id & 0xff {
                            5 => RUNNING.store(true, Ordering::Release),
                            6 => RUNNING.store(false, Ordering::Release),
                            _ => {}
                        }
                    }
                    return (0, result);
                }
                error => return (error as i32, 0),
            }
        }
        (i32::MIN, 0)
    }

    fn metadata(&mut self, mdt: &[u8]) -> Option<u64> {
        if mdt.len() > METADATA_PAGES * PAGE {
            return None;
        }
        let at = METADATA.at();
        // SAFETY: `METADATA` is ours alone and large enough, checked above.
        unsafe {
            core::ptr::write_bytes(at as *mut u8, 0, METADATA_PAGES * PAGE);
            core::ptr::copy_nonoverlapping(mdt.as_ptr(), at as *mut u8, mdt.len());
        }
        flush(at, at + METADATA_PAGES * PAGE);
        Some(at as u64)
    }

    fn place(&mut self, offset: u32, data: &[u8], zeros: u32) -> bool {
        let len = data.len() + zeros as usize;
        if offset as usize + len > MEMORY_SIZE {
            return false;
        }
        let at = MEMORY + offset as usize;
        // Bytes up to a word boundary and after the last one, words between:
        // Device memory takes no other access.
        let head = (at.wrapping_neg() % 8).min(len);
        let tail = head + (len - head) / 8 * 8;
        let word = |i: usize| {
            u64::from_le_bytes(core::array::from_fn(|k| {
                data.get(i + k).copied().unwrap_or(0)
            }))
        };
        let singles = || (0..head).chain(tail..len);
        let words = || (head..tail).step_by(8);
        for i in singles() {
            // SAFETY: inside the DSP's reserved memory, checked above, which
            // our allocator never had.
            unsafe { ((at + i) as *mut u8).write_volatile(word(i) as u8) };
        }
        for i in words() {
            // SAFETY: as above, and aligned.
            unsafe { ((at + i) as *mut u64).write_volatile(word(i)) };
        }
        pet_watchdog();
        flush(at, at + len);
        let same = singles()
            // SAFETY: as above.
            .all(|i| unsafe { ((at + i) as *const u8).read_volatile() } == word(i) as u8)
            // SAFETY: as above.
            && words().all(|i| unsafe { ((at + i) as *const u64).read_volatile() } == word(i));
        pet_watchdog();
        same
    }
}

/// The DSP's audio stream through the SMMU (`qcom,msm-audio-ion`).
struct Samples;
impl smmu::Regs for Samples {
    const STREAM: u32 = 0x1821;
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

/// Powers the part of the SMMU that the audio parts of the chip go through.
pub fn power_smmu() -> Result<(), &'static str> {
    let before = read32(AUDIO_TBU);
    if before >> 31 == 0 {
        write32(AUDIO_TBU, before & !1);
        let end = now_ms() + 100;
        while read32(AUDIO_TBU) >> 31 == 0 {
            if now_ms() > end {
                return Err("the audio part of the SMMU gets no power");
            }
        }
    }
    log!(
        "adsp: SMMU power switch {before:#x} -> {:#x}",
        read32(AUDIO_TBU)
    );
    Ok(())
}

/// Our sample buffers, as the DSP reaches them.
pub struct Buffers {
    attached: smmu::Attached,
}

impl Buffers {
    fn attach() -> Result<Self, &'static str> {
        power_smmu()?;
        let (audio, tables) = (AUDIO.at(), TABLES.at());
        // SAFETY: both statics are ours alone while `TAKEN` is set, and the
        // DSP has no way to them yet. `TABLES` is 3 pages of 512 words.
        let entries = unsafe {
            core::ptr::write_bytes(audio as *mut u8, 0, AUDIO_PAGES * PAGE);
            &mut *(tables as *mut [u64; smmu::TABLE_ENTRIES])
        };
        if !smmu::build_tables(entries, tables as u64, audio as u64, AUDIO_PAGES) {
            return Err("the page tables cannot be built");
        }
        flush(audio, audio + AUDIO_PAGES * PAGE);
        flush(tables, tables + 3 * PAGE);
        match smmu::attach(&mut Samples, tables as u64) {
            Ok(attached) => Ok(Buffers { attached }),
            Err(e) => {
                log!("adsp: SMMU: {e:?}");
                Err("the SMMU does not give the DSP our buffers")
            }
        }
    }

    fn span(at: u32, len: usize) -> Option<usize> {
        (at as usize + len <= AUDIO_PAGES * PAGE).then(|| AUDIO.at() + at as usize)
    }
}

impl DspMemory for Buffers {
    fn address(&self) -> u64 {
        smmu::dsp_address(<Samples as smmu::Regs>::STREAM)
    }
    fn write(&mut self, at: u32, data: &[u8]) {
        if let Some(to) = Self::span(at, data.len()) {
            // SAFETY: inside `AUDIO`, checked; the session gives a part of it
            // to the DSP only after this.
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), to as *mut u8, data.len()) };
            flush(to, to + data.len());
        }
    }
    fn read(&mut self, at: u32, out: &mut [u8]) {
        if let Some(from) = Self::span(at, out.len()) {
            flush(from, from + out.len());
            // SAFETY: inside `AUDIO`, checked; the DSP has handed this part
            // back.
            unsafe {
                core::ptr::copy_nonoverlapping(from as *const u8, out.as_mut_ptr(), out.len())
            };
        }
    }
}

/// The running DSP.
pub type Adsp = Session<Dsp<Phone>, Buffers>;

/// Steps 1 to `last`. With all of them done, the DSP stays up and is returned:
/// give it to [`stop`]. Otherwise it is stopped again before this returns.
fn start(reserved: &[MemoryRegion], image: Image<'_>, last: u8) -> Result<Option<Adsp>, Stopped> {
    if TAKEN.swap(true, Ordering::AcqRel) {
        return Err(Stopped {
            step: 0,
            why: "the DSP is in use",
        });
    }
    let mut dsp = Dsp::new(Phone {
        reserved: reserved.to_vec(),
    });
    let outcome = dsp.start(image, last).and_then(|()| {
        if last < dsp::STEPS {
            return Ok(None);
        }
        Buffers::attach()
            .map(Some)
            .map_err(|why| Stopped { step: last, why })
    });
    match outcome {
        Ok(Some(buffers)) => Ok(Some(Session::new(dsp, buffers))),
        other => {
            // `TAKEN` stays set for a DSP that does not shut down.
            if dsp.stop() {
                TAKEN.store(false, Ordering::Release);
            }
            other.map(|_| None)
        }
    }
}

/// Closes what is open, stops the DSP and takes its way to our buffers back.
/// Bounded. False: the secure world did not shut it down.
pub fn stop(mut adsp: Adsp) -> bool {
    let end = now_ms() + 5000;
    if !adsp.idle() && adsp.cancel().is_ok() {
        while !adsp.idle() && now_ms() < end {
            adsp.poll(now_ms());
            while adsp.next_event().is_some() {}
            pet_watchdog();
        }
    }
    if !adsp.transport().stop() {
        return false;
    }
    let (_, buffers) = adsp.into_parts();
    let faults = smmu::faults(&mut Samples, &buffers.attached);
    if faults != (0, 0) {
        log!("adsp: SMMU faults {faults:x?}");
    }
    smmu::detach(&mut Samples, &buffers.attached);
    // SAFETY: all of `AUDIO`, which the DSP is off and detached from: what was
    // said is not kept.
    unsafe { core::ptr::write_bytes(AUDIO.at() as *mut u8, 0, AUDIO_PAGES * PAGE) };
    flush(AUDIO.at(), AUDIO.at() + AUDIO_PAGES * PAGE);
    TAKEN.store(false, Ordering::Release);
    true
}

/// Before every restart: asks a running DSP to stop and has it shut down. No
/// allocation, no lock, bounded (about 2 s at most). Loads and stores only: with
/// the MMU off, as in stage 1, an atomic swap never ends.
pub fn quiesce() {
    if !RUNNING.load(Ordering::Acquire) {
        return;
    }
    RUNNING.store(false, Ordering::Release);
    let mut hw = Phone {
        reserved: Vec::new(),
    };
    let ours = smem::find(&mut hw, smp2p::ITEM_OURS);
    let theirs = smem::find(&mut hw, smp2p::ITEM_THEIRS);
    if let (Some(ours), Some(theirs)) = (ours, theirs) {
        dsp::ask_to_stop(&mut hw, ours.at, theirs.at, 1000);
    }
    hw.scm(&lpass_dsp::scm::shutdown());
}

/// What a file with the DSP's firmware starts with (`tools/fajita/phone.sh
/// sound`). Then, in words: the last step to do, how many parts, and for each
/// part its number (`HEADER`: the `.mdt`) and length. Then the parts.
pub const MAGIC: &[u8] = b"BMLLMDSP";
const HEADER: usize = 0xffff;

/// The last step a file with firmware asks for.
pub fn last_step(file: &[u8]) -> u8 {
    file.get(MAGIC.len()).copied().unwrap_or(0)
}

/// Starts the DSP with the firmware in `file`.
pub fn from_file(file: &[u8], reserved: &[MemoryRegion]) -> Result<Option<Adsp>, Stopped> {
    let word = |i: usize| {
        let at = MAGIC.len() + 4 * i;
        let b = file.get(at..at + 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let parse = || {
        let (last, count) = (word(0)?, word(1)?);
        if count > 64 {
            return None;
        }
        let mut at = MAGIC.len() + 8 + 8 * count;
        let (mut mdt, mut segments) = (None, Vec::new());
        for i in 0..count {
            let (index, len) = (word(2 + 2 * i)?, word(3 + 2 * i)?);
            let part = file.get(at..at.checked_add(len)?)?;
            at += len;
            if index == HEADER {
                mdt = Some(part);
            } else {
                segments.push((index, part));
            }
        }
        Some((last.min(255) as u8, mdt?, segments))
    };
    let (last, mdt, segments) = parse().ok_or(Stopped {
        step: 0,
        why: "the firmware file is damaged",
    })?;
    start(
        reserved,
        Image {
            mdt,
            segments: &segments,
        },
        last,
    )
}
