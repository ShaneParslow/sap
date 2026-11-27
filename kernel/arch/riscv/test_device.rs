//! QEMU's `sifive_test` device: writing to it ends the emulator with a
//! status code. SBI shutdown can't report failure under QEMU (OpenSBI
//! powers off the same way for every reason), so this is used when present.
//!
//! It exists only to give automated test runs a pass/fail exit status. It is
//! a QEMU device on the RISC-V `virt` machine (Arm's `virt` has none; PSCI
//! or semihosting play the same role there), so it stays in `arch/riscv`.

use core::sync::atomic::{AtomicUsize, Ordering};

const FINISHER_FAIL: u32 = 0x3333;
const FINISHER_PASS: u32 = 0x5555;

/// MMIO address, or 0 if there is no test device.
static ADDRESS: AtomicUsize = AtomicUsize::new(0);

pub fn init(address: usize) {
    ADDRESS.store(address, Ordering::Relaxed);
}

/// Exit QEMU with status 0 on success or `code` on failure. Returns if there
/// is no test device. The device is reached through the direct map, where
/// `paging::init` maps it.
pub fn exit(failure: bool, code: u16) {
    let address = ADDRESS.load(Ordering::Relaxed);
    if address == 0 {
        return;
    }
    let value = if failure {
        FINISHER_FAIL | (code as u32) << 16
    } else {
        FINISHER_PASS
    };
    let register = super::phys_to_virt(address) as *mut u32;
    // SAFETY: `address` is the test device's register, from the device
    // tree, and the direct map covers it.
    unsafe { core::ptr::write_volatile(register, value) };
}
