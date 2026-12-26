//! Page tables: building address spaces and changing them. Three levels of tables with
//! 512 entries, for pages of 4 KiB, 2 MiB and 1 GiB, on every machine so far.
//!
//! What an entry consists of, where the kernel is in an address space, and switching
//! between them is the architecture's (`crate::arch::paging`).
//!
//! - `table`: tables themselves, and finding an entry.
//! - `boot`: building the kernel's address space and the root task's at
//!   boot, with memory from the boot allocator.
//! - `user`: changing a user address space at run time, with page tables
//!   and pages that are capabilities' (`crate::vspace` checks those).

mod boot;
mod table;
mod user;

#[cfg_attr(target_arch = "arm", expect(unused_imports))] // TODO: the same on Arm (step 8).
pub use boot::activate_kernel;
pub use boot::{AddressSpace, init, kernel_image};
pub use table::clear_table;
#[cfg(feature = "audit")]
pub use user::points_at;
pub use user::walk_user;
pub use user::{MapError, UserMapping, clear_entry, install_table, make_root, map_user_page};

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arch::PHYSMAP_SIZE;

/// log2 of the largest untyped region: the smallest power of two that holds
/// the direct map, so any RAM the kernel can reach fits in one region (2^38
/// bytes on Sv39, seL4's bound on 64-bit RISC-V too). Larger memory is
/// handed out as several regions.
pub const MAX_UNTYPED_BITS: usize = PHYSMAP_SIZE.next_power_of_two().ilog2() as usize;

/// Physical address of the root table of the kernel's address space.
static KERNEL_ROOT: AtomicUsize = AtomicUsize::new(0);

/// Physical address of the root table of the kernel's address space.
pub fn kernel_root() -> usize {
    KERNEL_ROOT.load(Ordering::Relaxed)
}
