//! Changing a user address space at run time, and walking one. Page tables
//! and pages come from capabilities: `super::super::vspace` checks those,
//! records what is mapped where, and flushes the TLB; here only the tables
//! change. A missing table is an error, never allocated: user code installs
//! each one itself, as in seL4.

use core::sync::atomic::Ordering;

use super::KERNEL_ROOT;
use super::table::{ENTRIES, Entry, Flags, LEVELS, entry, entry_at, index, level_size, set_entry};
use crate::mm::Perms;

/// Root entries from here up map the kernel (the upper half of Sv39).
const KERNEL_HALF: usize = ENTRIES / 2;

/// Why a mapping couldn't be made.
pub(in crate::arch) enum MapError {
    /// No page table at this level covers the address yet.
    MissingTable,
    /// Something is already mapped there.
    Occupied,
}

/// Add the page table at physical `pt` to the tree at `root`, at the first
/// level below the root where `va` has no table yet. Returns that level and
/// the virtual address the new table covers from.
///
/// # Safety
/// `root` must be the root of a live page-table tree, and `pt` a page table
/// that is in no tree.
pub(in crate::arch) unsafe fn install_table(
    root: usize,
    va: usize,
    pt: usize,
) -> Result<(usize, usize), MapError> {
    let mut table = root;
    for level in (1..LEVELS).rev() {
        let i = index(va, level);
        // SAFETY: `table` is the root or a table a valid non-leaf entry
        // points at.
        let next = unsafe { entry(table, i) };
        if !next.is_valid() {
            // SAFETY: as above.
            unsafe { set_entry(table, i, Entry::new(pt, Flags::VALID)) };
            let span = level_size(level);
            return Ok((level - 1, va & !(span - 1)));
        }

        if next.is_leaf() {
            return Err(MapError::Occupied);
        }
        table = next.pa();
    }
    Err(MapError::Occupied)
}

/// Map a page at `va` to physical `pa`, with access rights `perms`, in the
/// tree at `root`. `level` implies its size (`level_size`). The tables above
/// it must exist.
///
/// # Safety
/// `root` must be the root of a live page-table tree.
pub(in crate::arch) unsafe fn map_user_page(
    root: usize,
    va: usize,
    pa: usize,
    level: usize,
    perms: Perms,
) -> Result<(), MapError> {
    // SAFETY: root is a live tree's root (caller's guarantee).
    let place = unsafe { entry_at(root, va, level) }.ok_or(MapError::MissingTable)?;
    // SAFETY: entry_at's pointer, used at once.
    unsafe {
        if (*place).is_valid() {
            return Err(MapError::Occupied);
        }
        *place = Entry::new(pa, Flags::user(perms));
    }
    Ok(())
}

/// Whether the entry for `va` at `level`, in the tree at `root`, points at
/// the page or table at physical `pa`.
///
/// # Safety
/// `root` must be the root of a live page-table tree.
pub(in crate::arch) unsafe fn points_at(root: usize, va: usize, level: usize, pa: usize) -> bool {
    // SAFETY: root is a live tree's root (caller's guarantee).
    let Some(place) = (unsafe { entry_at(root, va, level) }) else {
        return false;
    };
    // SAFETY: entry_at's pointer, used at once.
    let entry = unsafe { *place };
    entry.is_valid() && entry.pa() == pa
}

/// Unmap the page or table at physical `pa`: clear the entry for `va` at
/// `level`, in the tree at `root`, if it still points there. Returns whether
/// it did; the caller must then flush the TLB (`super::tlb`).
///
/// # Safety
/// `root` must be the root of a live page-table tree.
pub(in crate::arch) unsafe fn clear_entry(root: usize, va: usize, level: usize, pa: usize) -> bool {
    // SAFETY: root is a live tree's root (caller's guarantee).
    let found = unsafe { points_at(root, va, level, pa) };
    if found {
        // SAFETY: as above.
        let place = unsafe { entry_at(root, va, level) }.expect("paging: an entry just read");
        // SAFETY: entry_at's pointer, used at once.
        unsafe { *place = Entry::EMPTY };
    }
    found
}

/// Make the page table at physical `pa` the root of a new address space:
/// nothing mapped in the user half, and the kernel's upper half, whose
/// lower-level tables every address space shares.
///
/// TODO: a kernel mapping added later at the root level would not reach
/// existing address spaces. Today the kernel adds none after boot.
///
/// # Safety
/// `pa` must be a page table in no tree.
pub(in crate::arch) unsafe fn make_root(pa: usize) {
    let kernel = KERNEL_ROOT.load(Ordering::Relaxed);
    for i in 0..ENTRIES {
        let value = if i < KERNEL_HALF {
            Entry::EMPTY
        } else {
            // SAFETY: the kernel's root is a live page table, and not `pa`
            // (which is in no tree).
            unsafe { entry(kernel, i) }
        };
        // SAFETY: pa is a page table (caller's guarantee).
        unsafe { set_entry(pa, i, value) };
    }
}

/// Something mapped in the user half of an address space.
pub enum UserMapping {
    /// A page table at physical `pa` at `level` (0 or 1), covering virtual
    /// addresses from `va`.
    Table { pa: usize, va: usize, level: usize },

    /// A page of `1 << size_bits` bytes at physical `pa`, mapped at `va`.
    Page {
        pa: usize,
        va: usize,
        size_bits: u8,
        writable: bool,
    },
}

/// Call `f` for every table and page in the user half of the address space
/// rooted at `root`, tables before the pages they hold.
///
/// # Safety
/// `root` must be the root of a live page-table tree, and `f` must not
/// change the tree.
pub unsafe fn walk_user(root: usize, mut f: impl FnMut(UserMapping)) {
    /// Walk the table at physical `table`, at `level`, which maps from
    /// `base`.
    ///
    /// # Safety
    /// `table` must be a live page table.
    unsafe fn walk(table: usize, level: usize, base: usize, f: &mut impl FnMut(UserMapping)) {
        let entries = if level == LEVELS - 1 {
            KERNEL_HALF
        } else {
            ENTRIES
        };
        for i in 0..entries {
            // SAFETY: a live page table (caller's guarantee).
            let entry = unsafe { entry(table, i) };
            if !entry.is_valid() {
                continue;
            }

            let va = base + i * level_size(level);
            let pa = entry.pa();
            if entry.is_leaf() {
                let size_bits = (12 + 9 * level) as u8;
                let writable = entry.flags().contains(Flags::WRITE);
                f(UserMapping::Page {
                    pa,
                    va,
                    size_bits,
                    writable,
                });
            } else {
                let level = level - 1;
                f(UserMapping::Table { pa, va, level });
                // SAFETY: a valid non-leaf entry points at a live table.
                unsafe { walk(pa, level, va, f) };
            }
        }
    }

    // SAFETY: the caller passes a live tree's root (above).
    unsafe { walk(root, LEVELS - 1, 0, &mut f) };
}
