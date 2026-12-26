//! Address spaces on 32-bit Arm (ARMv7-A with LPAE, the long-descriptor format): how
//! virtual addresses are laid out and translated. `crate::paging` builds and changes the
//! tables.
//!
//! 32-bit addresses are translated through up to three levels of tables with 64-bit
//! entries, as Sv39's: an entry maps a page (4 KiB, 2 MiB or 1 GiB by level) or points at
//! the table below. Arm counts levels from the root, 1 to 3; the kernel from the leaves,
//! 2 to 0.
//!
//! There are two roots at a time. TTBR0 has the program's, for the lower half of the
//! addresses, and TTBR1 the kernel's, for the upper half, which so stays mapped whatever
//! program runs.
//!
//! | Range                             | Contents                                       |
//! |-----------------------------------|------------------------------------------------|
//! | 0 .. `USER_END`                   | the user program's                             |
//! | `PHYSMAP_BASE` .. `DEVICES_BASE`  | the direct map: RAM, from `ram_base` on        |
//! | `DEVICES_BASE` .. `KERNEL_VBASE`  | registers of the devices that the kernel uses  |
//! | `KERNEL_VBASE` .. image end       | the kernel image                               |
//!
//! Half for each, because the kernel maps all RAM at once and boards in reach have up to
//! 1 GiB, while programs need room for what they map of a store.
//!
//! - `entry`: what an entry of a table consists of.
//! - `tlb`: switching address spaces, and flushing stale translations.

mod entry;
mod tlb;

pub use entry::Entry;
pub use tlb::{activate, activate_kernel, flush_asid, flush_page, order_table_writes};

use core::sync::atomic::{AtomicUsize, Ordering};

/// Where the direct map starts.
pub const PHYSMAP_BASE: usize = 0x8000_0000;
/// Where the registers of devices are, each at its physical address modulo the size of
/// this window: that keeps those of one board apart, or `crate::paging` panics.
const DEVICES_BASE: usize = 0xf000_0000;
/// Where the kernel image is linked (linker.ld agrees).
pub const KERNEL_VBASE: usize = 0xf800_0000;
/// User virtual addresses are below this.
pub const USER_END: usize = 0x8000_0000;
/// Size of the direct map: the most RAM there can be, from `ram_base` on.
pub const PHYSMAP_SIZE: usize = DEVICES_BASE - PHYSMAP_BASE;
/// The physical addresses that devices may be at are below this: all but the last page,
/// so that the end of a region is an address too.
///
/// TODO: those beyond 4 GiB, which the tables have room for, once a board has devices
/// there.
pub const DEVICES_END: usize = 0xffff_f000;

/// The direct map starts with the physical address that is a multiple of this, at or
/// below the image's: where RAM starts on boards.
pub const RAM_ALIGN: usize = 512 << 20;

/// The entries of a root table that are for user addresses: of 1 GiB each.
pub const USER_ROOT_ENTRIES: usize = USER_END >> 30;
/// The kernel's entries are in a root table of its own.
pub const KERNEL_IN_EVERY_ROOT: bool = false;

/// What the machine calls this kind of translation.
pub const NAME: &str = "LPAE";

/// The kinds of memory that entries choose from by number (the register MAIR0): 0 is
/// device memory, whose accesses happen as written but may be buffered; 1 is normal
/// memory, cached for reads and writes until written back; 2 is normal memory that isn't
/// cached.
pub const MEMORY_ATTRIBUTES: u32 = 0x0044_ff04;

/// How to translate (the register TTBCR): long descriptors (bit 31); TTBR0 for addresses
/// of 31 bits (T0SZ = 1), TTBR1 for the others (T1SZ = 0), with the ASID in TTBR0; and
/// walks of either read tables through the caches (inner and outer write-back, inner
/// shareable: 0x35 in each half).
pub const TRANSLATION: u32 = 0xb500_3501;

/// Physical address the kernel image was loaded at, passed by the entry code.
static KERNEL_PBASE: AtomicUsize = AtomicUsize::new(0);

/// Record where the image was loaded. Called first thing at boot: the direct map
/// depends on it.
pub fn set_kernel_pbase(pa: usize) {
    KERNEL_PBASE.store(pa, Ordering::Relaxed);
}

/// The physical address that the direct map starts with (entry.rs agrees).
pub fn ram_base() -> usize {
    KERNEL_PBASE.load(Ordering::Relaxed) & !(RAM_ALIGN - 1)
}

/// The kernel virtual address of the RAM at physical address `pa`, in the direct map.
pub fn phys_to_virt(pa: usize) -> usize {
    let offset = pa.wrapping_sub(ram_base());
    debug_assert!(
        offset < PHYSMAP_SIZE,
        "phys_to_virt: {pa:#x} isn't in the direct map"
    );
    PHYSMAP_BASE + offset
}

/// Whether the direct map has room for the physical memory at `start..end`.
pub fn is_in_reach(start: usize, end: usize) -> bool {
    let base = ram_base();
    start >= base && end - base <= PHYSMAP_SIZE
}

/// The kernel virtual address of the registers of a device it uses, at physical address
/// `pa`.
pub fn device_to_virt(pa: usize) -> usize {
    DEVICES_BASE + pa % (KERNEL_VBASE - DEVICES_BASE)
}

/// The physical address behind a kernel virtual address, in the image or the direct map.
pub fn virt_to_phys(va: usize) -> usize {
    if va >= KERNEL_VBASE {
        va - KERNEL_VBASE + KERNEL_PBASE.load(Ordering::Relaxed)
    } else if (PHYSMAP_BASE..DEVICES_BASE).contains(&va) {
        va - PHYSMAP_BASE + ram_base()
    } else {
        panic!("virt_to_phys: {va:#x} is not a kernel address")
    }
}
