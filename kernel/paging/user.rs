//! Changing a user address space at run time, and walking one. Page tables
//! and pages come from capabilities: `crate::vspace` checks those,
//! records what is mapped where, and flushes the TLB; here only the tables
//! change. A missing table is an error, never allocated: user code installs
//! each one itself, as in seL4.

use core::sync::atomic::Ordering;

use super::KERNEL_ROOT;
use super::table::{ENTRIES, LEVELS, entry, entry_at, index, level_size, set_entry};
use crate::arch::paging::{Entry, KERNEL_IN_EVERY_ROOT, USER_ROOT_ENTRIES, order_table_writes};
use crate::mm::Perms;

/// Why a mapping couldn't be made.
pub enum MapError {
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
pub unsafe fn install_table(root: usize, va: usize, pt: usize) -> Result<(usize, usize), MapError> {
    let mut table = root;
    for level in (1..LEVELS).rev() {
        let i = index(va, level);
        // SAFETY: `table` is the root or a table a valid non-leaf entry
        // points at.
        let next = unsafe { entry(table, i) };
        if !next.is_valid() {
            // The table was just emptied, which the hardware must see before it finds it.
            order_table_writes();
            // SAFETY: as above.
            unsafe { set_entry(table, i, Entry::table(pt)) };
            let span = level_size(level);
            return Ok((level - 1, va & !(span - 1)));
        }

        if next.is_leaf(level) {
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
pub unsafe fn map_user_page(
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
        *place = Entry::user_page(pa, level, perms);
    }
    Ok(())
}

/// Whether the entry for `va` at `level`, in the tree at `root`, points at
/// the page or table at physical `pa`.
///
/// # Safety
/// `root` must be the root of a live page-table tree.
pub unsafe fn points_at(root: usize, va: usize, level: usize, pa: usize) -> bool {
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
/// it did; the caller must then flush the TLB (`crate::arch::paging`).
///
/// # Safety
/// `root` must be the root of a live page-table tree.
pub unsafe fn clear_entry(root: usize, va: usize, level: usize, pa: usize) -> bool {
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
/// nothing mapped for user mode, and the kernel's entries if every root has them, whose
/// lower-level tables are shared.
///
/// TODO: a kernel mapping added later at the root level would not reach
/// existing address spaces. Today the kernel adds none after boot.
///
/// # Safety
/// `pa` must be a page table in no tree.
pub unsafe fn make_root(pa: usize) {
    let kernel = KERNEL_ROOT.load(Ordering::Relaxed);
    for i in 0..ENTRIES {
        let value = if KERNEL_IN_EVERY_ROOT && i >= USER_ROOT_ENTRIES {
            // SAFETY: the kernel's root is a live page table, and not `pa`
            // (which is in no tree).
            unsafe { entry(kernel, i) }
        } else {
            Entry::EMPTY
        };
        // SAFETY: pa is a page table (caller's guarantee).
        unsafe { set_entry(pa, i, value) };
    }
}

/// Something mapped for user mode in an address space.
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

/// Call `f` for every table and page for user mode in the address space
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
            USER_ROOT_ENTRIES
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
            if entry.is_leaf(level) {
                let size_bits = (12 + 9 * level) as u8;
                let writable = entry.is_writable();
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
