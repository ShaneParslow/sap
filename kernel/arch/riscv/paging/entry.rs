//! Entries of Sv39 page tables: the format the hardware reads.

use bitflags::bitflags;

use crate::mm::Perms;

bitflags! {
    /// The bits of a page table entry that aren't its address (Sv39).
    #[derive(Clone, Copy)]
    struct Flags: u64 {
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
    /// Those of every page that is mapped.
    const PAGE: Flags = Flags::VALID.union(Flags::ACCESSED).union(Flags::DIRTY);

    /// The flags that allow what `perms` does.
    fn allowing(perms: Perms) -> Flags {
        let mut flags = Flags::empty();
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
pub struct Entry(u64);

impl Entry {
    /// An entry that maps nothing.
    pub const EMPTY: Entry = Entry(0);

    fn new(pa: usize, flags: Flags) -> Self {
        Entry(((pa >> 12) as u64) << 10 | flags.bits())
    }

    /// An entry that points at the table at physical `pa`.
    pub fn table(pa: usize) -> Self {
        Entry::new(pa, Flags::VALID)
    }

    /// An entry of a table at `level` that maps the page at physical `pa` for user mode,
    /// with access rights `perms`.
    ///
    /// TODO: map device memory (`Perms::DEVICE`) strongly ordered and uncached, and RAM
    /// that devices use (`Perms::UNCACHED`) uncached, where the page table says so (Svpbmt,
    /// or the T-Head bits on the D1); QEMU and most boards fix it by address. Before a
    /// driver on the D1 that has more than registers.
    pub fn user_page(pa: usize, _level: usize, perms: Perms) -> Self {
        Entry::new(pa, Flags::PAGE | Flags::USER | Flags::allowing(perms))
    }

    /// The same for the kernel.
    pub fn kernel_page(pa: usize, _level: usize, perms: Perms) -> Self {
        Entry::new(pa, Flags::PAGE | Flags::GLOBAL | Flags::allowing(perms))
    }

    pub fn is_valid(self) -> bool {
        self.flags().contains(Flags::VALID)
    }

    /// Whether this entry of a table at `level` maps a page, rather than pointing at a
    /// table one level down.
    pub fn is_leaf(self, _level: usize) -> bool {
        let access = Flags::READ | Flags::WRITE | Flags::EXECUTE;
        self.flags().intersects(access)
    }

    /// Whether the page it maps can be written.
    pub fn is_writable(self) -> bool {
        self.flags().contains(Flags::WRITE)
    }

    /// The physical address it holds: a page's if a leaf, else a table's.
    pub fn pa(self) -> usize {
        ((self.0 >> 10) as usize & ((1 << 44) - 1)) << 12
    }

    fn flags(self) -> Flags {
        Flags::from_bits_truncate(self.0)
    }
}
