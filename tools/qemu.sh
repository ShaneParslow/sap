#!/usr/bin/env bash
# Boot a kernel image under QEMU, on the machine sap is developed on: QEMU's virt board
# with a disk, a network card and a random device. `cargo run` and tools/test-run.sh use
# this.
#
#   tools/qemu.sh [--cheri] <kernel image>
#
# --cheri uses CHERI-QEMU (toolchain/build.sh), with its own firmware.
#
# SAP_DISK is the file with the disk's contents, target/disk.img by default. If
# there is none, it is made: 16 MiB of zeros. Two machines can't share one.
# SAP_SERIAL gives the machine a virtio serial port, behind the Unix socket at that
# path, which QEMU makes: what programs on this computer talk to sap through
# (boot/linux.capnp).
# SAP_QEMU_MEMORY gives the machine that much memory (QEMU's -m, e.g. 1G);
# plain QEMU's default is 128 MiB, CHERI-QEMU's here 1 GiB.
set -euo pipefail

root=$(dirname "$(dirname "$(readlink -f "$0")")")

if [ "${1:-}" = --cheri ]; then
  shift
  qemu=("$root/toolchain/out/qemu/bin/qemu-system-riscv64y" -m "${SAP_QEMU_MEMORY:-1G}"
    -bios "$root/toolchain/out/opensbi/share/opensbi/l64pc128/generic/firmware/fw_jump.bin")
else
  # QEMU's bundled OpenSBI runs in M-mode and enters the kernel in S-mode.
  qemu=(qemu-system-riscv64 -m "${SAP_QEMU_MEMORY:-128M}" -bios default)
fi
if [ $# != 1 ]; then
  echo "usage: $0 [--cheri] <kernel image>" >&2
  exit 2
fi

disk=${SAP_DISK:-$root/target/disk.img}
if [ ! -e "$disk" ]; then
  mkdir -p "$(dirname "$disk")"
  truncate -s 16M "$disk"
fi

serial=()
if [ -n "${SAP_SERIAL:-}" ]; then
  serial=(-chardev "socket,id=serial,path=$SAP_SERIAL,server=on,wait=off"
    -device virtio-serial-device -device virtserialport,chardev=serial)
fi

# The network is one that QEMU makes up, with itself as the router, 10.0.2.2. At
# 10.0.2.100, port 7 sends back whatever it gets, for `check`.
#
# By default QEMU's virtio devices have only the interface from before the
# standard (force-legacy), which sap's drivers don't use.
exec "${qemu[@]}" -machine virt -nographic \
  -global virtio-mmio.force-legacy=false \
  -drive "if=none,id=disk,format=raw,file=$disk" \
  -device virtio-blk-device,drive=disk \
  -netdev "user,id=network,guestfwd=tcp:10.0.2.100:7-cmd:cat" \
  -device virtio-net-device,netdev=network \
  -device virtio-rng-device \
  "${serial[@]}" \
  -kernel "$1"
