#!/usr/bin/env bash
# Boot sap on the MangoPi MQ-Pro over USB and print its console until the
# kernel halts. Build first with build.sh.
#
#   run.sh          boot target/board/d1/fw_payload.bin
#   run.sh probe    read the C906's vendor CSRs (probe.S) and return
#
# The board must be in the boot ROM's FEL mode: no SD card, powered over
# its USB-OTG port. The SoC's watchdog runs from before the image is loaded,
# and resets the board back into FEL 16 s after it was last wound:
#
# - run.sh winds it while it loads. If that is interrupted, which leaves the
#   boot ROM waiting for the rest of a transfer, the board comes back by itself.
# - Then sap has 16 s, unless a program asks its driver for more
#   (user/programs/allwinner-watchdog), as check does. The D1 has no
#   power-off, so this also ends a run that is over.
#
# So runs can follow each other unattended.
#
# Settings, from the environment:
#   XFEL     the FEL loader (default toolchain/out/xfel/bin/xfel, built by
#            toolchain/build.sh xfel, else xfel on the PATH)
#   SERIAL   the USB-serial adapter on the board's UART0 (/dev/ttyUSB0)
#   CACHES   1 (default) to turn the caches on first with caches.S; 0 to
#            run with them off, as the boot ROM leaves them
#   SECONDS_LIMIT  when to give up on a run that neither ends nor is reset (300)
#   LOG      where to keep the console output (target/board/d1/console.log)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
out="$root/target/board/d1"
serial=${SERIAL:-/dev/ttyUSB0}
caches=${CACHES:-1}
log=${LOG:-$out/console.log}
limit=${SECONDS_LIMIT:-300}
fw="$out/fw_payload.bin"
stub_address=0x41f00000

xfel=${XFEL:-$root/toolchain/out/xfel/bin/xfel}
[ -x "$xfel" ] || xfel=$(command -v xfel) || {
  echo "run.sh: no xfel; build it with toolchain/build.sh xfel" >&2
  exit 1
}

# Wait up to 20 s for the boot ROM's FEL device, which comes back a few
# seconds after the previous run's watchdog reset.
wait_for_fel() {
  local i=0
  until timeout 3 "$xfel" version >/dev/null 2>&1; do
    i=$((i + 1))
    [ $i -lt 20 ] || { echo "run.sh: no FEL device (is the board in FEL mode?)" >&2; exit 1; }
    sleep 1
  done
}

if [ "${1:-}" = probe ]; then
  wait_for_fel
  "$xfel" ddr d1
  "$xfel" write $stub_address "$out/probe.bin"
  "$xfel" exec $stub_address
  echo "mxstatus, mhcr, mcor, mhint:"
  "$xfel" hexdump 0x41f01000 32
  exit 0
fi

[ -f "$fw" ] || { echo "run.sh: no $fw; run build.sh first" >&2; exit 1; }
if [ ! -r "$serial" ] || [ ! -w "$serial" ]; then
  echo "run.sh: can't open $serial; it usually belongs to the uucp group" \
    "(Arch) or dialout (Debian), which you need to be in" >&2
  exit 1
fi
# A second reader on the port would take part of the output.
if command -v fuser >/dev/null && fuser -s "$serial" 2>/dev/null; then
  echo "run.sh: $serial is already open (another console reader?)" >&2
  exit 1
fi

wait_for_fel

stty -F "$serial" 115200 raw -echo cs8 -cstopb -parenb
mkdir -p "$(dirname "$log")"
: > "$log"
cat "$serial" > "$log" &
reader=$!
tail -n +1 -f "$log" &
printer=$!
trap 'kill $reader $printer 2>/dev/null || true' EXIT

# The watchdog at 0x020500a0: registers and key as in the driver
# (user/programs/allwinner-watchdog/registers.rs).
#
# Have it reset the whole chip 16 s from now.
start_watchdog() {
  "$xfel" write32 0x020500b4 0x16aa0001
  "$xfel" write32 0x020500b8 0x16aa00b1
  wind_watchdog
}
# Give it 16 s again.
wind_watchdog() {
  "$xfel" write32 0x020500b0 0x000014af
}

# Load file $2 to address $1, winding the watchdog as it goes. A piece takes
# about 4 s, as the board's USB is only full speed.
load() {
  local size piece=$((4 << 20)) at=0
  size=$(stat -c %s "$2")
  while [ $at -lt "$size" ]; do
    tail -c +$((at + 1)) "$2" | head -c $piece > "$out/piece.bin" || true
    "$xfel" write "$(printf '0x%x' $(($1 + at)))" "$out/piece.bin"
    wind_watchdog
    at=$((at + piece))
  done
  rm -f "$out/piece.bin"
}

start_watchdog
"$xfel" ddr d1
load 0x40000000 "$fw"
[ "$caches" = 1 ] && load $stub_address "$out/caches.bin"
wind_watchdog
if [ "$caches" = 1 ]; then
  "$xfel" exec $stub_address
else
  "$xfel" exec 0x40000000
fi

# Until the kernel halts or panics itself, or the board is back in its boot
# ROM, which means that the watchdog ran down.
ended() {
  grep -aq "halted by user\|\[error\] panic" "$log"
}
in_fel() {
  timeout 3 "$xfel" version >/dev/null 2>&1
}
for second in $(seq "$limit"); do
  ended && break
  if [ "$second" -gt 5 ] && in_fel; then
    sleep 0.2
    ended || echo "run.sh: the watchdog reset the board" >&2
    break
  fi
  sleep 1
done
sleep 0.2
grep -aq "halted by user (success)" "$log"
