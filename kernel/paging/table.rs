//! Page tables, and finding the entry for an address in a tree of them. `super::boot`
//! and `super::user` build and change address spaces with these. What an entry
//! consists of is the architecture's (`crate::arch::paging::Entry`).
//!
//! Tables are named by physical address, as entries name them, and reached
//! through the direct map. They are reached through raw pointers, an entry
//! at a time, never through a reference to a whole table: the tables of an
//! address space are reached from several places (the ASID table, frame and
//! table capabilities, a walk in progress), and the kernel holds no
//! reference to one across a call. Only the CPU that has
//! the lock on capabilities edits them (`crate::slots::Writer`), or the one that boots;
//! what the hardware of any CPU still has of the old entries goes by flushing its
//! translations (`crate::arch::paging::flush_page`).

use crate::arch::paging::Entry;
use crate::arch::phys_to_virt;
use crate::mm::PAGE_SIZE;

/// Entries in a table.
pub const ENTRIES: usize = 512;
/// Levels of tables: the root is at level 2, and a leaf at level 0 maps a
/// 4 KiB page.
pub const LEVELS: usize = 3;

/// A page table, as the hardware reads it.
#[repr(C, align(4096))]
struct Table([Entry; ENTRIES]);

/// The table at physical address `pa`, through the direct map.
fn table_at(pa: usize) -> *mut Table {
    phys_to_virt(pa) as *mut Table
}

/// Entry `i` of the page table at physical address `pa`.
///
/// # Safety
/// `pa` must be a page table: a frame this module or a page-table
/// capability made one, in the direct map, not reused while it is read.
pub unsafe fn entry(pa: usize, i: usize) -> Entry {
    // SAFETY: a page table in the direct map (caller's guarantee); one
    // entry, copied out.
    unsafe { (*table_at(pa)).0[i] }
}

/// Set entry `i` of the page table at physical address `pa`.
///
/// # Safety
/// As for `entry`.
pub unsafe fn set_entry(pa: usize, i: usize, value: Entry) {
    // SAFETY: as in `entry`; one entry, written in place.
    unsafe { (*table_at(pa)).0[i] = value };
}

/// Bytes mapped by one entry at `level` (0 = 4 KiB, 1 = 2 MiB, 2 = 1 GiB).
pub const fn level_size(level: usize) -> usize {
    PAGE_SIZE << (9 * level)
}

/// Which entry of a table at `level` translates `va`.
pub const fn index(va: usize, level: usize) -> usize {
    (va >> (12 + 9 * level)) & (ENTRIES - 1)
}

/// The entry at `level` for `va` in the tree rooted at `root`, if the tables
/// above it exist (and aren't leaves).
///
/// # Safety
/// `root` must be the root of a live page-table tree. The pointer is valid
/// until the table holding the entry is unmapped or reused; callers use it
/// at once.
pub unsafe fn entry_at(root: usize, va: usize, level: usize) -> Option<*mut Entry> {
    let mut table = root;
    for above in (level + 1..LEVELS).rev() {
        // SAFETY: `table` is the root or a table a valid non-leaf entry of
        // the tree points at, so a live page table.
        let next = unsafe { entry(table, index(va, above)) };
        if !next.is_valid() || next.is_leaf(above) {
            return None;
        }
        table = next.pa();
    }

    // SAFETY: as above, for the table at `level`; the address of one entry.
    Some(unsafe { &raw mut (*table_at(table)).0[index(va, level)] })
}

/// Empty every entry of a page table: a new one, or one just unmapped, so
/// it starts empty wherever it is installed next.
///
/// # Safety
/// `pa` must be a page table, or memory to make one of, in the direct map
/// and in no tree.
pub unsafe fn clear_table(pa: usize) {
    // SAFETY: a page table in the direct map (caller's guarantee); the
    // whole table, written in place.
    unsafe { (*table_at(pa)).0 = [Entry::EMPTY; ENTRIES] };
}
