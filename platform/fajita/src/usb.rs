//! The 6T's USB port as a fastboot device: a computer sends commands and files
//! to one bulk endpoint and reads the replies from the other.
//!
//! A polled driver for the DWC3 controller at high speed. The start-up order
//! and the control transfers follow `platform/alioth/src/usb/dwc3.rs`, which
//! has run on a phone. The bootloader leaves the controller's power and clocks
//! on, but puts the PHY to sleep: `start_phy` wakes it.
//!
//! The controller reaches memory only through one uncached 2 MB block, and
//! only after the SMMU lets it: on these chips an access that the SMMU does
//! not know restarts the phone.

use core::arch::asm;

use usb_acm::{
    DeviceEventKind, EndpointEventKind, Event, SetupPacket, Trb, TrbType, EP_STATUS_BUS_ERROR,
    EP_STATUS_CONTROL_DATA, EP_STATUS_CONTROL_STATUS, TRB_STATUS_SETUP_PENDING,
};

use crate::hw::{self, now_ms};
use crate::log::log;

// Clock and power switches of the port (offsets from Linux's gcc-sdm845.c).
const GCC: usize = 0x0010_0000;
const POWER: usize = GCC + 0xf004;
const CLOCKS: [usize; 5] = [
    GCC + 0xf00c,
    GCC + 0xf014,
    GCC + 0x502c,
    GCC + 0x8_201c,
    GCC + 0x6_a004, // the PHY's registers
];
const PHY_RESET: usize = GCC + 0x1_2000;
/// Every page of `GCC` that is used here.
pub const GCC_PAGES: [usize; 5] = [0x10_f000, 0x10_5000, 0x18_2000, 0x16_a000, 0x11_2000];

/// The QUSB2 PHY: the part that drives the two data wires, and that gives the
/// controller its clock.
pub const PHY: usize = 0x088e_2000;
const PHY_STATUS: usize = PHY + 0x1a0;
/// Its PLL is locked: the clock is there.
const PHY_READY: u32 = 1;
/// Value and register, in order, from this phone's device tree
/// (`qcom,qusb-phy-init-seq`). The first switches the PHY off for the others,
/// the last switches it on.
const PHY_SETTINGS: [(u32, usize); 18] = [
    (0x23, 0x210),
    (0x03, 0x004),
    (0x7c, 0x18c),
    (0x80, 0x02c),
    (0x0a, 0x184),
    (0x19, 0x0b4),
    (0x40, 0x194),
    (0x12, 0x198),
    (0x21, 0x214),
    (0x07, 0x220),
    (0x58, 0x224),
    (0x47, 0x240),
    (0x2b, 0x244),
    (0xca, 0x248),
    (0x04, 0x24c),
    (0x03, 0x250),
    (0x00, 0x23c),
    (0x22, 0x210),
];

pub const SMMU: usize = 0x1500_0000;
pub const SMMU_SIZE: usize = 0x8_0000;
/// What the SMMU calls the USB controller on this chip.
const STREAM: u32 = 0x740;

pub const CORE: usize = 0x0a60_0000;
const GCTL: usize = CORE + 0xc110;
const GSNPSID: usize = CORE + 0xc120;
const GHWPARAMS1: usize = CORE + 0xc144;
const GHWPARAMS3: usize = CORE + 0xc14c;
const GUSB2PHYCFG: usize = CORE + 0xc200;
const GEVNTADRLO: usize = CORE + 0xc400;
const GEVNTADRHI: usize = CORE + 0xc404;
const GEVNTSIZ: usize = CORE + 0xc408;
const GEVNTCOUNT: usize = CORE + 0xc40c;
const DCFG: usize = CORE + 0xc700;
const DCTL: usize = CORE + 0xc704;
const DEVTEN: usize = CORE + 0xc708;
const DSTS: usize = CORE + 0xc70c;
const DALEPENA: usize = CORE + 0xc720;
const DEPCMDPAR2: usize = CORE + 0xc800;
const DEPCMDPAR1: usize = CORE + 0xc804;
const DEPCMDPAR0: usize = CORE + 0xc808;
const DEPCMD: usize = CORE + 0xc80c;
// Qualcomm's wrapper around the controller.
const GENERAL_CFG: usize = CORE + 0xf_8808;
const HS_PHY_CTRL: usize = CORE + 0xf_8810;
const SS_PHY_CTRL: usize = CORE + 0xf_8830;

