#!/bin/bash
# Boots out/fajita-usb.img in the test machine with a pretended USB port (usb.c) and drives it with the real fastboot,
# in every state the phone may be in and with everything a computer may do wrong. Never talks to a phone.
# test-usb.sh [MODEL.gguf] also sends that model and has it answer the usual question (out/screens/usb-model.log).
set -uo pipefail
P=$(cd "$(dirname "$0")/../.." && pwd -P); cd "$P"
T=$(mktemp -d); trap 'kill $(jobs -p) 2>/dev/null; rm -rf "$T"' EXIT
clang -O1 -Wall -Werror -framework Hypervisor tools/fajita/vm.c -o "$T/vm" || exit 1
codesign -s - --entitlements tools/fajita/vm.entitlements -f "$T/vm" 2>/dev/null
small=models/stories15M-q4_0.gguf opening="Once upon a time, a little phone woke up without its system."
story="It was very sad because"
head -c 3000000 /dev/urandom > "$T/bad.gguf"

# Stops a command after some seconds, with everything it started: a fastboot left behind would wait for ever.
limit() {
    perl -e '$t = shift; $p = fork // die; if (!$p) { setpgrp; exec @ARGV or exit 127 }
        $SIG{ALRM} = sub { print "stopped after $t s\n"; kill TERM => -$p }; $| = 1; alarm $t; waitpid $p, 0; exit($? ? 1 : 0)' "$@"
}
alive() { kill -0 "$vm" 2>/dev/null || { echo "the test machine has stopped"; return 1; }; }
fb() { alive && limit 30 fastboot -s "$PHONE" "$@" 2>&1; }
phone() { alive && limit 60 tools/fajita/phone.sh "$@" 2>&1; }
expect() { # what, wanted text, text
    grep -qF -- "$2" <<<"$3" || { echo "FAIL $1: wanted '$2', got: $(tail -c 300 <<<"$3")"; bad=1; }
}
boot() { # name, port, variant, extra arguments
    export PHONE=tcp:localhost:$2; bad=0 name=$1
    python3 -I tools/fajita/bootimg.py load out/fajita-usb.img "$T/$1.image" "$T/$1.dtb" --args "${4:-}"
    VM_USB=$2$3 "$T/vm" "$T/$1.image" "$T/$1.dtb" "$T/$1.raw" "out/screens/usb-$1.log" > "$T/$1.out" 2>&1 & vm=$!
    for _ in $(seq 100); do nc -z localhost "$2" 2>/dev/null && return; kill -0 $vm 2>/dev/null || return; sleep 0.2; done
}
finish() { # wanted exit code
    for _ in $(seq 60); do kill -0 $vm 2>/dev/null || break; sleep 0.2; done
    kill $vm 2>/dev/null && { echo "FAIL $name: still running"; bad=1; }
    wait $vm; got=$?
    [ $got = "$1" ] || { echo "FAIL $name: exit $got, wanted $1"; bad=1; }
    grep -E 'RULE BROKEN|stray access: ' "$T/$name.out" && bad=1
    [ $bad = 0 ] && echo "PASS $name  ($(grep '^USB:' "$T/$name.out"))"
    python3 -I tools/fajita/png.py "$T/$name.raw" "out/screens/usb-$name.png"
}
story() { # sends the small model and has it write
    expect "$name send" "unchanged" "$(phone send $small)"
    expect "$name ask" "$story" "$(phone ask "$opening")"
}

