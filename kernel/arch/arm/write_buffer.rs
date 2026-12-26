//! The buffer that SigmaStar's chips have between the CPUs and memory, beyond what the CPU's
//! own barriers wait for: what was written may still be in it when a device reads that
//! memory. Linux has it in `arch/arm/mach-mstar/mstarv7.c`, SigmaStar as "the MIU pipe".
//!
//! Its registers are the kernel's, as those that start the second CPU are in the same page.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering};

use fdt::Fdt;
use sap_sync::Lock;

use crate::boot::Region;

/// The offset of the register that starts emptying the buffer, when its first bit goes from
/// 0 to 1.
const EMPTY: usize = 0x14;
/// The offset of the one that has `IS_EMPTY` once that is done.
const STATUS: usize = 0x40;
const IS_EMPTY: u32 = 1 << 12;

/// The registers' kernel address; 0 if the machine has no such buffer.
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
/// Has one CPU empty it at a time. Nothing else is locked meanwhile.
static EMPTYING: Lock = Lock::new();

/// Find it in the device tree. Returns its registers, for the caller to have mapped for the
/// kernel.
pub fn find(tree: &Fdt<'static>) -> Option<Region> {
    let node = tree.find_compatible(&["mstar,l3bridge"])?;
    let registers = node.reg()?.next()?;
    let size = registers.size?;
    if STATUS + size_of::<u32>() > size {
        return None;
    }

    let start = registers.starting_address as usize;
    let address = super::paging::device_to_virt(start);
    ADDRESS.store(address, Ordering::Relaxed);
    Some(Region { start, size })
}

/// Wait until everything this CPU has written is where devices read it, once the registers
/// are mapped.
pub fn drain_writes() {
    // SAFETY: only waits for the CPU's own writes.
    unsafe { asm!("dsb sy", options(nostack)) };

    let address = ADDRESS.load(Ordering::Relaxed);
    if address == 0 {
        return;
    }

    EMPTYING.lock(|| {});
    let empty = (address + EMPTY) as *mut u32;
    let status = (address + STATUS) as *const u32;
    // SAFETY: the registers are mapped by `paging::init`, for the kernel alone.
    unsafe {
        empty.write_volatile(0);
        empty.write_volatile(1);
        while status.read_volatile() & IS_EMPTY == 0 {}
    }
    EMPTYING.unlock();
}
