# sap

sap ("sap is for sapabilities") is a capability-based operating system built around a content-addressed object store and Cap'n Proto messages over shared-memory IPC. First target: RISC-V on QEMU, with CHERI support (RVY draft, CHERI-QEMU).

## Layout

- `kernel/` — kernel source, for 64-bit RISC-V (`kernel/arch/riscv/`) and 32-bit Arm (`kernel/arch/arm/`: `cargo run --target armv7a-none-eabi`).
- `kernel/sync/` — locks and what else the kernel needs for several CPUs, without hardware in it: tested on the host by `loom` in all orders in which CPUs can see each other's writes (`RUSTFLAGS="--cfg loom" cargo test --release -p sap-sync --target x86_64-unknown-linux-gnu`).
- `abi/` — the kernel's binary interface, shared by the kernel and user code.
- `user/` — userspace: runtime libraries in `user/lib/`, programs in `user/programs/`.
- `user/programs/root-task/` — the first program, and the only one that knows what the kernel hands over at boot; starts the memory manager, the supervisor and the loader. `user/programs/supervisor/` runs everything else: names, accounts, capabilities, restarts. `user/programs/loader/` builds and starts the processes for it (`interfaces/system/loader.capnp`).
- `interfaces/` — Cap'n Proto schemas: `system/` (the system's interfaces, and `component.capnp`, how a program defines itself as a component) and `test/` (interfaces only the checks use). Each program's own schema, its bootstrap struct with its declarations, is `user/programs/<name>/<name>.capnp`.
- `boot/` — boot requests: what the resolver runs, chosen with `SAP_BOOT=<name>` (a file here, or a program's name; `check` by default).
- `user/programs/test-kernel/` — the kernel's tests, run in place of `root-task`: `SAP_ROOT=test-kernel cargo run`. `check` tests the runtime and services.
- `user/lib/volume/` — the format of what the store keeps on a disk. No part of it needs sap: its tests run on the host (`cargo test -p sap-volume --target x86_64-unknown-linux-gnu`).
- `user/lib/bootstrap/` — writing bootstrap messages for programs known only by their manifests. Tested on the host in the same way.
- `user/lib/message/`, `user/lib/remote/` — what RPC messages consist of, and the protocol between two machines (standard Cap'n Proto RPC). Tested on the host in the same way; the Linux side, and checks of both against each other (`tools/check-machine.sh`), are in `~/src/sap-linux`.
- `user/lib/secure/` — encrypted connections between machines that know each other by their public keys (the Noise protocol, by the crate `snow`). Tested on the host in the same way. The bridge and `sap-linux` use it.
- `user/programs/devices/` — the device manager: finds devices and starts their drivers (`virtio-block/`, `virtio-ethernet/`, `virtio-random/`, `virtio-serial/`, over `user/lib/virtio/`; `watchdog/` on the boards, `sigmastar-ethernet/` and `sigmastar-random/` on the DongshanPi One). `user/lib/device/` is a driver's side of its device: registers, interrupt, memory for DMA (`interfaces/system/device.capnp`). What a driver needs to know beyond that is a setting in its own schema, filled in from the device tree (`interfaces/system/devicetree.capnp`) or by the boot request (`DeviceSettings` in `devices.capnp`): drivers never see the device tree. `user/lib/devicetree/` has the rules of device trees, and a list of what of them isn't obeyed; tested on the host like the volume. `user/lib/devices/` is for the programs that use devices: which there are of a kind, and opening one (`interfaces/system/devices.capnp`). `user/lib/ethernet/` is what all Ethernet drivers have in common: serving the device.
- `user/programs/network/` — TCP/IP for all programs, over an Ethernet device, by the crate `smoltcp`: connections, listeners, names (`interfaces/system/network.capnp`).
- `user/programs/random/` — random bytes for other programs, seeded from a random device; `user/lib/random/` is its generator, for programs that need many (tested on the host like the volume).
- `user/programs/bridge/` — carries calls between sap and another machine, both ways, over a serial port or TCP, encrypted (`SAP_BOOT=linux`, or `linux-objects` for the checks, with `SAP_SERIAL=<socket>`; `SAP_BOOT=session` also with `SAP_PORT=<port>`). `identity.rs` has the machine's key and who may connect. `user/lib/line/` tells connections on the line apart; Linux programs use it too.
- `user/programs/session/` — what somebody who uses the machine gets as one capability: the launcher, and turning the machine off (`SAP_BOOT=session`).
- `tools/qemu.sh` — the machine `cargo run` and `tools/test-run.sh` boot: QEMU's virt board with a disk (`SAP_DISK`, `target/disk.img` by default).
- `tools/board/` — building and booting on real boards (`d1/`: the MangoPi MQ-Pro over USB; `dongshanpi/`: the DongshanPi One over its serial port, with `SAP_BOOT=cable` for a Linux program at the other end of its Ethernet cable).
- `tools/package.sh <name>` — builds a program that isn't in the boot image, to be installed on a running machine (`Launcher.install`): its manifest and image, in `target/packages/`. `user/programs/primes/` is one.
- `tools/manifests/` — host-only crate for the root task's build: reads programs' declarations (`interfaces/system/component.capnp` annotations) into manifests, and writes the bootstrap messages of the memory manager, the supervisor (with the resolver and the boot request) and the loader (with the programs). Excluded from the workspace.
- `toolchain/` — the CHERI toolchain and xfel as submodules, built by `toolchain/build.sh` into `toolchain/out/`.

## Notes and design

Design notes, decisions, the code map and session journals live in `~/src/sap-docs`, a separate local git repository (not pushed; not part of this repo). Its README says how to use it; the two files below are loaded every session.

@~/src/sap-docs/README.md
@~/src/sap-docs/now.md

## Code rules

- Mark unfinished or temporary work in code with a `TODO:` comment saying what is missing and when it is needed (for example `// TODO: switch to a kernel stack via sscratch for user-mode traps (M2)`), so `grep -rn TODO kernel/ user/` finds it. Don't leave it implicit in prose like "not yet" or "for now".
- Commits are feature-sized: one feature per commit, each one building and booting. Split mixed work before committing.
- When a change alters behavior that `~/src/sap-docs/code-map.md` describes, update that entry (and commit sap-docs separately).
- Name deliberately: one name per concept, meaning the same thing in code, schemas, comments and sap-docs (`glossary.md`), and never a word already used for something else. When a better name appears, or a name has drifted from what the thing does, rename it everywhere (code, schemas, comments, docs) instead of living with it; the same goes for structure that no longer fits. Renames and refactors are cheap now and only get dearer.
- Write for a reader arriving cold: someone who opens one file or function without knowing the
  codebase or seL4, and didn't write it.
  - A function's full path and the first sentence of its doc comment say what it does in
    terms that reader recognises, without relying on where it sits or what surrounds it:
    `invocation::untyped::invoke`, "Invoke an untyped memory capability: retype, its only
    operation, carves new kernel objects out of it", not a bare `untyped` documented as
    "UNTYPED_RETYPE on the untyped capability".
  - Every module starts with what it is for and where it sits: what calls into it, what it
    calls, and the terms it relies on. Define a term before using it, or point to where it is
    defined; name seL4 as a reference ("as seL4's `deriveCap`"), never as the explanation.
  - Use the module tree for hierarchy (directories, `mod`), so each file holds one concept.
    When a file grows past a few hundred lines or mixes concepts, split it.
  - Fix this in every file you touch, along with formatting.
- Write code to be read and referenced by a person, not to be compact:
  - Keep lines within 100 columns, in code and comments.
  - Separate the logical steps of a function with blank lines; a run of more than about eight lines with no break usually needs one. Put a blank line before a comment that introduces a new step.
  - One binding per `let`, unless the values really are a pair (`let (slot, cap) = ...`). Don't pack unrelated slots or constants into one tuple.
  - Prefer a named local or a small helper to a long nested expression, and factor out setup that repeats, in checks as much as anywhere.
  - In a `match` or a long `if` chain, give any arm with more than a line or two room to breathe.
- The goal is code that meets rustfmt's default rules, reached mostly by hand. `cargo fmt --all -- --check` reports what is left. Don't run `cargo fmt` over existing code; bring each file in line as it is reviewed. New code should meet the rules from the start.
