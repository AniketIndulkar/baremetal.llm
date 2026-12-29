#!/bin/bash
# Talks over USB to our own kernel (out/fajita-usb.img) while it runs on the phone:
#   phone.sh send MODEL.gguf     copies a model into the phone's memory and loads it (gone after a restart)
#   phone.sh ask "QUESTION"      the answer appears here and on the phone
#   phone.sh video FILE.mp4      the phone's screen during all questions since the last video, at its real speed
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
ask) fb oem ask "${2:?a question}" ;;
video)
    recording=$(mktemp); trap 'rm -f "$recording"' EXIT
    fb get_staged "$recording"
    python3 -I "$(dirname "$0")/video.py" "$recording" "${2:?a file for the video, such as out/answer.mp4}" ;;
clear) fb oem clear ;;
speed) fb oem speed ;;
step) fb oem step "${2:?a step, from 0}" ;;
log) fb oem log ;;
restart) fb reboot ;;
*) sed -n '2,11s/^# \{0,1\}//p' "$0"; exit 1 ;;
esac
