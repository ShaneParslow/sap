//! Turning the machine off, starting it again, and starting its other CPUs, through its
//! firmware, or QEMU in its place: Arm's Power State Coordination Interface (PSCI).

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

use fdt::Fdt;

/// The functions that start a CPU, turn the machine off and start it again, from version 0.2
/// on.
const CPU_ON: u32 = 0x8400_0003;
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

/// Whether there is firmware to call.
pub fn is_there() -> bool {
    METHOD.load(Ordering::Relaxed) != NONE
}

/// Start the CPU `id` (MPIDR) at physical address `entry`, with its MMU and caches off.
/// Returns whether the firmware does.
pub fn start_cpu(id: usize, entry: usize) -> bool {
    const SUCCESS: u32 = 0;
    // The last argument is for the CPU, in r0, which doesn't look.
    call(CPU_ON, [id, entry, 0]) == Some(SUCCESS)
}

/// Turn the machine off; under QEMU this ends the emulator. Returns if nothing can.
pub fn power_off() {
    call(SYSTEM_OFF, [0; 3]);
}

/// Start the machine again. Returns if there is no firmware that can.
pub fn restart() {
    call(SYSTEM_RESET, [0; 3]);
}

/// Call the firmware's `function` with `arguments`. Returns what it says, or none if there is
/// no firmware.
fn call(function: u32, arguments: [usize; 3]) -> Option<u32> {
    let [first, second, third] = arguments;
    let result;
    // SAFETY: the functions above change nothing of this CPU's but r0..r3, if they return.
    unsafe {
        match METHOD.load(Ordering::Relaxed) {
            HYPERVISOR => asm!(
                ".arch_extension virt", "hvc #0", inout("r0") function => result,
                inout("r1") first => _, inout("r2") second => _, inout("r3") third => _,
                options(nostack)
            ),
            MONITOR => asm!(
                ".arch_extension sec", "smc #0", inout("r0") function => result,
                inout("r1") first => _, inout("r2") second => _, inout("r3") third => _,
                options(nostack)
            ),
            _ => return None,
        }
    }
    Some(result)
}