const RUN: u32 = 1 << 31;
const SOFT_RESET: u32 = 1 << 30;
const HALTED: u32 = 1 << 22;
const NO_INTERRUPT: u32 = 1 << 31;
/// Disconnect, reset, connected, erratic error, event overflow.
const EVENTS: u32 = 1 | 1 << 1 | 1 << 2 | 1 << 9 | 1 << 11;

// Endpoint commands.
const CONFIGURE: u32 = 1;
const RESOURCE: u32 = 2;
const STALL: u32 = 4;
const CLEAR_STALL: u32 = 5;
const START: u32 = 6;
const END: u32 = 8;
const START_CONFIG: u32 = 9;
const ACTIVE: u32 = 1 << 10;
const FORCE: u32 = 1 << 11;

// Hardware endpoints: 2 n for USB endpoint n towards the phone, 2 n + 1 from it.
const CONTROL_OUT: usize = 0;
const CONTROL_IN: usize = 1;
const OUT: usize = 2;
const IN: usize = 3;
const ENDPOINTS: usize = 4;

// The memory block shared with the controller.
const RING: usize = 0;
const RING_SIZE: usize = 4096;
const TRBS: usize = 0x1000;
const CONTROL_OUT_BUFFER: usize = 0x2000;
const CONTROL_IN_BUFFER: usize = 0x3000;
const IN_BUFFER: usize = 0x4000;
const OUT_BUFFER: usize = 0x10_0000;
/// The longest transfer towards the phone.
pub const CHUNK: usize = 0x10_0000;
/// Replies stay below one packet, so each is a whole transfer by itself.
pub const REPLY: usize = 256;
/// The longest piece of a file towards the computer, in whole packets.
pub const SEND: usize = 0x8_0000;
const _: () = assert!(IN_BUFFER + SEND <= OUT_BUFFER);
const SEND_MS: u64 = 5000;

