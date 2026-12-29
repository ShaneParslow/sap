#!/usr/bin/env bash
# Boot a kernel image under QEMU, on the machine sap is developed on: QEMU's virt board
# with a disk, a network card and a random device. `cargo run` and tools/test-run.sh use
# this.
#
#   tools/qemu.sh [--cheri] <kernel image>
#
# The image says for which architecture it is: 64-bit RISC-V, or 32-bit Arm, which gets
# a Cortex-A7.
# --cheri uses CHERI-QEMU (toolchain/build.sh), with its own firmware.
#
# SAP_DISK is the file with the disk's contents, target/disk.img by default. If
# there is none, it is made: 16 MiB of zeros. Two machines can't share one.
# SAP_SERIAL gives the machine a virtio serial port, behind the Unix socket at that
# path, which QEMU makes: what programs on this computer talk to sap through
# (boot/linux.capnp).
# SAP_PORT is a port of this computer's: who connects to it from here is connected to the
# machine's port 7270, by TCP (boot/session.capnp).
# SAP_QEMU_MEMORY gives the machine that much memory (QEMU's -m, e.g. 1G);
# the default is 256 MiB for RISC-V, whose debug image and checks need more than 128, as
# much as the smallest board has for 32-bit Arm, 128 MiB, and 1 GiB for CHERI-QEMU.
# SAP_QEMU_CPUS gives it that many CPUs; the default is 1.
set -euo pipefail

root=$(dirname "$(dirname "$(readlink -f "$0")")")

if [ "${1:-}" = --cheri ]; then
  shift
  qemu=("$root/toolchain/out/qemu/bin/qemu-system-riscv64y" -m "${SAP_QEMU_MEMORY:-1G}"
    -bios "$root/toolchain/out/opensbi/share/opensbi/l64pc128/generic/firmware/fw_jump.bin")
fi
if [ $# != 1 ]; then
  echo "usage: $0 [--cheri] <kernel image>" >&2
  exit 2
fi

if [ -z "${qemu:-}" ]; then
  # The machine an ELF file is for: 2 bytes from byte 18 on.
  case $(od -An -tu2 -j18 -N2 "$1" | tr -d ' ') in
    40) qemu=(qemu-system-arm -cpu cortex-a7 -m "${SAP_QEMU_MEMORY:-128M}") ;;
    # QEMU's bundled OpenSBI runs in M-mode and enters the kernel in S-mode.
    243) qemu=(qemu-system-riscv64 -m "${SAP_QEMU_MEMORY:-256M}" -bios default) ;;
    *)
      echo "$0: $1 is for no machine that sap runs on" >&2
      exit 2
      ;;
  esac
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

network="user,id=network,guestfwd=tcp:10.0.2.100:7-cmd:cat"
if [ -n "${SAP_PORT:-}" ]; then
  network+=",hostfwd=tcp:127.0.0.1:$SAP_PORT-:7270"
fi

# The network is one that QEMU makes up, with itself as the router, 10.0.2.2. At
# 10.0.2.100, port 7 sends back whatever it gets, for `check`.
#
# By default QEMU's virtio devices have only the interface from before the
# standard (force-legacy), which sap's drivers don't use.
exec "${qemu[@]}" -machine virt -smp "${SAP_QEMU_CPUS:-1}" -nographic \
  -global virtio-mmio.force-legacy=false \
  -drive "if=none,id=disk,format=raw,file=$disk" \
  -device virtio-blk-device,drive=disk \
  -netdev "$network" -device virtio-net-device,netdev=network \
  -device virtio-rng-device \
  "${serial[@]}" \
  -kernel "$1"
