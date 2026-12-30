//! The WCD9340 audio codec of the OnePlus 6T, which its microphones are wired
//! to. Its registers are reached over the SLIMbus ([`crate::slim`]); a reset
//! line, a clock from the PMIC and a 1.8 V rail that is always on are all it
//! has besides. The order is that of Linux's `wcd934x` drivers, read as
//! documentation, and the pins and voltages are the 6T device tree's.

use lpass_dsp::dsp::Dsp;

use crate::adsp::{read32, write32, Phone};
use crate::hw::wait_ms;
use crate::log::log;
use crate::slim::{self, Bus};

/// GPIO 64, the codec's reset line, low while it is held in reset.
const RESET: usize = 0x0394_0000;
/// Its page, for the memory map.
pub const DEVICE: usize = RESET;

/// The codec, as its maker numbers it: the main part and its bus interface.
const MAIN: [u8; 6] = [0x00, 0x01, 0x50, 0x02, 0x17, 0x02];
const INTERFACE: [u8; 6] = [0x00, 0x00, 0x50, 0x02, 0x17, 0x02];

type Outcome<T> = Result<T, &'static str>;

/// A microphone: its input, the codec's voltage source that feeds it, and the
/// one of the four converters it goes to.
pub struct Mic {
    pub input: u8,
    bias: u16,
    converter: u8,
}
/// Those of the 6T (`qcom,audio-routing`). Input 2 is the headset's.
pub const MICS: [Mic; 4] = [
    Mic {
        input: 1,
        bias: 0x625,
        converter: 1,
    },
    Mic {
        input: 3,
        bias: 0x626,
        converter: 3,
    },
    Mic {
        input: 4,
        bias: 0x622,
        converter: 4,
    },
    Mic {
        input: 5,
        bias: 0x625,
        converter: 4,
    },
];
/// 2.7 V, in steps of 50 mV from 1 V.
const BIAS: u8 = 34;
/// The channel of the bus that carries the sound, and the port into it.
pub const CHANNEL: u8 = 128;
const PORT: u8 = 0;

/// The first of the three steps after the DSP's own, to try them one by one.
pub const FIRST: u8 = lpass_dsp::dsp::STEPS + 1;

pub struct Codec {
    bus: Bus,
    main: u8,
    interface: u8,
    /// The page of its registers that is in the window.
    page: Option<u8>,
    /// Sound goes over the bus.
    streams: bool,
    mic: Option<&'static Mic>,
}

/// Wakes the codec: steps [`FIRST`] to `last`. `None`: stopped before the end,
/// as asked, and all is off again.
pub fn start(dsp: &mut Dsp<Phone>, last: u8) -> Outcome<Option<Codec>> {
    log!("codec: about to ask the DSP for the bus's power");
    slim::power(dsp, true)?;
    slim::look();
    if last <= FIRST {
        slim::power_off(dsp);
        return Ok(None);
    }
    let bus = Bus::join().inspect_err(|_| slim::power_off(dsp))?;
    if last == FIRST + 1 {
        bus.leave();
        slim::power_off(dsp);
        return Ok(None);
    }
    let mut codec = Codec {
        bus,
        main: 0,
        interface: 0,
        page: None,
        streams: false,
        mic: None,
    };
    match codec.wake(dsp) {
        Ok(()) => Ok(Some(codec)),
        Err(why) => {
            codec.bus.state();
            codec.stop(dsp);
            Err(why)
        }
    }
}

impl Codec {
    /// Back into reset, and the bus given back.
    pub fn stop(self, dsp: &mut Dsp<Phone>) {
        reset_line(false);
        self.bus.leave();
        slim::power_off(dsp);
        if let Err(why) = dsp.hw().codec_clock(false) {
            log!("codec: {why}");
        }
    }

    fn wake(&mut self, dsp: &mut Dsp<Phone>) -> Outcome<()> {
        log!("codec: about to switch its clock on and take it out of reset");
        dsp.hw().codec_clock(true)?;
        reset_line(false);
        wait_ms(20);
        reset_line(true);
        wait_ms(20);
        self.main = self.find(MAIN)?;
        self.interface = self.find(INTERFACE)?;
        log!(
            "codec: at {:#x}, its interface at {:#x}",
            self.main,
            self.interface
        );
        let mut id = [0; 4];
        for (register, byte) in (0x21..).zip(&mut id) {
            *byte = self.read(register)?;
        }
        log!("codec: chip id {id:02x?}");
        if id[2..] != [0x08, 0x01] {
            return Err("not the expected codec");
        }
        self.power_up()
    }

