//! Turning the machine off, or starting it again, through its firmware, or QEMU in its place:
//! Arm's Power State Coordination Interface (PSCI).

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

use fdt::Fdt;

/// The functions that turn the machine off and start it again, from version 0.2 on.
const SYSTEM_OFF: u32 = 0x8400_0008;
const SYSTEM_RESET: u32 = 0x8400_0009;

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
    call(SYSTEM_OFF);
}

/// Start the machine again. Returns if there is no firmware that can.
pub fn restart() {
    call(SYSTEM_RESET);
}

/// Call the firmware's `function`, one that doesn't return if the firmware has it.
fn call(function: u32) {
    // SAFETY: the firmware changes only r0..r3 if it doesn't know the function.
    unsafe {
        match METHOD.load(Ordering::Relaxed) {
            HYPERVISOR => asm!(
                ".arch_extension virt", "hvc #0", inout("r0") function => _,
                out("r1") _, out("r2") _, out("r3") _, options(nostack)
            ),
            MONITOR => asm!(
                ".arch_extension sec", "smc #0", inout("r0") function => _,
                out("r1") _, out("r2") _, out("r3") _, options(nostack)
            ),
            _ => {}
        }
    }
}