/// What went wrong, with the register that shows it.
#[derive(Clone, Copy)]
pub struct Fault(pub &'static str, pub u32);

fn read(register: usize) -> u32 {
    // SAFETY: called with the registers above only, mapped as Device memory.
    unsafe { (register as *const u32).read_volatile() }
}

fn write(register: usize, value: u32) {
    // SAFETY: as `read`. The barrier puts what the controller will read into
    // memory before the write that tells it to.
    unsafe {
        asm!("dsb sy", options(nostack));
        (register as *mut u32).write_volatile(value);
    }
}

fn change(register: usize, clear: u32, set: u32) {
    write(register, read(register) & !clear | set);
}

fn until(register: usize, mask: u32, value: u32, ms: u64) -> bool {
    let start = now_ms();
    while read(register) & mask != value {
        if now_ms() - start > ms {
            return false;
        }
    }
    true
}

/// Whether the bootloader left the port switched on. Without its clocks, even
/// reading the controller's registers would hang the phone.
fn check_power() -> Result<(), Fault> {
    let power = read(POWER);
    log!("usb power {power:#x} clocks {:x?}", CLOCKS.map(read));
    if power >> 31 == 0 {
        return Err(Fault("the USB port has no power", power));
    }
    for clock in CLOCKS.map(read) {
        if clock >> 31 != 0 {
            return Err(Fault("a clock of the USB port is off", clock));
        }
    }
    Ok(())
}

/// Starts the PHY from cold, unless it still runs. Until its clock is there,
/// the controller takes commands but never ends them.
fn start_phy() -> Result<(), Fault> {
    let status = read(PHY_STATUS);
    log!("usb phy {status:#x}");
    if status & PHY_READY != 0 {
        return Ok(());
    }
    change(PHY_RESET, 0, 1);
    hw::wait_ms(1);
    change(PHY_RESET, 1, 0);
    hw::wait_ms(1);
    for (value, register) in PHY_SETTINGS {
        write(PHY + register, value);
    }
    let ready = until(PHY_STATUS, PHY_READY, PHY_READY, 20);
    let status = read(PHY_STATUS);
    log!("usb phy started: {status:#x} {:#x}", read(PHY + 0x210));
    if ready {
        Ok(())
    } else {
        Err(Fault("the USB PHY does not start", status))
    }
}

/// Lets the controller use memory at the addresses it is given. Keeps an entry
/// the firmware left if it does that already; else uses a context bank that
/// nothing else uses, with translation off. (On Qualcomm's SMMU a plain
/// "bypass" entry cannot be written: the hypervisor turns it into "refuse".)
fn open_smmu() -> Result<(), Fault> {
    let (id0, id1, id2) = (read(SMMU + 0x20), read(SMMU + 0x24), read(SMMU + 0x28));
    let control = read(SMMU);
    log!("smmu {control:#x} ids {id0:#x} {id1:#x} {id2:#x}");
    if control & 1 != 0 {
        return Ok(()); // it is off and lets everything through
    }
    let groups = (id0 as usize & 0xff).min(128);
    let banks = id1 as usize & 0xff;
    let pages = 2usize << (id1 >> 28 & 7);
    let known = id0 >> 30 & 1 != 0 && id2 >> 12 & 1 != 0 && id1 >> 31 == 0;
    if !known || groups == 0 || !(2..=128).contains(&banks) || (pages + banks) * 4096 > SMMU_SIZE {
        return Err(Fault("the SMMU is not the expected one", id1));
    }
    let entry = |n: usize| SMMU + 0x800 + 4 * n;
    let route = |n: usize| SMMU + 0xc00 + 4 * n;
    let bank_control = |n: usize| SMMU + (pages + n) * 4096;

    let (mut ours, mut free, mut used) = (None, None, 0u128);
    for n in 0..groups {
        let e = read(entry(n));
        if e >> 31 == 0 {
            free = Some(n);
            continue;
        }
        let r = read(route(n));
        if (e ^ STREAM) & !(e >> 16) & 0x7fff == 0 {
            log!("smmu entry {n} is ours: {e:#x} -> {r:#x}");
            if ours.replace((n, r)).is_some() {
                return Err(Fault("two SMMU entries for USB", e));
            }
        }
        if r >> 16 & 3 == 0 {
            used |= 1 << (r & 0x7f);
        }
    }
    if let Some((_, r)) = ours {
        let bank = r as usize & 0xff;
        let open = match r >> 16 & 3 {
            0 => bank < banks && read(bank_control(bank)) & 1 == 0,
            kind => kind == 1,
        };
        if open {
            return Ok(());
        }
    }
    let slot = match (ours, free) {
        (Some((n, _)), _) | (None, Some(n)) => n,
        _ => return Err(Fault("no free SMMU entry", id0)),
    };
    let Some(bank) = (0..banks)
        .rev()
        .find(|&n| used >> n & 1 == 0 && read(bank_control(n)) & 1 == 0)
    else {
        return Err(Fault("no free SMMU bank", id1));
    };
    log!("smmu entry {slot} -> bank {bank}");
    let set = |register: usize, value: u32| {
        write(register, value);
        match read(register) {
            found if found == value => Ok(()),
            found => Err(Fault("the SMMU did not take a setting", found)),
        }
    };
    set(bank_control(bank), 0)?;
    set(SMMU + 0x1800 + 4 * bank, 1)?; // 64-bit addresses
    set(SMMU + 0x1000 + 4 * bank, 1 << 16)?; // stage 1 only
    set(route(slot), bank as u32)?;
    if ours.is_none() {
        set(entry(slot), 1 << 31 | STREAM)?;
    }
    Ok(())
}

const DEVICE: [u8; 18] = [
    18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x09, 0x12, 0x01, 0x00, 0x00, 0x01, 1, 2, 3, 1,
];
const QUALIFIER: [u8; 10] = [10, 6, 0x00, 0x02, 0, 0, 0, 64, 1, 0];
/// The name `fastboot -s` takes: unlike any real bootloader's.
const SERIAL: &str = "bmllm-fajita";
const NAMES: [&str; 3] = ["baremetal.llm", "OnePlus 6T on bare metal", SERIAL];

/// One interface with fastboot's numbers and two bulk endpoints.
fn configuration(kind: u8, packet: u16) -> [u8; 32] {
    let [low, high] = packet.to_le_bytes();
    #[rustfmt::skip]
    let bytes = [
        9, kind, 32, 0, 1, 1, 0, 0x80, 250, // 500 mA from the computer
        9, 4, 0, 0, 2, 0xff, 0x42, 0x03, 0,
        7, 5, 0x01, 2, low, high, 0,
        7, 5, 0x81, 2, low, high, 0,
    ];
    bytes
}

/// Where a control transfer stands: what it waits for, or what is under way.
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Setup,
    DataWanted(u32),
    Data,
    StatusOutWanted,
    StatusInWanted,
    Status,
}

