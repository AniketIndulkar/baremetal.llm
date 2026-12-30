//! What the phone hears: the audio DSP, the codec and one microphone, open
//! from the moment they are started. What nobody asked for is thrown away.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use inference_core::audio;
use lpass_dsp::audio::{Audio, CaptureConfig, Event, RATE};
use pcm::resample::{Method, Resampler};
use platform_qemu_virt::fdt::MemoryRegion;

use crate::adsp::{self, Adsp};
use crate::codec::{self, Codec};
use crate::hw::{now_ms, pet_watchdog};
use crate::log::log;

/// The microphone that hears best on a table, and its gain in steps of 1.5 dB.
pub const INPUT: u32 = 4;
pub const GAIN: u32 = 12;
/// How long somebody may speak. The model takes a minute at most.
pub const SECONDS: usize = 30;
/// Samples a second, as they are recorded.
const HZ: usize = RATE as usize;
/// The loudest sample the model gets, and the most that is done for it.
const LOUD: f32 = 0.5;
const MOST_GAIN: f32 = 32.0;

pub struct Voice {
    sound: Adsp,
    codec: Option<Codec>,
    /// The DSP gives us what the microphone hears.
    open: bool,
}

/// The sound processor as it is after a start, and what went wrong with the
/// microphone, if anything did.
pub type Started = (Option<Voice>, Result<(), &'static str>);

impl Voice {
    /// Does as many steps as `file` asks for.
    pub fn start(file: &[u8], reserved: &[MemoryRegion]) -> Result<Started, String> {
        let sound = adsp::from_file(file, reserved).map_err(|e| {
            log!("FAILED at step {}: {}", e.step, e.why);
            format!("step {}: {}", e.step, e.why)
        })?;
        let Some(sound) = sound else {
            log!("those steps went well");
            return Ok((None, Ok(())));
        };
        let mut voice = Voice {
            sound,
            codec: None,
            open: false,
        };
        log!("sound processor up");
        for s in voice.sound.transport().servers() {
            log!("service {:#x} instance {:#x}", s.service, s.instance);
        }
        let microphone = voice.open(adsp::last_step(file));
        if let Err(why) = microphone {
            log!("FAILED {why}");
        }
        Ok((Some(voice), microphone))
    }

    /// The steps after the DSP's: the codec, then the microphone.
    fn open(&mut self, last: u8) -> Result<(), &'static str> {
        if last < codec::FIRST {
            return Ok(());
        }
        self.codec = codec::start(self.sound.transport(), last)?;
        if self.codec.is_none() {
            return Ok(());
        }
        let config = CaptureConfig {
            port: CaptureConfig::SLIMBUS_0_TX,
            channels: 1,
            mask: 1 << (codec::CHANNEL - 128),
        };
        let ticket = self.sound.open_capture(config).map_err(|e| {
            log!("capture: {e:?}");
            "the DSP takes no recording now"
        })?;
        // Bounded: every command in it has a time limit of its own.
        let opened = loop {
            pet_watchdog();
            self.sound.poll(now_ms());
            match self.sound.next_event() {
                Some(Event::Done { ticket: t, result }) if t == ticket => break result,
                Some(Event::Dead) => return Err("the DSP gave up"),
                _ => {}
            }
        };
        opened.map_err(|e| {
            log!("capture: {e:?}");
            "the DSP does not open its port"
        })?;
        self.open = true;
        self.choose(INPUT, GAIN)
    }

    /// False: the DSP does not stop.
    pub fn stop(mut self) -> bool {
        if let Some(codec) = self.codec {
            codec.stop(self.sound.transport());
        }
        adsp::stop(self.sound)
    }

    pub fn hears(&self) -> bool {
        self.open
    }

    /// Listens to another microphone.
    pub fn choose(&mut self, input: u32, gain: u32) -> Result<(), &'static str> {
        let codec = self.codec.as_mut().filter(|_| self.open);
        let codec = codec.ok_or("the microphone is not on")?;
        let mic = codec::MICS.iter().find(|m| u32::from(m.input) == input);
        let mic = mic.ok_or("there are the inputs 1, 3, 4 and 5")?;
        codec.listen(mic, gain.min(20) as u8)
    }

    /// To be called often.
    pub fn poll(&mut self) {
        self.sound.poll(now_ms());
        while let Some(event) = self.sound.next_event() {
            match event {
                // Nobody read for a while, as nobody had asked for it.
                Event::Overrun | Event::Underflow => {}
                Event::Dead => {
                    log!("sound: the DSP gave up");
                    self.open = false;
                }
                other => log!("sound: {other:?}"),
            }
        }
    }

    /// Adds what was heard since the last time to `heard`; the loudest of it.
    pub fn read(&mut self, heard: &mut Vec<i16>) -> Option<u16> {
        self.poll();
        let before = heard.len();
        let mut part = [0; 960];
        loop {
            match self.sound.read(&mut part) {
                0 => break,
                n => heard.extend_from_slice(&part[..n]),
            }
        }
        heard[before..].iter().map(|s| s.unsigned_abs()).max()
    }

    /// Forgets what was heard so far.
    pub fn discard(&mut self) {
        self.poll();
        while self.sound.read(&mut [0; 960]) > 0 {}
    }
}

/// Whether that is more than a tap on the button.
pub fn enough(heard: &[i16]) -> bool {
    heard.len() > HZ / 4
}

/// Whether there is room for more.
pub fn full(heard: &[i16]) -> bool {
    heard.len() >= SECONDS * HZ
}

/// The recording as the model wants it: 16 kHz, and as loud as a sound file.
pub fn for_model(heard: &[i16]) -> Result<Vec<f32>, &'static str> {
    let mut resampler = Resampler::new(RATE, audio::RATE as u32, Method::Sinc)
        .map_err(|_| "the recording cannot be converted")?;
    let mut out = Vec::with_capacity(heard.len() / 3 + 1);
    for part in heard.chunks(960) {
        pet_watchdog();
        let mut samples = [0.0; 960];
        let n = pcm::convert::i16_to_f32(part, &mut samples);
        resampler.process(&samples[..n], |s| out.push(s));
    }
    resampler.finish(|s| out.push(s));
    let loudest = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let gain = (LOUD / loudest.max(1e-6)).min(MOST_GAIN);
    log!(
        "heard {} ms, peak {} of 32768, made {} times louder",
        heard.len() * 1000 / HZ,
        (loudest * 32768.0) as u32,
        gain as u32
    );
    out.iter_mut().for_each(|s| *s *= gain);
    out.truncate(audio::MAX_SAMPLES);
    Ok(out)
}
