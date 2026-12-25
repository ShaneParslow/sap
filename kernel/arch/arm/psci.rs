//! Turning the machine off through its firmware, or QEMU in its place: Arm's Power State
//! Coordination Interface (PSCI).

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

use fdt::Fdt;

/// The function that turns the machine off, from version 0.2 on.
const SYSTEM_OFF: u32 = 0x8400_0008;

// How to call it, which the device tree says: there is no firmware to call, or with a
// hypervisor call or a secure monitor call.
const NONE: u8 = 0;
const HYPERVISOR: u8 = 1;
const MONITOR: u8 = 2;
static METHOD: AtomicU8 = AtomicU8::new(NONE);

/// Find in the device tree how to call the firmware.
pub fn init(tree: &Fdt) {
    let node = tree.find_compatible(&["arm,psci-0.2", "arm,psci-1.0"]);
    let method = node.and_then(|node| node.property("method")?.as_str());
    let method = match method {
        Some("hvc") => HYPERVISOR,
        Some("smc") => MONITOR,
        _ => NONE,
    };
    METHOD.store(method, Ordering::Relaxed);
}

/// Turn the machine off; under QEMU this ends the emulator. Returns if nothing can.
pub fn power_off() {
    // SAFETY: calls the firmware, which doesn't return if it knows the function, and
    // changes only r0..r3 if it doesn't.
    unsafe {
        match METHOD.load(Ordering::Relaxed) {
            HYPERVISOR => asm!(
                ".arch_extension virt", "hvc #0", inout("r0") SYSTEM_OFF => _,
                out("r1") _, out("r2") _, out("r3") _, options(nostack)
            ),
            MONITOR => asm!(
                ".arch_extension sec", "smc #0", inout("r0") SYSTEM_OFF => _,
                out("r1") _, out("r2") _, out("r3") _, options(nostack)
            ),
            _ => {}
        }
    }
}
