#!/bin/bash
# Builds four images in out/ and never talks to a phone:
#   fajita-first-boot.img   stage 1
#   fajita-stage2.img       the same kernel, told to go on
#   fajita-stories.img      stage 2 with the tiny story model inside
#   fajita-usb.img          stage 2 that takes a model and questions over USB (see phone.sh)
# Needs LineageOS's boot.img and dtbo.img for fajita in firmware/fajita/ (platform/fajita/README.md says why).
set -euo pipefail
P=$(cd "$(dirname "$0")/../.." && pwd -P)
cd "$P/platform/fajita"
host=$(rustc -vV | sed -n 's/^host: //p')
pack() { # name, model, arguments
    BMLLM_MODEL=$2 cargo build --release --locked
    "$(rustc --print sysroot)"/lib/rustlib/"$host"/bin/llvm-objcopy -O binary $elf target/Image
    python3 -I "$P/tools/fajita/bootimg.py" pack target/Image "$P/out/$1.img" --cmdline "$3"
}
elf=target/aarch64-unknown-none/release/bmllm-fajita
mkdir -p "$P/out"
stories=$P/models/stories15M-q4_0.gguf
if [ -f "$stories" ]; then pack fajita-stories "$stories" fajita.stage=2; else echo "no $stories: fajita-stories.img left out"; fi
pack fajita-first-boot "" ""
pack fajita-stage2 "" fajita.stage=2
pack fajita-usb "" "fajita.stage=2 fajita.usb=1"
