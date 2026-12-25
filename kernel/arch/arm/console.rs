//! The kernel's console: a serial port, either a PL011, Arm's own design, which QEMU's
//! machine has, or one that is like the PC's (the 16550), which most boards have. Firmware,
//! or QEMU, set it up.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use fdt::Fdt;

use crate::boot::Region;

/// The PL011's flags, one of which says that there is no room for more to send.
const PL011: &str = "arm,pl011";
const PL011_FLAGS: usize = 0x18;
const PL011_FULL: u32 = 1 << 5;

/// The number of the 16550's line status register, a bit of which says that there is room.
/// How far its registers are from each other differs.
const PC: &str = "ns16550a";
const PC_STATUS: usize = 5;
const PC_ROOM: u32 = 1 << 5;

/// Its kernel address, where what is written to it is sent; 0 until it is found.
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
/// How far from there the register is that says whether there is room; which bit of it says
/// so; and what that bit is then, 0 or itself.
static STATUS: AtomicUsize = AtomicUsize::new(0);
static BIT: AtomicU32 = AtomicU32::new(0);
static WITH_ROOM: AtomicU32 = AtomicU32::new(0);

/// Find it in the device tree. Returns where its registers are, for the caller to map
/// before it calls `init`.
pub fn find(tree: &Fdt<'static>) -> Option<Region> {
    let node = tree.find_compatible(&[PL011, PC])?;
    let registers = node.reg()?.next()?;

    let (status, bit, with_room) = if node.compatible()?.all().any(|name| name == PC) {
        let shift = node
            .property("reg-shift")
            .and_then(|shift| shift.as_usize());
        (PC_STATUS << shift.unwrap_or(0), PC_ROOM, PC_ROOM)
    } else {
        (PL011_FLAGS, PL011_FULL, 0)
    };
    STATUS.store(status, Ordering::Relaxed);
    BIT.store(bit, Ordering::Relaxed);
    WITH_ROOM.store(with_room, Ordering::Relaxed);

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

    // Bytes, which every kind of port takes.
    let data = address as *mut u8;
    let status = (address + STATUS.load(Ordering::Relaxed)) as *const u8;
    let bit = BIT.load(Ordering::Relaxed);
    let with_room = WITH_ROOM.load(Ordering::Relaxed);
    for &byte in bytes {
        // SAFETY: the port's registers, which are mapped (`init`); reading whether there is
        // room changes nothing.
        while u32::from(unsafe { status.read_volatile() }) & bit != with_room {}
        // SAFETY: as above; a write sends the byte.
        unsafe { data.write_volatile(byte) };
    }
}
