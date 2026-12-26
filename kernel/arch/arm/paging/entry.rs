//! Entries of page tables in Arm's long-descriptor format, which the hardware reads.

use bitflags::bitflags;

use crate::mm::Perms;

bitflags! {
    /// The bits of an entry that aren't its address.
    #[derive(Clone, Copy)]
    struct Flags: u64 {
        /// The entry means something: without it the hardware ignores the rest and
        /// faults.
        const VALID = 1 << 0;
        /// The entry points at a table; or, in a table of the last level, maps a page,
        /// where an entry without it means nothing.
        const TABLE_OR_PAGE = 1 << 1;
        /// The kind of memory, by its number in `super::MEMORY_ATTRIBUTES`: normal, or
        /// normal but not cached. A device's with neither.
        const NORMAL = 1 << 2;
        const UNCACHED = 2 << 2;
        /// User mode may use the page. The kernel may do the same with it.
        const USER = 1 << 6;
        /// Nobody may write.
        const READ_ONLY = 1 << 7;
        /// Kept coherent with the other CPUs' caches (inner shareable). Device memory
        /// always is.
        const SHAREABLE = 0b11 << 8;
        /// The page was used. Set up front, as the hardware faults without it.
        const ACCESSED = 1 << 10;
        /// Only for the address space it is in: its translation is cached with the ASID.
        /// The kernel's mappings are without, as they are good in all.
        const NOT_GLOBAL = 1 << 11;
        /// The kernel can't execute it; and nobody can.
        const KERNEL_NEVER_EXECUTES = 1 << 53;
        const NEVER_EXECUTED = 1 << 54;
    }
}

impl Flags {
    /// The flags of a page of a table at `level` that allow what `perms` does. Whatever
    /// is mapped can be read: the format has nothing for less.
    fn page(level: usize, perms: Perms) -> Flags {
        let mut flags = Flags::VALID | Flags::ACCESSED | Flags::SHAREABLE;
        flags.set(Flags::TABLE_OR_PAGE, level == 0);
        let kind = if perms.contains(Perms::DEVICE) {
            Flags::empty()
        } else if perms.contains(Perms::UNCACHED) {
            Flags::UNCACHED
        } else {
            Flags::NORMAL
        };
        flags |= kind;
        flags.set(Flags::READ_ONLY, !perms.contains(Perms::WRITE));
        let is_code = perms.contains(Perms::EXECUTE) && !perms.contains(Perms::DEVICE);
        flags.set(Flags::NEVER_EXECUTED, !is_code);
        flags
    }
}

/// The bits of an entry that are a physical address, of 40 bits.
const ADDRESS: u64 = 0xff_ffff_f000;

/// A page table entry: a physical address (of a page, or of the table one level down)
/// and flags.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Entry(u64);

impl Entry {
    /// An entry that maps nothing.
    pub const EMPTY: Entry = Entry(0);

    fn new(pa: usize, flags: Flags) -> Self {
        Entry(pa as u64 & ADDRESS | flags.bits())
    }

    /// An entry that points at the table at physical `pa`.
    pub fn table(pa: usize) -> Self {
        Entry::new(pa, Flags::VALID | Flags::TABLE_OR_PAGE)
    }

    /// An entry of a table at `level` that maps the page at physical `pa` for user mode,
    /// with access rights `perms`.
    pub fn user_page(pa: usize, level: usize, perms: Perms) -> Self {
        let user = Flags::USER | Flags::NOT_GLOBAL | Flags::KERNEL_NEVER_EXECUTES;
        Entry::new(pa, Flags::page(level, perms) | user)
    }

    /// The same for the kernel.
    pub fn kernel_page(pa: usize, level: usize, perms: Perms) -> Self {
        let mut flags = Flags::page(level, perms);
        let is_code = !flags.contains(Flags::NEVER_EXECUTED);
        flags.set(Flags::KERNEL_NEVER_EXECUTES, !is_code);
        Entry::new(pa, flags)
    }

    pub fn is_valid(self) -> bool {
        self.flags().contains(Flags::VALID)
    }

    /// Whether this entry of a table at `level` maps a page, rather than pointing at a
    /// table one level down.
    pub fn is_leaf(self, level: usize) -> bool {
        level == 0 || !self.flags().contains(Flags::TABLE_OR_PAGE)
    }

    /// Whether the page it maps can be written.
    pub fn is_writable(self) -> bool {
        !self.flags().contains(Flags::READ_ONLY)
    }

    /// The physical address it holds: a page's if a leaf, else a table's.
    pub fn pa(self) -> usize {
        (self.0 & ADDRESS) as usize
    }

    fn flags(self) -> Flags {
        Flags::from_bits_truncate(self.0)
    }
}
