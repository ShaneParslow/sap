#!/usr/bin/env bash
# Build programs that aren't part of the boot image (user/programs/<name>), and write each
# one's manifest and image to target/packages/<name>.manifest and <name>.image, to be
# installed on a running machine (examples/session.rs in ~/src/sap-linux does that).
# Prints their hashes.
#
# They are for 64-bit RISC-V, or the machine whose target SAP_TARGET names: a file of
# user/ without its .json, such as armv7a-unknown-sap.
#
#   tools/package.sh <name>...
set -euo pipefail

if [ $# = 0 ]; then
  echo "usage: $0 <name>..." >&2
  exit 2
fi
root=$(dirname "$(dirname "$(readlink -f "$0")")")
packages=${CARGO_TARGET_DIR:-$root/target}/packages
mkdir -p "$packages"
target=${SAP_TARGET:-riscv64gc-unknown-sap}
host=$(rustc -vV | sed -n 's/^host: //p')

for name in "$@"; do
  # From its own directory, for what user/.cargo/config.toml says.
  (cd "$root/user/programs/$name" &&
    cargo build --quiet --release --target "$root/user/$target.json" \
      --target-dir "$packages/build")
  cargo run --quiet --manifest-path "$root/tools/manifests/Cargo.toml" --bin package \
    --target "$host" --target-dir "$packages/build" -- \
    "$name" "$packages/build/$target/release/$name" "$packages"
done
