#!/bin/bash
# boot.sh out/IMAGE.img [SECONDS]
# Starts one of our images on the OnePlus 6T from memory (fastboot boot) and watches until Android is back or SECONDS
# (120) have passed. Never writes to the phone's storage. The bootloader takes one image per start, hence the restart.
set -uo pipefail
export PATH=$PATH:$HOME/Library/Android/sdk/platform-tools
image=${1:?an image} most=${2:-120}
limit() { perl -e 'alarm shift; exec @ARGV' "$@"; }
# The 6T among the phones that run Android: others may be plugged in, and must never get a command from here.
sixt() {
    for s in $(adb devices | awk 'NR>1 && $2 == "device" {print $1}'); do
        [ "$(limit 5 adb -s "$s" shell getprop ro.product.device </dev/null 2>/dev/null)" = OnePlus6T ] && echo "$s"
    done
}
var() { limit 6 fastboot -s "$phone" getvar "$1" 2>&1 | sed -n "1s/^$1: //p"; }
[ "$(dd if="$image" bs=1 skip=48 count=12 2>/dev/null)" = bmllm-fajita ] || { echo "$image is not one of our images"; exit 1; }
phone=$(sixt)
if [ "$(wc -w <<<"$phone")" -eq 1 ]; then
    adb -s "$phone" reboot bootloader
elif [ -z "$phone" ] && [ "$(fastboot devices | grep -c .)" = 1 ]; then
    phone=$(fastboot devices | awk '{print $1}')
    [ "$phone" != bmllm-fajita ] || { echo "our kernel runs: phone.sh restart first"; exit 1; }
    [ "$(var product)" = sdm845 ] || { echo "that is not the 6T"; exit 1; }
    fastboot -s "$phone" reboot bootloader > /dev/null 2>&1
else
    echo "no 6T, or more than one"; exit 1
fi
sleep 5
for _ in $(seq 80); do fastboot devices | grep -qw "^$phone" && break; sleep 0.5; done
[ "$(var product)" = sdm845 ] && [ "$(var unlocked)" = yes ] || { echo "not an unlocked 6T in its bootloader"; exit 1; }
echo "slot $(var current-slot), tries left $(var slot-retry-count:a), battery $(var battery-voltage) mV"
start=$(date +%s)
limit 60 fastboot -s "$phone" boot "$image" 2>&1 || exit 1
last=
while t=$(($(date +%s) - start)); [ $t -lt "$most" ]; do
    adb=$(adb devices | awk -v p="$phone" '$1 == p {print $2}') fast=$(fastboot devices | awk -v p="$phone" '$1 == p || $1 == "bmllm-fajita" {print $1}')
    case "$adb/$fast" in
    device/*) now="Android is back" ;;
    /bmllm-fajita) now="our kernel is on USB" ;;
    /?*) now="the bootloader is on USB" ;;
    *) now="nothing on USB" ;;
    esac
    [ "$now" != "$last" ] && echo "$t s: $now"
    last=$now
    [ "$now" = "Android is back" ] || [ "$now" = "our kernel is on USB" ] && exit 0
    [ $t -gt 12 ] && [ "$now" = "the bootloader is on USB" ] && { echo "the bootloader did not start it"; exit 1; }
    sleep 0.5
done
echo "still nothing after $most s"; exit 1
