//! Starting the second CPU of SigmaStar's chips, which have no firmware to ask
//! (`super::psci`). It waits in the chip's boot ROM for an event (WFE), and then looks whether
//! it is to go on somewhere: registers have the address. Linux does this in
//! `arch/arm/mach-mstar/mstarv7.c`, but there with an interrupt, which alone doesn't wake it.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering};

use fdt::Fdt;

use crate::boot::Region;

/// The offsets of the registers, of 16 bits: the halves of the physical address, and the one
/// that says, with `IS_SET`, that they are set.
const ADDRESS_HIGH: usize = 0x4c;
const ADDRESS_LOW: usize = 0x50;
const STATE: usize = 0x58;
const IS_SET: u16 = 0xbabe;

/// The id of the CPU they are for.
const SECOND: usize = 1;

/// The registers' kernel address; 0 if the machine has none.
static REGISTERS: AtomicUsize = AtomicUsize::new(0);

/// Find them in the device tree. Returns where they are, for the caller to have mapped for
/// the kernel.
pub fn find(tree: &Fdt<'static>) -> Option<Region> {
    let node = tree.find_compatible(&["mstar,smpctrl"])?;
    let registers = node.reg()?.next()?;
    let size = registers.size?;
    if STATE + size_of::<u16>() > size {
        return None;
    }

    let start = registers.starting_address as usize;
    let address = super::paging::device_to_virt(start);
    REGISTERS.store(address, Ordering::Relaxed);
    Some(Region { start, size })
}

/// Whether they are for the CPU that the machine calls `id`.
pub fn is_for(id: usize) -> bool {
    REGISTERS.load(Ordering::Relaxed) != 0 && id == SECOND
}

/// Have that CPU go on at the physical address `entry`, in secure supervisor mode with its MMU
/// and caches off. Call with the registers mapped.
pub fn start_cpu(entry: usize) {
    let write = |offset: usize, value: u16| {
        let register = (REGISTERS.load(Ordering::Relaxed) + offset) as *mut u16;
        // SAFETY: one of the registers, which `paging::init` maps for the kernel alone, and
        // which do nothing but what is said above.
        unsafe { register.write_volatile(value) };
    };
    write(ADDRESS_LOW, entry as u16);
    write(ADDRESS_HIGH, (entry >> 16) as u16);
    write(STATE, IS_SET);

    // SAFETY: only sends an event, once the registers are written.
    unsafe { asm!("dsb sy", "sev", options(nostack)) };
}