pub struct Usb {
    memory: usize,
    busy: [bool; ENDPOINTS],
    resource: [u32; ENDPOINTS],
    stage: Stage,
    event: usize,
    packet: u32,
    configured: bool,
    /// Length of the transfer towards the phone that is under way.
    wanted: usize,
    received: Option<usize>,
    /// The computer's program started over since its last command: replies to
    /// that command would confuse the next.
    restarted: bool,
    fault: Option<Fault>,
    /// When the transfer towards the phone began, and how long all took.
    began_us: u64,
    wire_us: u64,
}

impl Usb {
    /// Takes over the port. `memory` is a 2 MB block below 4 GB, mapped
    /// uncached, that nothing else uses. `step` is told before each act that
    /// could restart the phone.
    pub fn new(memory: usize, step: &mut dyn FnMut(&str)) -> Result<Self, Fault> {
        step("checking the USB port's power");
        check_power()?;
        step("waking the USB PHY");
        start_phy()?;
        step("giving USB its memory (SMMU)");
        open_smmu()?;
        let mut usb = Self {
            memory,
            busy: [false; ENDPOINTS],
            resource: [0; ENDPOINTS],
            stage: Stage::Setup,
            event: 0,
            packet: 512,
            configured: false,
            wanted: 0,
            received: None,
            restarted: false,
            fault: None,
            began_us: 0,
            wire_us: 0,
        };
        step("starting the USB controller");
        log!(
            "usb id {:#x} GCTL {:#x} DCFG {:#x} DCTL {:#x} DSTS {:#x} PHYCFG {:#x} params {:#x} {:#x} wrapper {:#x} {:#x} {:#x}",
            read(GSNPSID), read(GCTL), read(DCFG), read(DCTL), read(DSTS), read(GUSB2PHYCFG),
            read(GHWPARAMS1), read(GHWPARAMS3), read(GENERAL_CFG), read(HS_PHY_CTRL), read(SS_PHY_CTRL)
        );
        usb.set_up()?;
        step("connecting to the computer");
        change(DCTL, 0, RUN);
        Ok(usb)
    }

