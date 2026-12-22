//! Sv39 page tables and their entries: the format the hardware reads, and
//! finding the entry for an address in a tree of tables. `super::boot` and
//! `super::user` build and change address spaces with these.
//!
//! Tables are named by physical address, as entries name them, and reached
//! through the direct map. They are reached through raw pointers, an entry
//! at a time, never through a reference to a whole table: the tables of an
//! address space are reached from several places (the ASID table, frame and
//! table capabilities, a walk in progress), and the kernel holds no
//! reference to one across a call. Tables are only edited with interrupts
//! off on the one hart; the hardware walker's reads are ordered by
//! `sfence.vma`.

use bitflags::bitflags;

use super::phys_to_virt;
use crate::mm::{PAGE_SIZE, Perms};

/// Entries in a table.
pub(super) const ENTRIES: usize = 512;
/// Levels of tables: the root is at level 2, and a leaf at level 0 maps a
/// 4 KiB page.
pub(super) const LEVELS: usize = 3;

bitflags! {
    /// The bits of a page table entry that aren't its address (Sv39).
    #[derive(Clone, Copy)]
    pub(super) struct Flags: u64 {
        /// The entry means something: without it the hardware ignores the
        /// rest and faults.
        const VALID = 1 << 0;
        const READ = 1 << 1;
        const WRITE = 1 << 2;
        const EXECUTE = 1 << 3;
        /// User mode may use the page, and the kernel may not.
        const USER = 1 << 4;
        /// The same in every address space (the kernel's mappings), so its
        /// translation is good under any ASID.
        const GLOBAL = 1 << 5;
        /// The page was used, and written. Both are set up front, so
        /// hardware that doesn't set them itself doesn't fault on first use
        /// (Svade).
        const ACCESSED = 1 << 6;
        const DIRTY = 1 << 7;
        /// CHERI-RISC-V (RVY) `pte.y`: tagged capabilities may be stored
        /// to the page and keep their tags when loaded. Only with the
        /// `cheri` feature; without CHERI the bit is reserved.
        const CAP = 1 << 58;
    }
}

impl Flags {
    /// The flags of a user page with access rights `perms`.
    pub(super) fn user(perms: Perms) -> Flags {
        let mut flags = Flags::USER | Flags::VALID | Flags::ACCESSED | Flags::DIRTY;
        flags.set(Flags::READ, perms.contains(Perms::READ));
        flags.set(Flags::WRITE, perms.contains(Perms::WRITE));
        flags.set(Flags::EXECUTE, perms.contains(Perms::EXECUTE));
        let capabilities = cfg!(feature = "cheri") && perms.contains(Perms::CAPABILITIES);
        flags.set(Flags::CAP, capabilities);
        flags
    }
}

/// A page table entry: a physical address (of a page, or of the table one
/// level down) and flags.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(super) struct Entry(u64);

impl Entry {
    /// An entry that maps nothing.
    pub(super) const EMPTY: Entry = Entry(0);

    pub(super) fn new(pa: usize, flags: Flags) -> Self {
        Entry(((pa >> 12) as u64) << 10 | flags.bits())
    }

    pub(super) fn is_valid(self) -> bool {
        self.0 & Flags::VALID.bits() != 0
    }

    /// Whether it maps a page, rather than pointing at a table one level
    /// down.
    pub(super) fn is_leaf(self) -> bool {
        self.0 & (Flags::READ | Flags::WRITE | Flags::EXECUTE).bits() != 0
    }

    /// The physical address it holds: a page's if a leaf, else a table's.
    pub(super) fn pa(self) -> usize {
        ((self.0 >> 10) as usize & ((1 << 44) - 1)) << 12
    }

    pub(super) fn flags(self) -> Flags {
        Flags::from_bits_truncate(self.0)
    }
}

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
pub(super) unsafe fn entry(pa: usize, i: usize) -> Entry {
    // SAFETY: a page table in the direct map (caller's guarantee); one
    // entry, copied out.
    unsafe { (*table_at(pa)).0[i] }
}

/// Set entry `i` of the page table at physical address `pa`.
///
/// # Safety
/// As for `entry`.
pub(super) unsafe fn set_entry(pa: usize, i: usize, value: Entry) {
    // SAFETY: as in `entry`; one entry, written in place.
    unsafe { (*table_at(pa)).0[i] = value };
}

/// Bytes mapped by one entry at `level` (0 = 4 KiB, 1 = 2 MiB, 2 = 1 GiB).
pub(super) const fn level_size(level: usize) -> usize {
    PAGE_SIZE << (9 * level)
}

/// Which entry of a table at `level` translates `va`.
pub(super) const fn index(va: usize, level: usize) -> usize {
    (va >> (12 + 9 * level)) & (ENTRIES - 1)
}

/// The entry at `level` for `va` in the tree rooted at `root`, if the tables
/// above it exist (and aren't leaves).
///
/// # Safety
/// `root` must be the root of a live page-table tree. The pointer is valid
/// until the table holding the entry is unmapped or reused; callers use it
/// at once.
pub(super) unsafe fn entry_at(root: usize, va: usize, level: usize) -> Option<*mut Entry> {
    let mut table = root;
    for above in (level + 1..LEVELS).rev() {
        // SAFETY: `table` is the root or a table a valid non-leaf entry of
        // the tree points at, so a live page table.
        let next = unsafe { entry(table, index(va, above)) };
        if !next.is_valid() || next.is_leaf() {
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
pub(in crate::arch) unsafe fn clear_table(pa: usize) {
    // SAFETY: a page table in the direct map (caller's guarantee); the
    // whole table, written in place.
    unsafe { (*table_at(pa)).0 = [Entry::EMPTY; ENTRIES] };
}
