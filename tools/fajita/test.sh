#!/bin/bash
# Boots out/fajita-first-boot.img in the test machine (vm.c), once normally and once per kind of failure, and saves
# what the phone's screen would show to out/screens/. Never talks to a phone.
# test.sh [MODEL.gguf [BOOT ARGUMENTS]] also has it write an answer with a model.
set -uo pipefail
P=$(cd "$(dirname "$0")/../.." && pwd -P); cd "$P"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
clang -O1 -Wall -framework Hypervisor tools/fajita/vm.c -o "$T/vm"
codesign -s - --entitlements tools/fajita/vm.entitlements -f "$T/vm" 2>/dev/null
mkdir -p out/screens
run() { # name, image, wanted exit code, extra arguments, processor id or -, model
    python3 -I tools/fajita/bootimg.py load "out/$2.img" "$T/$1.image" "$T/$1.dtb" --args "$4" ${6:+--model "$6"}
    "$T/vm" "$T/$1.image" "$T/$1.dtb" "$T/$1.raw" "out/screens/$1.log" "${5:--}" ${6:+"$6"} > "$T/$1.out" 2>&1
    got=$?
    [ $got = "$3" ] && echo "PASS" > "$T/$1.result" || echo "FAIL (exit $got, wanted $3)" > "$T/$1.result"
    python3 -I tools/fajita/png.py "$T/$1.raw" "out/screens/$1.png"
}
A=fajita-first-boot B=fajita-stage2
run normal $A 0 "fajita.hold=3" &
run fault $A 0 "fajita.test=fault" &
run panic $A 0 "fajita.test=panic" &
run hang $A 2 "fajita.test=hang" &
run other-chip $A 0 "" 0x412fd050 &
run cores $B 0 "fajita.hold=3" &
run stories fajita-stories 0 "fajita.hold=2" &
run core-crash $B 0 "fajita.test=core" &
head -c 3000000 /dev/urandom > "$T/bad.gguf"
run bad-model $B 0 "fajita.hold=2" - "$T/bad.gguf" &
wait
names="normal fault panic hang other-chip cores stories core-crash bad-model"
# The model run takes the Mac's cores for itself, so it comes alone.
if [ -n "${1:-}" ]; then
    run model $B 0 "fajita.hold=2 ${2:-}" - "$1"
    names="$names model"
fi
for n in $names; do echo "== $n: $(cat "$T/$n.result")"; sed 's/^/   /' "$T/$n.out" | grep -v 'watchdog +'; done
! grep -q FAIL "$T"/*.result