    /// From any state to ready, but not yet on the bus.
    fn set_up(&mut self) -> Result<(), Fault> {
        let id = read(GSNPSID);
        if !matches!(id >> 16, 0x5533 | 0x3331) {
            return Err(Fault("no USB controller answers", id));
        }
        let rings = (read(GHWPARAMS1) >> 15 & 0x3f) as usize;
        if !(1..=32).contains(&rings) {
            return Err(Fault("unexpected USB controller", read(GHWPARAMS1)));
        }
        // It halts only when nobody has events left to take.
        change(DCTL, RUN, 0);
        let start = now_ms();
        while read(DSTS) & HALTED == 0 {
            for ring in 0..rings {
                let count = GEVNTCOUNT + 16 * ring;
                write(count, read(count) & 0xfffc);
            }
            if now_ms() - start > 100 {
                return Err(Fault("the USB controller does not halt", read(DSTS)));
            }
        }
        // There is no USB 3 PHY on this phone, so its clock comes from the
        // USB 2 one. Without a clock there, the reset below never ends.
        if read(GENERAL_CFG) & 1 == 0 {
            change(GENERAL_CFG, 0, 1 << 8);
            hw::wait_ms(1);
            change(GENERAL_CFG, 0, 1 | 1 << 3);
            hw::wait_ms(1);
            change(GENERAL_CFG, 1 << 8, 0);
        }
        change(DCTL, RUN, SOFT_RESET);
        if !until(DCTL, SOFT_RESET, 0, 200) {
            return Err(Fault("the USB controller does not reset", read(DCTL)));
        }

        write(DEVTEN, 0);
        write(DALEPENA, 0);
        for ring in 0..rings {
            write(GEVNTSIZ + 16 * ring, NO_INTERRUPT);
            let count = GEVNTCOUNT + 16 * ring;
            write(count, read(count) & 0xfffc);
        }
        for at in (0..CONTROL_OUT_BUFFER).step_by(8) {
            // SAFETY: inside the block, which is ours; the controller is reset.
            unsafe { ((self.memory + at) as *mut u64).write_volatile(0) };
        }
        change(GCTL, 3 << 12 | 1 << 1, 2 << 12); // a device, not a host
        change(DCFG, 7 | 0x7f << 3 | 1 << 22, 0); // high speed, address 0
                                                  // This chip needs the PHY kept awake (two "quirks" in Linux's tree).
        change(GUSB2PHYCFG, 1 << 6 | 1 << 8, 0);
        // The controller connects only when it is told that the cable is in.
        change(HS_PHY_CTRL, 0, 1 << 20 | 1 << 28);
        change(SS_PHY_CTRL, 0, 1 << 24);

        write(GEVNTADRLO, (self.memory + RING) as u32);
        write(GEVNTADRHI, 0);
        write(GEVNTSIZ, RING_SIZE as u32 | NO_INTERRUPT);
        write(GEVNTCOUNT, 0);
        write(DEVTEN, EVENTS);
        self.event = 0;
        self.busy = [false; ENDPOINTS];
        self.stage = Stage::Setup;
        self.configured = false;
        self.received = None;
        self.restarted = true;
        self.packet = 512;

        self.command(CONTROL_OUT, START_CONFIG, [0; 3])?;
        for ep in 0..ENDPOINTS {
            self.configure(ep, false)?;
            self.command(ep, RESOURCE, [1, 0, 0])?;
        }
        write(DALEPENA, 0b11);
        Ok(())
    }

    /// Leaves the bus, so that the computer sees the phone go.
    pub fn stop(&mut self) {
        change(DCTL, RUN, 0);
        let start = now_ms();
        while read(DSTS) & HALTED == 0 && now_ms() - start < 100 {
            write(GEVNTCOUNT, read(GEVNTCOUNT) & 0xfffc);
        }
    }

    fn command(&mut self, ep: usize, command: u32, p: [u32; 3]) -> Result<u32, Fault> {
        let at = 16 * ep;
        write(DEPCMDPAR0 + at, p[0]);
        write(DEPCMDPAR1 + at, p[1]);
        write(DEPCMDPAR2 + at, p[2]);
        write(DEPCMD + at, command | ACTIVE);
        let done = until(DEPCMD + at, ACTIVE, 0, 100);
        let result = read(DEPCMD + at);
        if !done || result >> 12 & 0xf != 0 {
            log!(
                "usb endpoint {ep} command {command:#x} -> {result:#x} phy {:#x} DSTS {:#x} PHYCFG {:#x}",
                read(PHY_STATUS), read(DSTS), read(GUSB2PHYCFG)
            );
            return Err(Fault("a USB endpoint refused a command", result));
        }
        Ok(result)
    }

    fn configure(&mut self, ep: usize, modify: bool) -> Result<(), Fault> {
        let (kind, packet) = if ep < OUT { (0, 64) } else { (2, self.packet) };
        let fifo = if ep & 1 != 0 { ep as u32 >> 1 } else { 0 };
        let p0 = kind << 1 | packet << 3 | fifo << 17 | u32::from(modify) << 31;
        // Tell when a transfer is complete and when the computer waits for one.
        let p1 = 1 << 8 | 1 << 10 | (ep as u32) << 25;
        self.command(ep, CONFIGURE, [p0, p1, 0]).map(|_| ())
    }

    fn start(&mut self, ep: usize, buffer: usize, len: usize, kind: TrbType) -> Result<(), Fault> {
        let at = self.memory + TRBS + 64 * ep;
        let trb = Trb::new((self.memory + buffer) as u64, len as u32, kind);
        for (i, word) in [trb.bpl, trb.bph, trb.size, trb.ctrl]
            .into_iter()
            .enumerate()
        {
            // SAFETY: this endpoint's slot in the block; it is not busy.
            unsafe { ((at + 4 * i) as *mut u32).write_volatile(word) };
        }
        let result = self.command(ep, START, [0, at as u32, 0])?;
        self.resource[ep] = result >> 16 & 0x7f;
        self.busy[ep] = true;
        Ok(())
    }

