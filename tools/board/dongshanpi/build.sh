#!/usr/bin/env bash
# Build sap for the DongshanPi One (SigmaStar SSD202D, two Cortex-A7 of which sap uses one,
# 128 MiB): the Arm kernel in release mode, as for QEMU, the board's device tree, and the
# program that receives both there (receiver.rs). Everything goes to
# target/board/dongshanpi/; run.py boots it. Extra arguments go to cargo build.
#
# Needs dtc (`nix develop` has it).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
out="$root/target/board/dongshanpi"
target=armv7a-none-eabi
mkdir -p "$out"

cd "$root"
cargo build --release --target $target "$@"
cp "target/$target/release/sap-kernel" "$out/sap-kernel"
dtc -q -I dts -O dtb -o "$out/dongshanpi.dtb" "$here/dongshanpi.dts"
rustc --edition 2024 --target $target -C opt-level=s -C panic=abort \
  -C link-arg="-T$here/receiver.ld" -o "$out/receiver" "$here/receiver.rs"
echo "build.sh: $out/sap-kernel"
