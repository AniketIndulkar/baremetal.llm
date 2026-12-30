#!/bin/bash
# Talks over USB to our own kernel (out/fajita-usb.img) while it runs on the phone:
#   phone.sh send MODEL.gguf     copies a model into the phone's memory and loads it (gone after a restart)
#   phone.sh sound [STEPS]       starts the sound processor with its own firmware; before send. 1 to 11 steps: to try
#   phone.sh ask "QUESTION"      the answer appears here and on the phone
#   phone.sh video FILE.mp4      the phone's screen during all questions since the last video, at its real speed
#   phone.sh hear [SECONDS]      as if VOLUME UP were held so long: writes down what is said and answers. After sound,
#                                and send of a model that hears and of its encoder file (mmproj)
#   phone.sh listen FILE.wav [INPUT [SECONDS [GAIN]]]   what a microphone hears; after sound. Inputs 1, 3, 4, 5
#   phone.sh clear               empties the screen and starts a new recording
#   phone.sh speed               clock, memory and temperature, only read
#   phone.sh step N              how fast the cores may go while a model works: 0 = 825 MHz; tried for a second
#   phone.sh log                 what the kernel wrote down
#   phone.sh restart             back to Android
# It names our kernel in every command, so nothing here ever reaches the phone's own bootloader or changes the phone.
set -euo pipefail
fb() { fastboot -s "${PHONE:-bmllm-fajita}" "$@"; }
case "${1:-}" in
send)
    [ -f "${2:-}" ] || { echo "no such file: ${2:-}"; exit 1; }
    said=$(mktemp); trap 'rm -f "$said"' EXIT
    fb stage "$2" 2>&1 | tee "$said"
    want=$(python3 -I -c 'import sys, zlib
c = 0
with open(sys.argv[1], "rb") as f:
    while b := f.read(1 << 24): c = zlib.crc32(b, c)
print(f"{c:08x}")' "$2")
    grep -q "crc32 $want" "$said" || { echo "The phone got something else than was sent (wanted crc32 $want). Send it again."; exit 1; }
    echo "The phone has the whole file, unchanged." ;;
sound)
    firmware=$(dirname "$0")/../../firmware/fajita/adsp; file=$(mktemp); trap 'rm -f "$file"' EXIT
    # The files as they are, one after the other, with a list in front (platform/fajita/src/adsp.rs).
    python3 -I -c 'import glob, struct, sys
names = sorted(glob.glob(sys.argv[1] + "/adsp.b??"))
if not names: sys.exit("no firmware in " + sys.argv[1])
parts = [(0xffff, open(sys.argv[1] + "/adsp.mdt", "rb").read())] + [(int(n[-2:]), open(n, "rb").read()) for n in names]
with open(sys.argv[2], "wb") as f:
    f.write(b"BMLLMDSP" + struct.pack("<II", int(sys.argv[3]), len(parts)))
    for n, b in parts: f.write(struct.pack("<II", n, len(b)))
    for n, b in parts: f.write(b)' "$firmware" "$file" "${2:-11}"
    fb stage "$file" ;;
ask) fb oem ask "${2:?a question}" ;;
hear) fb oem hear "${2:-5}" 2>&1 ;;
listen)
    sound=$(mktemp); trap 'rm -f "$sound"' EXIT
    fb oem listen "${3:-4}" "${4:-5}" "${5:-12}"
    fb get_staged "$sound"
    python3 -I -c 'import sys, wave
with wave.open(sys.argv[2], "wb") as w:
    w.setnchannels(1); w.setsampwidth(2); w.setframerate(48000)
    w.writeframes(open(sys.argv[1], "rb").read())' "$sound" "${2:?a file for the sound, such as out/heard.wav}" ;;
video)
    recording=$(mktemp); trap 'rm -f "$recording"' EXIT
    fb get_staged "$recording"
    python3 -I "$(dirname "$0")/video.py" "$recording" "${2:?a file for the video, such as out/answer.mp4}" ;;
clear) fb oem clear ;;
speed) fb oem speed ;;
step) fb oem step "${2:?a step, from 0}" ;;
log) fb oem log ;;
restart) fb reboot ;;
*) sed -n '2,12s/^# \{0,1\}//p' "$0"; exit 1 ;;
esac
