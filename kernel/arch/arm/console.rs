//! The kernel's console: a PL011, the serial port of Arm's own design that QEMU's
//! machine has. Firmware, or QEMU, set it up.
//!
//! TODO: the 16550-like port of the first board, once the kernel boots there.

use core::sync::atomic::{AtomicUsize, Ordering};

use fdt::Fdt;

use crate::boot::Region;

/// Its registers: the data to send, and flags, one of which says that there is no room
/// for more.
const DATA: usize = 0x00;
const FLAGS: usize = 0x18;
const FULL: u32 = 1 << 5;

/// Its kernel address, 0 until it is found.
static ADDRESS: AtomicUsize = AtomicUsize::new(0);

/// Find it in the device tree. Returns where its registers are, for the caller to map
/// before it calls `init`.
pub fn find(tree: &Fdt<'static>) -> Option<Region> {
    let registers = tree.find_compatible(&["arm,pl011"])?.reg()?.next()?;
    Some(Region {
        start: registers.starting_address as usize,
        size: registers.size?,
    })
}

/// Write to the one at `registers`, which are mapped, from now on.
pub fn init(registers: Region) {
    let address = super::paging::device_to_virt(registers.start);
    ADDRESS.store(address, Ordering::Relaxed);
}

/// Write `bytes`, waiting until there is room; nowhere, before there is a console.
pub fn write(bytes: &[u8]) {
    let address = ADDRESS.load(Ordering::Relaxed);
    if address == 0 {
        return;
    }

    let data = (address + DATA) as *mut u32;
    let flags = (address + FLAGS) as *const u32;
    for &byte in bytes {
        // SAFETY: the port's registers, which are mapped (`init`); reading flags changes
        // nothing.
        while unsafe { flags.read_volatile() } & FULL != 0 {}
        // SAFETY: as above; a write sends the byte.
        unsafe { data.write_volatile(u32::from(byte)) };
    }
}