    /// Its core, its bias and its clock.
    fn power_up(&mut self) -> Outcome<()> {
        for (register, value) in [(0x009, 0x01), (0x71b, 0x19), (0x71c, 0x15)] {
            self.write(register, value)?;
        }
        wait_ms(1);
        for (register, value) in [
            (0x011, 0x05),
            (0x011, 0x07),
            (0x009, 0x03),
            (0x009, 0x07),
            (0x011, 0x03),
        ] {
            self.write(register, value)?;
        }
        self.set(0x003, 0b11, 0b01)?; // 9.6 MHz inside
        self.set(0x601, 1 << 7, 1 << 7)?; // bias, and its quick charge
        self.set(0x601, 1 << 6, 1 << 6)?;
        wait_ms(1);
        self.set(0x601, 0b11 << 5, 0)?;
        self.set(0x711, 1 << 7, 1 << 7)?; // the clock: in, halved, used, on
        self.set(0x711, 0b11 << 4, 1 << 4)?;
        self.set(0x711, 1 << 1, 0)?;
        self.set(0x711, 1, 1)?;
        self.set(0xd42, 1, 1)?;
        self.set(0xd41, 1, 1)?;
        self.set(0x002, 0b11, 0)?;
        wait_ms(1);
        self.set(0x603, 1 << 7, 1 << 7)?;
        wait_ms(1);
        self.set(0x025, 0x1e, 0x10)?; // its fuses
        self.set(0x025, 1, 1)?;
        wait_ms(5);
        log!(
            "codec: bias {:#x} clock {:#x} fuses {:#x}",
            self.read(0x601)?,
            self.read(0x711)?,
            self.read(0x039)?
        );
        Ok(())
    }

    /// Sends the sound of `mic` over the bus, from now on. The DSP's port must
    /// be open. `gain`: 0 to 20, 1.5 dB each.
    pub fn listen(&mut self, mic: &'static Mic, gain: u8) -> Outcome<()> {
        let converter = |n: u8| 0x60d + u16::from(n);
        if let Some(old) = self.mic.take() {
            self.set(converter(old.converter), 1 << 7, 0)?;
            self.set(old.bias, 0b11 << 6, 0)?;
        }
        self.write(mic.bias, 1 << 6 | BIAS)?;
        wait_ms(1);
        if mic.converter == 4 {
            self.set(0x727, 1 << 7, u8::from(mic.input == 5) << 7)?;
        }
        // Holds the converter's input quiet until its bias has settled.
        let hold_at = converter(mic.converter.next_multiple_of(2));
        let hold = if mic.converter % 2 == 1 { 0x40 } else { 0x20 };
        self.set(hold_at, hold, hold)?;
        let control = converter(mic.converter);
        self.set(control, 1 << 7 | 0x1f, 1 << 7 | gain.min(20))?;
        // Filter 0: an analog input, that converter, not low power, 48 kHz, on.
        self.set(0xd1e, 0b11, 0b01)?;
        self.set(0xd1d, 0b111, mic.converter)?;
        self.set(0xa32, 1 << 7, 0)?;
        self.set(0xd3a, 0b11, 0b10)?;
        self.set(0xa31, 0x1f, 4)?;
        self.set(0xa31, 1 << 5, 1 << 5)?;
        self.set(0xa32, 0b11 << 5, 2 << 5)?; // nothing below 150 Hz
        self.set(0xa39, 1 << 1, 1 << 1)?;
        wait_ms(1);
        self.set(0xa39, 1 << 1, 0)?;
        self.write(0xa34, 0)?;
        if !self.streams {
            let port = u16::from(PORT);
            self.bus.write(self.interface, 0x900 + 4 * port, 1)?;
            self.bus.write(self.interface, 0x901 + 4 * port, 0)?;
            self.bus.write(self.interface, 0x850 + port, 0x05)?;
            self.bus.stream(self.main, PORT, CHANNEL)?;
            self.streams = true;
        }
        wait_ms(100);
        self.set(hold_at, hold, 0)?;
        self.mic = Some(mic);
        log!(
            "codec: input {}: bias {:#x} converter {:#x} filter {:#x} {:#x} port {:#x} {:#x}",
            mic.input,
            self.read(mic.bias)?,
            self.read(control)?,
            self.read(0xa31)?,
            self.read(0xa32)?,
            self.bus.read(self.interface, 0x850)?,
            self.bus.read(self.interface, 0x870)?
        );
        Ok(())
    }

    /// Changes the bits of `mask` in a register.
    fn set(&mut self, register: u16, mask: u8, value: u8) -> Outcome<()> {
        let old = self.read(register)?;
        self.write(register, old & !mask | value)
    }

    fn find(&mut self, device: [u8; 6]) -> Outcome<u8> {
        for _ in 0..20 {
            if let Some(address) = self.bus.address(device)? {
                return Ok(address);
            }
            wait_ms(20);
        }
        Err("the codec is not on the bus")
    }

    /// Registers are seen through a window of 256, whose first byte says
    /// which.
    fn window(&mut self, register: u16) -> Outcome<u16> {
        let [page, low] = register.to_be_bytes();
        if self.page != Some(page) {
            self.bus.write(self.main, 0x800, page)?;
            self.page = Some(page);
        }
        Ok(0x800 | u16::from(low))
    }

    pub fn read(&mut self, register: u16) -> Outcome<u8> {
        let at = self.window(register)?;
        self.bus.read(self.main, at)
    }

    pub fn write(&mut self, register: u16, value: u8) -> Outcome<()> {
        let at = self.window(register)?;
        self.bus.write(self.main, at, value)
    }
}

/// Drives the reset line: an output without pulls.
fn reset_line(high: bool) {
    write32(RESET + 4, u32::from(high) << 1);
    write32(RESET, 1 << 9);
    log!(
        "codec: reset line {high}: {:#x} {:#x}",
        read32(RESET),
        read32(RESET + 4)
    );
}