    fn end(&mut self, ep: usize) -> Result<(), Fault> {
        if core::mem::take(&mut self.busy[ep]) {
            self.command(ep, END | FORCE | self.resource[ep] << 16, [0; 3])?;
            hw::wait_ms(1);
        }
        Ok(())
    }

    fn end_bulk(&mut self) -> Result<(), Fault> {
        self.restarted = true;
        self.received = None;
        self.end(OUT)?;
        self.end(IN)
    }

    fn wait_for_setup(&mut self) -> Result<(), Fault> {
        self.end(CONTROL_OUT)?;
        self.stage = Stage::Setup;
        self.start(CONTROL_OUT, CONTROL_OUT_BUFFER, 8, TrbType::ControlSetup)
    }

    fn refuse(&mut self) -> Result<(), Fault> {
        self.command(CONTROL_OUT, STALL, [0; 3])?;
        self.wait_for_setup()
    }

    /// Takes what the controller has to say. Everything else calls this.
    fn poll(&mut self) {
        for _ in 0..64 {
            if read(GEVNTCOUNT) & 0xfffc == 0 {
                return;
            }
            // SAFETY: a barrier. The controller counts an event after it has
            // written it and the data it is about: read them in that order.
            unsafe { asm!("dsb sy", options(nostack)) };
            // SAFETY: inside the ring, which the controller has written here.
            let raw = unsafe { ((self.memory + RING + self.event) as *const u32).read_volatile() };
            self.event = (self.event + 4) % RING_SIZE;
            write(GEVNTCOUNT, 4);
            let result = match Event::decode(raw) {
                Event::Device(e) => match e.kind {
                    DeviceEventKind::Reset => self.bus_reset(),
                    DeviceEventKind::ConnectDone => self.connected(),
                    DeviceEventKind::Overflow => Err(Fault("USB events were lost", raw)),
                    DeviceEventKind::Disconnect => {
                        self.configured = false;
                        self.end_bulk()
                    }
                    _ => Ok(()),
                },
                Event::Endpoint(e) if usize::from(e.endpoint) < ENDPOINTS => {
                    let ep = usize::from(e.endpoint);
                    match e.kind {
                        EndpointEventKind::XferComplete => {
                            self.complete(ep, e.status & EP_STATUS_BUS_ERROR != 0)
                        }
                        EndpointEventKind::XferNotReady if ep < OUT => {
                            self.computer_waits(ep, e.status & 3)
                        }
                        _ => Ok(()),
                    }
                }
                _ => Ok(()),
            };
            if let Err(fault) = result {
                self.fault = Some(fault);
                return;
            }
        }
    }

    fn bus_reset(&mut self) -> Result<(), Fault> {
        self.configured = false;
        self.end_bulk()?;
        self.end(CONTROL_IN)?;
        // One that waits for a setup packet keeps waiting.
        if self.stage != Stage::Setup {
            self.end(CONTROL_OUT)?;
        }
        self.stage = Stage::Setup;
        write(DALEPENA, 0b11);
        change(DCFG, 0x7f << 3, 0);
        Ok(())
    }

    fn connected(&mut self) -> Result<(), Fault> {
        self.packet = match read(DSTS) & 7 {
            0 => 512,
            1 | 2 => 64,
            other => return Err(Fault("unexpected USB speed", other)),
        };
        for ep in 0..ENDPOINTS {
            self.configure(ep, true)?;
        }
        if self.busy[CONTROL_OUT] {
            return Ok(());
        }
        self.wait_for_setup()
    }

    fn computer_waits(&mut self, ep: usize, what: u8) -> Result<(), Fault> {
        match (self.stage, ep, what) {
            (Stage::DataWanted(len), CONTROL_IN, EP_STATUS_CONTROL_DATA) => {
                self.stage = Stage::Data;
                self.start(ep, CONTROL_IN_BUFFER, len as usize, TrbType::ControlData)
            }
            (
                Stage::StatusOutWanted | Stage::DataWanted(_),
                CONTROL_OUT,
                EP_STATUS_CONTROL_STATUS,
            ) => {
                self.stage = Stage::Status;
                self.start(ep, CONTROL_OUT_BUFFER, 0, TrbType::ControlStatus3)
            }
            (Stage::StatusInWanted, CONTROL_IN, EP_STATUS_CONTROL_STATUS) => {
                self.stage = Stage::Status;
                self.start(ep, CONTROL_IN_BUFFER, 0, TrbType::ControlStatus2)
            }
            _ => Ok(()),
        }
    }

