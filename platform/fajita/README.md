# OnePlus 6T

A kernel for the OnePlus 6T (fajita, SDM845) that runs a language model in place of Android. It is a port of
[baremetal.llm](https://github.com/quanliew28/baremetal.llm) by quanliew28, whose inference engine it uses. It is not
part of that project, and its author has not checked it. Most of the code was written with Claude Code.

> **Use a phone you can afford to lose.** Unlocking the bootloader erases everything on it. The kernel changes clocks
> and power-related registers of one exact phone: never start it on another model, not even a OnePlus 6. It was tested
> on a single 6T with OxygenOS 11, and there is no warranty.

It runs from memory and has no storage code: a restart brings Android back. All four images below ran on the phone on
2026-12-29.

| Model on the phone | Reads | Writes |
|---|---|---|
| Stories15M, inside the kernel | 1454.5 tokens/s | 347.8 tokens/s |
| Stories15M, over USB | 1454.5 tokens/s | 301.0 tokens/s |
| Qwen3.5 0.8B (pure Q4_0), over USB | 21.5 tokens/s | 11.7 tokens/s |
| Qwen3.5 2B (pure Q4_0), over USB | 8.7 tokens/s | 5.4 tokens/s |
| Qwen3.5 4B (pure Q4_0), over USB | 3.4 tokens/s | 2.4 tokens/s |
| Qwen3.5 2B, fast cores at 1920 MHz | 17.3 tokens/s | 9.1 tokens/s |
| Qwen3.5 4B, fast cores at 1920 MHz | 7.0 tokens/s | 4.1 tokens/s (3.4 over 512 tokens) |

The rows without a clock ran at the bootloader's 825 MHz.

- **Stage 1** shows what it finds on the screen, counts down 60 s and restarts the phone. Outside its own memory it
  writes only the splash picture (`0x9d400000`) and the watchdog (`0x17980000`). MMU and caches stay off.
- **Stage 2** (`fajita.stage=2`) turns on the MMU and the caches, starts all eight cores and moves to the four fast
  ones. If the bootloader loaded a GGUF model as the ramdisk, it answers a question with it. It keeps a log at
  `0xac300000`, the memory Android reserves for that.
- **Stage 2 over USB** (`fajita.usb=1`) takes the model and the questions from a computer instead: the phone acts as a
  fastboot device named `bmllm-fajita`. It also touches the USB controller, its PHY and that PHY's reset, its SMMU
  entry, and one clock register (see "Clock and heat"). It reads the volume up button from the power chip. With the
  sound processor's firmware and a speech model it also listens: see "Talk to it".

## How it works

The path of a spoken question, and what each file does:

![Map of the kernel. Start: a computer sends it, then entry.S, main.rs and stage2.rs run. fastboot.rs waits for the button or the cable. Listen, think, show, then it waits again.](overview.svg)

## Try it

Developed on an Apple-silicon Mac; the test machine needs one, the rest was not tried elsewhere. You need Rust, `adb`,
`fastboot`, `ffmpeg` (only for videos), an unlocked OnePlus 6T, and two things that are not in this repository:

- `boot.img` and `dtbo.img` for fajita from [LineageOS](https://download.lineageos.org/devices/fajita/builds), in
  `firmware/fajita/` (or name another folder with `FAJITA_FIRMWARE`). The build takes the device tree from them.
  Nothing of LineageOS is installed on the phone.
- A model. Take a Qwen3.5 `Q4_0` GGUF file, such as those from [Unsloth](https://huggingface.co/unsloth), and make every
  matrix in it Q4_0. This costs some quality.

```sh
cargo run --release --manifest-path tools/to-q4-0/Cargo.toml -- Qwen3.5-2B-Q4_0.gguf models/Qwen3.5-2B-pureQ4_0.gguf
tools/fajita/build.sh
tools/fajita/boot.sh out/fajita-usb.img        # fastboot boot: from memory, nothing is flashed
tools/fajita/phone.sh send models/Qwen3.5-2B-pureQ4_0.gguf
tools/fajita/phone.sh ask "Can a phone work without an operating system?"
tools/fajita/phone.sh restart                  # back to Android
```

On a phone that has never run this, start with `out/fajita-first-boot.img`, then `out/fajita-stage2.img`.

## Talk to it

Hold volume up, speak, let go: the phone writes what it heard in yellow and the answer below it in white. The microphone
runs on the phone's own sound processor, and [LFM3-Omni 2B](https://huggingface.co/LiquidAI/LFM3-Omni-2B-GGUF) both understands the speech
and answers; there is no voice in reply yet. Four spoken questions were tried on the phone on
2026-12-30. The last, 2.3 s long, was written down 4.2 s after the button was let go, and its answer began after 5.1 s, at 5
to 6 tokens a second. A cable is needed only to start it. After 15 minutes without a question Android comes back.

You need two more things: the sound processor's firmware, which `firmware.py` takes out of LineageOS's zip for fajita, and
the model in two files, `LFM3-Omni-2B-Q4_0.gguf` and its encoders `mmproj-LFM3-Omni-2B-Q4_0.gguf` (`docs/lfm3/`). The
firmware is Qualcomm's: do not share it.

```sh
python3 -I tools/fajita/firmware.py lineage-22.2-...-fajita-signed.zip firmware/fajita/adsp
tools/fajita/boot.sh out/fajita-usb.img
tools/fajita/phone.sh sound                    # starts the sound processor and the microphone
tools/fajita/phone.sh send models/lfm3/LFM3-Omni-2B-Q4_0.gguf
tools/fajita/phone.sh send models/lfm3/mmproj-LFM3-Omni-2B-Q4_0.gguf
```

Then the screen says "hold VOLUME UP and speak". What is heard while the button is up is thrown away. The
recording is gone after a restart, but the log is not always: it holds questions and answers as token numbers, which anyone
with the model can read, in memory that Android may save as its last crash log. At most 30 seconds are taken.

How the sound gets there: the firmware checks the DSP's files and starts it; we speak to it through shared memory. It
powers the SLIMbus, over which the codec (WCD9340) sends the microphone's samples (`slim.rs`, `codec.rs`). The model
needs 16 kHz and a loud signal, so `voice.rs` converts and raises it. Of the four microphone inputs, 3 and 4 hear speech
when the phone lies on a table; 1 and 5 are silent. We use 4. The first quarter second after switching one on is a loud
pop, so it stays on.

## The tools

All are in `tools/fajita/`:

- `tools/fajita/build.sh` builds `out/fajita-first-boot.img` (stage 1), `out/fajita-stage2.img`,
  `out/fajita-stories.img` (stage 2 with Stories15M inside) and
  `out/fajita-usb.img`. Try them on a phone in this order. The third needs `models/stories15M-q4_0.gguf`, made by
  `tools/to-q4-0` from [stories15M](https://huggingface.co/ggml-org/tiny-llamas), and is left out without it. **Do not
  share the images:** they contain LineageOS's device tree, which has a licence of its own.
- `tools/fajita/test.sh [MODEL.gguf [ARGUMENTS]]` boots them on the Mac (Hypervisor.framework) and saves the screens
  and logs to `out/screens/`. The cores start as on the phone (EL1, MMU off, the phone's core ids, no dot product), and
  memory is missing where the phone's firmware keeps it, so a stray access is caught.
- `tools/fajita/test-usb.sh [MODEL.gguf]` does the same for the USB image, with a pretended controller (`usb.c`) and the
  real `fastboot`.
- `tools/fajita/phone.sh send MODEL.gguf`, `ask "QUESTION"`, `speed`, `log`, `restart` talk to the USB image on a phone.
- `tools/fajita/phone.sh sound` starts the sound processor. `hear SECONDS` does what holding the button does;
  `listen FILE.wav [INPUT [SECONDS [GAIN]]]` saves what one microphone hears.
- `tools/fajita/phone.sh video FILE.mp4` saves the screen during all questions since the last video, in one take
  (`phone.sh clear` empties it first). The kernel keeps every change with its
  time (`record.rs`), the computer fetches it with `fastboot get_staged`, and `video.py` plays it at its real speed.
- `tools/fajita/frame.py IN.mp4 OUT.mp4` draws the outline of a 6T around such a video.
- `tools/fajita/compare.sh MODEL.gguf` checks the last answer against macOS, token by token.

## Without dot product instructions

The SDM845's cores lack the `SDOT` instruction the engine's fast Q4_0 code relies on. `backends/aarch64/src/q4_nodot.rs`
is a replacement with exact, equal results. Tokens per second under Android 11 on the same phone (64-token prompt,
32 tokens written, median of 3 runs, 4 threads):

| Model | Writes, before | after | Reads, before | after |
|---|---|---|---|---|
| Qwen3.5 0.8B | 14.5 | 23.7 | 38.8 | 66.5 |
| Qwen3.5 2B | 5.5 | 11.8 | 14.1 | 25.0 |

## Boot arguments

`fajita.stage=2`, `fajita.hold=SECONDS`, `fajita.ask=Words_with_underscores`, `fajita.tokens=N`,
`fajita.seconds=N`, `fajita.usb=1`, `fajita.idle=SECONDS`, `fajita.test=fault|panic|hang|core`.

## What the bootloader wants (seen on OxygenOS 11, 34.J.62)

- A device tree with the names (`__symbols__`) that the phone's own overlay (`dtbo` partition) refers to. Without them it
  says OKAY and stays in its menu. The images therefore carry LineageOS's tree for this chip, and `bootimg.py load` merges
  the overlay by the same rules.
- One `fastboot boot` per start. A second one, after a refused one, fails with "Load Error": `fastboot reboot bootloader`
  first.
- `fastboot boot` works with Android's boot image in place, and the slot's tries stay at 6.

## Before the first boot on the phone

- The bootloader must be unlocked, which erases the phone.
- Use `fastboot boot`, never `fastboot flash`.
- After a watchdog reset a OnePlus may stop at "Qualcomm CrashDump Mode". Holding Power and Volume Up leaves it.

## What the test machine cannot show

The real bootloader, the real watchdog and panel, the caches as the bootloader leaves them, and entry at EL2 (the code
for it is copied from `kernel/`). Nor any speed: the Mac is much faster.

## USB: what the phone showed

- The bootloader leaves the port's power and clocks on but its PHY asleep (status `0x64`, ready bit 0 off). The PHY gives
  the controller its clock: without it, endpoint commands never end (`0x401`). `start_phy` resets the PHY and writes the
  settings from the phone's own device tree. If power or a clock were off, the screen would say so; switching those on is
  not written.
- The SMMU takes our entry for USB (stream 0x740).
- The wire carries 45 MB/s. Qwen 0.8B (436 MB) is ready after 17.5 s: 9.7 s on the wire, 5.1 s copying out of the uncached
  block, 2.6 s preparing. The copy loop is assembly because this target forbids unaligned accesses: the compiler had split
  it into single-byte loads, and loading took 102 s. `oem log` shows both times after every file.
- Models must be pure Q4_0 files. Others are refused after the transfer, and the kernel stays online.

A model inside the kernel must stay below about 80 MB: the hypervisor's memory follows.

## Clock and heat

The bootloader leaves the fast cores at step 0 of their table, 825 MHz. While a model works, `clock.rs` raises them to
step 13, 1920 MHz, and back afterwards. It writes one register, the wanted step (`0x17d46120`); the clock hardware sets
the voltage. The small cores and the L3 cache stay as they are: for their top steps Android also raises a shared supply.
Every 10 ms it reads the eight core sensors: from 75 degrees C the clock goes down, from 85, or if a sensor is silent, to
step 0 until all are below 60. This runs where the watchdog is fed, so a kernel that stops looking is restarted.

Qwen3.5 2B on the phone (2026-12-29), short answers one after the other:

| MHz | Reads | Writes | Hottest core |
|---|---|---|---|
| 825 | 8.7 | 5.4 | 46 |
| 1209 | 12.4 | 7.4 | 51 |
| 1459 | 14.4 | 8.2 | 55 |
| 1689 | 16.0 | 8.8 | 59 |
| 1920 | 17.3 | 9.1 | 63 |
| 2169 | 18.3 | 9.2 | 69 |
| 2400 | 17.7 | 8.7 | 71 |
| 2649 | 16.3 | 7.9 | 73 |

Why it gets slower above 2169 MHz, and why long answers slow down without `clock.rs` lowering anything, is not known yet;
the chip's own power limits are a guess. The screen shows the clock that was asked for. `phone.sh step N` tries another
one; it measures one core's real clock for a second. Android writes 11.8 tokens/s with 2B. Four cores read 11.4 GB/s from memory.

## Still missing

Charging, the battery's temperature, and the clocks of the memory and the L3 cache. Without a command for 15 minutes the USB
image restarts the phone.
