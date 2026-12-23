//! Page tables and address spaces on RISC-V (Sv39): how virtual addresses
//! are laid out and translated, for the kernel and for user programs.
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
//! - `table`: entries and tables themselves, and finding an entry.
//! - `boot`: building the kernel's address space and the root task's at
//!   boot, with memory from the boot allocator.
//! - `user`: changing a user address space at run time, with page tables
//!   and pages that are capabilities' (`super::vspace` checks those).
//! - `tlb`: switching address spaces, and flushing stale translations.

mod boot;
mod table;
mod tlb;
mod user;

pub use boot::{AddressSpace, init, kernel_image};
pub(super) use table::clear_table;
pub use tlb::activate_root;
pub(super) use tlb::{flush_asid, flush_page};
#[cfg(feature = "audit")]
pub(super) use user::points_at;
pub(super) use user::{MapError, clear_entry, install_table, make_root, map_user_page};
pub use user::{UserMapping, walk_user};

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

/// log2 of the largest untyped region: the smallest power of two that holds
/// the direct map, so any RAM the kernel can reach fits in one region (2^38
/// bytes on Sv39, seL4's bound on 64-bit RISC-V too). Larger memory is
/// handed out as several regions.
pub const MAX_UNTYPED_BITS: usize = PHYSMAP_SIZE.next_power_of_two().ilog2() as usize;

/// Physical address the kernel image was loaded at, passed by the entry
/// code.
static KERNEL_PBASE: AtomicUsize = AtomicUsize::new(0);
/// Physical address of the root table of the kernel's address space, whose
/// upper half every user address space shares.
static KERNEL_ROOT: AtomicUsize = AtomicUsize::new(0);

/// Record where the image was loaded. Called first thing at boot:
/// `virt_to_phys` needs it.
pub fn set_kernel_pbase(pa: usize) {
    KERNEL_PBASE.store(pa, Ordering::Relaxed);
}

/// The kernel virtual address of physical address `pa`, in the direct map.
pub fn phys_to_virt(pa: usize) -> usize {
    PHYSMAP_BASE + pa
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
