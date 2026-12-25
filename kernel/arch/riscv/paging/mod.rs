//! Address spaces on RISC-V (Sv39): how virtual addresses are laid out and
//! translated. `crate::paging` builds and changes the tables.
//!
//! Sv39 translates 39-bit virtual addresses through three levels of
//! 512-entry tables. An entry at any level may be a *leaf*, mapping a page
//! (4 KiB, 2 MiB or 1 GiB by level); otherwise it points at the table below.
//! The hardware walks the tree whose root the `satp` register names.
//!
//! Address space layout:
//!
//! | Range                             | Contents                              |
//! |-----------------------------------|---------------------------------------|
//! | 0 .. `USER_END`                   | the user program's (the lower half)   |
//! | `PHYSMAP_BASE` + physical address | the direct map: RAM, mapped devices   |
//! | `KERNEL_VBASE` .. image end       | the kernel image                      |
//!
//! The upper half is the same in every address space, so the kernel runs in
//! whichever is active.
//!
//! - `entry`: what an entry of a table consists of.
//! - `tlb`: switching address spaces, and flushing stale translations.

mod entry;
mod tlb;

pub use entry::Entry;
pub use tlb::{activate, activate_kernel, flush_asid, flush_page, order_table_writes};

use core::sync::atomic::{AtomicUsize, Ordering};

/// Physical address `p` is mapped at `PHYSMAP_BASE + p` (entry.rs agrees).
pub const PHYSMAP_BASE: usize = 0xFFFF_FFC0_0000_0000;
/// Where the kernel image is linked (linker.ld agrees).
pub const KERNEL_VBASE: usize = 0xFFFF_FFFF_8000_0000;
/// User virtual addresses are below this (the lower half of Sv39).
pub const USER_END: usize = 1 << 38;
/// Size of the direct-map window: from `PHYSMAP_BASE` up to the image
/// window. Sv39 can't direct-map RAM above 254 GiB; a machine with more
/// would need Sv48. The boot page table maps the whole window (entry.rs).
pub const PHYSMAP_SIZE: usize = 254 << 30;
/// The physical addresses that devices may be at are below this.
///
/// TODO: those beyond the direct map, once a board has devices there.
pub const DEVICES_END: usize = PHYSMAP_SIZE;

/// The entries of a root table that are for user addresses: the lower half.
pub const USER_ROOT_ENTRIES: usize = 256;
/// Every root table has the kernel's entries too, as there is one root at a time.
pub const KERNEL_IN_EVERY_ROOT: bool = true;

/// What the machine calls this kind of translation.
pub const NAME: &str = "Sv39";

/// Physical address the kernel image was loaded at, passed by the entry
/// code.
static KERNEL_PBASE: AtomicUsize = AtomicUsize::new(0);

/// Record where the image was loaded. Called first thing at boot:
/// `virt_to_phys` needs it.
pub fn set_kernel_pbase(pa: usize) {
    KERNEL_PBASE.store(pa, Ordering::Relaxed);
}

/// The kernel virtual address of physical address `pa`, in the direct map.
pub fn phys_to_virt(pa: usize) -> usize {
    PHYSMAP_BASE + pa
}

/// Whether the direct map has room for the physical memory at `start..end`.
pub fn is_in_reach(_start: usize, end: usize) -> bool {
    end <= PHYSMAP_SIZE
}

/// The kernel virtual address of the registers of a device it uses, at physical address
/// `pa`: in the direct map too.
pub fn device_to_virt(pa: usize) -> usize {
    phys_to_virt(pa)
}

/// The physical address behind a kernel virtual address, in the image or the
/// direct map.
pub fn virt_to_phys(va: usize) -> usize {
    if va >= KERNEL_VBASE {
        va - KERNEL_VBASE + KERNEL_PBASE.load(Ordering::Relaxed)
    } else if va >= PHYSMAP_BASE {
        va - PHYSMAP_BASE
    } else {
        panic!("virt_to_phys: {va:#x} is not a kernel address")
    }
}