    fn complete(&mut self, ep: usize, bus_error: bool) -> Result<(), Fault> {
        if !self.busy[ep] {
            return Ok(());
        }
        let at = self.memory + TRBS + 64 * ep;
        // SAFETY: this endpoint's slot in the block.
        let [size, control] = [8, 12].map(|n| unsafe { ((at + n) as *const u32).read_volatile() });
        let trb = Trb {
            size,
            ctrl: control,
            ..Trb::default()
        };
        // News of an earlier transfer that was ended must not end this one.
        if ep >= OUT && trb.hwo() {
            return Ok(());
        }
        self.busy[ep] = false;
        match ep {
            OUT if bus_error => self.restarted = true,
            OUT => {
                self.wire_us += hw::now_us() - self.began_us;
                self.received = Some(self.wanted.saturating_sub(trb.residual() as usize));
            }
            IN => {}
            _ if trb.status() == TRB_STATUS_SETUP_PENDING => return self.wait_for_setup(),
            _ if bus_error => return self.refuse(),
            _ => match self.stage {
                Stage::Setup => return self.setup(),
                Stage::Data => self.stage = Stage::StatusOutWanted,
                Stage::Status => return self.wait_for_setup(),
                _ => return self.refuse(),
            },
        }
        Ok(())
    }

    /// Answers a request of the computer's USB system.
    fn setup(&mut self) -> Result<(), Fault> {
        // SAFETY: the setup packet the controller has just written.
        let raw = unsafe { ((self.memory + CONTROL_OUT_BUFFER) as *const u64).read_volatile() };
        let s = SetupPacket::parse(&raw.to_le_bytes());
        let mut reply = [0u8; 64];
        let mut put = |data: &[u8]| {
            reply[..data.len()].copy_from_slice(data);
            Some(data.len())
        };
        // `Some`: this many bytes of `reply` go back.
        let len = match (s.bm_request_type, s.b_request) {
            // GET_DESCRIPTOR
            (0x80, 6) => match s.w_value.to_be_bytes() {
                [1, 0] => put(&DEVICE),
                [2, 0] => put(&configuration(2, self.packet as u16)),
                [3, 0] => put(&[4, 3, 0x09, 0x04]),
                [3, n @ 1..=3] => {
                    let name = NAMES[usize::from(n) - 1].as_bytes();
                    let mut text = [0; 64];
                    text[0] = 2 + 2 * name.len() as u8;
                    text[1] = 3;
                    for (i, &c) in name.iter().enumerate() {
                        text[2 + 2 * i] = c;
                    }
                    put(&text[..2 + 2 * name.len()])
                }
                [6, 0] => put(&QUALIFIER),
                [7, 0] => put(&configuration(7, if self.packet == 512 { 64 } else { 512 })),
                _ => None,
            },
            (0x80..=0x82, 0) => put(&[0, 0]), // GET_STATUS
            (0x80, 8) => put(&[u8::from(self.configured)]),
            (0x81, 10) => put(&[0]), // GET_INTERFACE
            _ => None,
        };
        if let Some(len) = len {
            // No reply is a multiple of 64 bytes, so none needs an empty packet
            // to show where it ends.
            for (i, &b) in reply[..len].iter().enumerate() {
                // SAFETY: the control reply's part of the block, not in use.
                unsafe { ((self.memory + CONTROL_IN_BUFFER + i) as *mut u8).write_volatile(b) };
            }
            self.stage = Stage::DataWanted((len as u32).min(s.w_length.into()));
            return Ok(());
        }
        match (s.bm_request_type, s.b_request, s.w_value, s.w_length) {
            // SET_ADDRESS
            (0, 5, address @ 0..=127, 0) => change(DCFG, 0x7f << 3, u32::from(address) << 3),
            // SET_CONFIGURATION, SET_INTERFACE
            (0, 9, n @ 0..=1, 0) => self.set_configuration(n == 1)?,
            (1, 11, 0, 0) if self.configured => self.set_configuration(true)?,
            // CLEAR_FEATURE(ENDPOINT_HALT). fastboot on a Mac does this when it
            // starts. The data toggles start over with it, and a transfer that
            // was waiting may never complete.
            (2, 1, 0, 0) if matches!(s.w_index, 0x01 | 0x81) => {
                let ep = if s.w_index == 1 { OUT } else { IN };
                self.restarted = true;
                if ep == OUT {
                    self.received = None;
                }
                self.end(ep)?;
                self.command(ep, CLEAR_STALL, [0; 3])?;
            }
            _ => return self.refuse(),
        }
        self.stage = Stage::StatusInWanted;
        Ok(())
    }