first() {
    boot first 5601 ""
    expect "no video" "nothing recorded yet" "$(phone video "$T/none.raw")"
    # Three questions in one recording; then an empty screen and a recording of its own.
    story; for _ in 1 2; do expect "ask again" "$story" "$(phone ask "$opening")"; done
    all=$(phone video out/screens/usb-first.mp4); expect video "x2340" "$all"
    expect clear OKAY "$(phone clear)"; expect cleared "nothing recorded yet" "$(phone video "$T/none.raw")"
    expect "ask after clear" "$story" "$(phone ask "$opening")"
    expect video "OKAY" "$(phone video "$T/last.raw")"
    one=$(phone video "$T/one.mp4"); changes() { grep -oE '[0-9]+ changes' <<<"$1" | cut -d' ' -f1; }
    [ "$(changes "$all")" -gt $((2 * $(changes "$one"))) ] || { echo "FAIL $name: three questions $(changes "$all"), one $(changes "$one") changes"; bad=1; }
    phone restart > /dev/null; finish 0
    cmp "$T/last.raw" "$T/first.raw" || echo "FAIL first: the recording's last picture is not what the screen shows"
}
adopt() { boot adopt 5602 ,adopt; story; phone restart > /dev/null; finish 0; }
translating() { boot translating 5603 ,translating; story; phone restart > /dev/null; finish 0; }
replug() { boot replug 5604 ,replug; story; expect "replug again" "$story" "$(phone ask "$opening")"; phone restart > /dev/null; finish 0; }
off() { boot off 5605 ,off fajita.hold=2; finish 0; expect off "the USB port has no power" "$(cat out/screens/usb-off.log)"; }
dead() { boot dead 5610 ,dead fajita.hold=2; finish 0; expect dead "the USB PHY does not start" "$(cat out/screens/usb-dead.log)"; }
# The clock: refuses what is not for all cores, goes back down after work, and gives way to heat and to a silent sensor.
clock() {
    boot clock 5611 ""; expect "no step" "a step from 0 to 21" "$(phone step 22)"; expect "no step" "a step from" "$(phone step x)"
    expect step "step 21: asked for 2553 MHz" "$(phone step 21)"; story
    expect "back down" "step asked for 0" "$(phone speed)"; expect "clock log" "up to 2553 MHz" "$(phone log)"
    phone restart > /dev/null; finish 0
}
hot() {
    boot hot 5612 ,hot; expect step "step 21: asked" "$(phone step 21)"; story; for _ in 1 2 3; do : "$(phone step 21)"; done
    log=$(phone log); grep -qE 'lowered [1-9]' <<<"$log" || { echo "FAIL hot: never slowed down"; bad=1; }
    phone restart > /dev/null; finish 0
}
blind() {
    boot blind 5613 ,blind; expect step "asked for 825 MHz" "$(phone step 21)"; story
    expect blind "sensor is silent" "$(phone log)"; phone restart > /dev/null; finish 0
}
# The volume button: a press is told once, a flicker and a press from before the start never; and a restart while it is held.
press() { kill -USR1 $vm; sleep "$1"; kill -USR2 $vm; sleep 0.3; }
presses() { grep -cE 'volume up: let go' <<<"$(phone log)"; }
button() {
    boot button 5614 ,held; expect ready "volume up works, held now" "$(phone log)"; kill -USR2 $vm; sleep 0.3
    [ "$(presses)" = 0 ] || { echo "FAIL button: a press from before the start"; bad=1; }
    press 1; ms=$(phone log | grep -oE 'let go after [0-9]+' | grep -oE '[0-9]+'); [ "$ms" -gt 800 ] && [ "$ms" -lt 1300 ] || { echo "FAIL button: 1 s was $ms ms"; bad=1; }
    kill -USR1 $vm; kill -USR2 $vm; sleep 0.3; press 0.3; [ "$(presses)" = 2 ] || { echo "FAIL button: $(presses) presses, not 2"; bad=1; }
    story; press 0.3; [ "$(presses)" = 3 ] || { echo "FAIL button: not after an answer"; bad=1; }
    # Held while an answer is written: that press is dropped.
    kill -USR1 $vm; sleep 0.3; expect "ask while held" "$story" "$(phone ask "$opening")"; kill -USR2 $vm; sleep 0.3
    [ "$(presses)" = 3 ] || { echo "FAIL button: a press across an answer"; bad=1; }
    kill -USR1 $vm; sleep 1.2; phone restart > /dev/null; finish 0
}
# A phone where the button is not what we expect must work as before, without it.
no_button() { # variant, port, what the log says
    boot "$1" "$2" ",$1"; expect "$1" "$3" "$(phone log)"; press 0.3; [ "$(presses)" = 0 ] || { echo "FAIL $1: a press"; bad=1; }
    story; phone restart > /dev/null; finish 0
}
pin() { no_button pin 5615 "the pin is not an input"; }
old() { no_button old 5616 "unknown arbiter"; }
mute() { no_button mute 5617 "the PMIC does not answer"; }
# No audio DSP to be found: said, and everything else works as before.
silent() {
    boot silent 5618 ,silent; expect sound "step 1: no shared memory partition for the DSP" "$(phone sound)"; story
    expect "damaged firmware" "step 0: the firmware file is damaged" "$(printf BMLLMDSPxxxxxxxxxxxxxxxx > "$T/bad.fw"; fb stage "$T/bad.fw")"
    expect "hear without a microphone" "the microphone is not on" "$(phone hear 1)"
    expect "listen without a microphone" "start the sound processor first" "$(fb oem listen 4 1 12)"
    expect "after them" "$story" "$(phone ask "$opening")"
    phone restart > /dev/null; finish 0
}
idle() { boot idle 5606 "" fajita.idle=2; finish 0; }
mistakes() {
    boot mistakes 5607 ""
    said=$(phone speed)
    for want in "this core runs at" "all together" "35.0" "-5.0 degrees C" "fast cores: on 0x3, step asked for 0" \
        "steps: 825 902 979" "2553 2707(1 cores)" "steps: 300 537 691" "L3 cache: on 0x3" OKAY; do expect speed "$want" "$said"; done
    expect "no model" "no model yet" "$(phone ask hello)"
    expect "flash" "only: stage" "$(fb erase userdata)"
    expect "bad model" "FAILED" "$(phone send "$T/bad.gguf")"
    expect "unknown variable" "unknown variable" "$(fb getvar nothing)"
    story
    # Commands that fill whole packets, and more than one.
    for n in 504 505 1016 1300; do
        : "$(fb oem ask "$(printf 'a %.0s' $(seq $((n / 2 / 8))))$(printf '%*s' $((n - n / 2 / 8 * 2)) '' | tr ' ' .)")"
    done
    log=$(phone log)
    for n in 504 505 1016 1300 3000000; do expect "log" "of $n bytes" "$log"; done
    story
    phone restart > /dev/null; finish 0
}
broken_off() {
    boot broken-off 5608 ""
    # A computer that says it will send 14 MB and leaves after some of it, twice; then a proper transfer.
    for part in 100 5000000; do
        python3 -I - 5608 $small $part <<'PY'
import socket, struct, sys, time
s = socket.create_connection(('localhost', int(sys.argv[1]))); data = open(sys.argv[2], 'rb').read()
s.sendall(b'FB01'); s.recv(4)
def message(b): s.sendall(struct.pack('>Q', len(b)) + b)
message(b'download:%08x' % len(data)); time.sleep(0.3); print(s.recv(100)[8:].decode())
message(data[:int(sys.argv[3])]); time.sleep(0.2); s.close()
PY
    done > "$T/broken.txt"
    expect "download" "DATA00dcc8a0" "$(cat "$T/broken.txt")"
    story
    # Ctrl-C in the middle of an answer: the next command must not get the rest of it.
    python3 -I - 5608 <<'PY'
import socket, struct, sys
s = socket.create_connection(('localhost', int(sys.argv[1]))); s.sendall(b'FB01'); s.recv(4)
c = b'oem ask Once upon a time'; s.sendall(struct.pack('>Q', len(c)) + c); s.recv(40); s.close()
PY
    expect "after Ctrl-C" "product: OnePlus 6T" "$(fb getvar product)"
    story
    phone restart > /dev/null; finish 0
}
# In groups: every machine keeps eight cores busy, and all at once would be too slow for the time limits.
for group in "first mistakes clock off" "adopt broken_off hot dead" "translating replug blind idle" "button pin old mute" "silent"; do
    for t in $group; do $t > "$T/$t.txt" 2>&1 & done
    wait
done
cat "$T"/{first,adopt,translating,replug,off,dead,idle,mistakes,broken_off,clock,hot,blind,button,pin,old,mute,silent}.txt | tee "$T/all"
if [ -n "${1:-}" ]; then
    { boot model 5609 ""; phone send "$1"; phone ask "Explain in two or three sentences what an operating system does."; phone ask "Why is the sky blue?"; phone video out/screens/usb-model.mp4; phone restart; finish 0; } 2>&1 | tee -a "$T/all"
fi
! grep -q FAIL "$T/all"