    fn set_configuration(&mut self, on: bool) -> Result<(), Fault> {
        self.end_bulk()?;
        if on {
            self.configure(OUT, false)?;
            self.configure(IN, false)?;
        }
        write(DALEPENA, if on { 0b1111 } else { 0b11 });
        self.configured = on;
        Ok(())
    }

    /// Handles events; after a fault, leaves the bus for a second and starts
    /// over.
    pub fn care(&mut self) {
        hw::pet_watchdog();
        self.poll();
        if let Some(Fault(what, value)) = self.fault.take() {
            log!("usb fault: {what} {value:#x}");
            self.stop();
            hw::wait_ms(1000);
            match self.set_up() {
                Ok(()) => change(DCTL, 0, RUN),
                Err(fault) => self.fault = Some(fault),
            }
        }
    }

    /// How long the transfers towards the phone took since the last call.
    pub fn take_wire_us(&mut self) -> u64 {
        core::mem::take(&mut self.wire_us)
    }

    pub fn connected_to_computer(&self) -> bool {
        self.configured
    }

    /// The next bytes from the computer, at most `most` and `CHUNK`, within
    /// `ms`. In the middle of a file (`more`) also `None` if the computer
    /// started over.
    pub fn receive(&mut self, most: usize, ms: u64, more: bool) -> Option<&[u8]> {
        // The controller takes whole packets only.
        let len = most.min(CHUNK).next_multiple_of(512);
        let start = now_ms();
        loop {
            self.care();
            if more && self.restarted {
                return None;
            }
            if let Some(n) = self.received.take() {
                if !more {
                    self.restarted = false;
                }
                // SAFETY: the transfer is complete, and the next one starts
                // only after this borrow ends.
                return Some(unsafe {
                    core::slice::from_raw_parts((self.memory + OUT_BUFFER) as *const u8, n)
                });
            }
            if self.busy[OUT] && self.wanted != len {
                if let Err(fault) = self.end(OUT) {
                    self.fault = Some(fault);
                }
            }
            if self.configured && !self.busy[OUT] && self.fault.is_none() {
                self.wanted = len;
                self.began_us = hw::now_us();
                if let Err(fault) = self.start(OUT, OUT_BUFFER, len, TrbType::Normal) {
                    self.fault = Some(fault);
                }
            }
            if now_ms() - start >= ms {
                return None;
            }
        }
    }

    /// Sends at most `SEND` bytes. `false` if nobody took them. The computer
    /// must know the length already, or it must be less than a packet.
    pub fn send(&mut self, reply: &[u8]) -> bool {
        self.care();
        if self.restarted || !self.configured {
            return false;
        }
        let len = reply.len().min(SEND);
        // SAFETY: the reply's part of the block; no transfer uses it. The
        // SDM845 has both features `copy` needs.
        unsafe {
            let to = core::slice::from_raw_parts_mut((self.memory + IN_BUFFER) as *mut u8, len);
            hw::copy(&reply[..len], to, 0);
        }
        if let Err(fault) = self.start(IN, IN_BUFFER, len, TrbType::Normal) {
            self.fault = Some(fault);
            return false;
        }
        let start = now_ms();
        while self.busy[IN] && self.fault.is_none() {
            self.care();
            if now_ms() - start > SEND_MS {
                // Nobody reads: count it as gone until its next command.
                self.restarted = true;
                if let Err(fault) = self.end(IN) {
                    self.fault = Some(fault);
                }
                return false;
            }
        }
        !self.restarted
    }
}
