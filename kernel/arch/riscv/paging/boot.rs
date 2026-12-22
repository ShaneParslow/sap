//! Building address spaces at boot, before there are capabilities: the
//! kernel's own, which replaces the entry code's boot page table, and the
//! root task's. Page tables come from the boot allocator, and mistakes
//! panic. Afterwards address spaces are changed through capabilities
//! (`super::user`).

use core::sync::atomic::Ordering;

use riscv::register::satp;

use super::table::{Entry, Flags, LEVELS, clear_table, entry, index, level_size, set_entry};
use super::{KERNEL_ROOT, KERNEL_VBASE, PHYSMAP_SIZE, USER_END};
use super::{make_root, phys_to_virt, tlb, virt_to_phys};
use crate::boot::{BootInfo, Region};
use crate::mm::{BootAllocator, PAGE_SIZE, Perms};

/// The kernel's writable memory: with CHERI it may hold capabilities, since
/// TCBs (in the direct map) hold user registers whole.
/// (User pages may when the mapper asks: `attr::CAPABILITIES`.)
const KERNEL_RW: Flags = {
    let rw = Flags::READ.union(Flags::WRITE).union(Flags::GLOBAL);
    if cfg!(feature = "cheri") {
        rw.union(Flags::CAP)
    } else {
        rw
    }
};
/// The kernel's code.
const KERNEL_RX: Flags = Flags::READ.union(Flags::EXECUTE).union(Flags::GLOBAL);
/// The kernel's constants.
const KERNEL_RO: Flags = Flags::READ.union(Flags::GLOBAL);

// Where the image's sections end (linker.ld).
unsafe extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_end: u8;
    static __kernel_end: u8;
}

/// The physical memory the kernel image occupies, which nothing else may be
/// given.
pub fn kernel_image() -> Region {
    let start = &raw const __kernel_start as usize;
    let end = &raw const __kernel_end as usize;
    Region {
        start: virt_to_phys(start),
        size: end - start,
    }
}

/// Build the kernel's address space and switch to it, replacing the entry
/// code's boot page table. It maps the kernel image and, in the direct map,
/// all RAM and `devices` (the ranges their registers are at).
pub fn init(boot: &BootInfo, devices: &[Region], alloc: &mut BootAllocator) {
    let mut space = AddressSpace::new(alloc);
    map_image(&mut space, alloc);
    map_direct(&mut space, boot, devices, alloc);

    // SAFETY: the image, the direct map of RAM (which holds every page
    // table and the device tree) and the devices in use are all mapped.
    unsafe { space.activate() };
    KERNEL_ROOT.store(space.root, Ordering::Relaxed);

    let asid_bits = tlb::probe_asid_bits();
    crate::info!(
        "paging: Sv39 on, image {:#x} -> {:#x}, {} page-table frame(s), {} ASID bits",
        KERNEL_VBASE,
        kernel_image().start,
        alloc.allocated(),
        asid_bits
    );
}

/// Map the kernel image where it is linked, each section with only the
/// access it needs.
fn map_image(space: &mut AddressSpace, alloc: &mut BootAllocator) {
    let text_end = &raw const __text_end as usize;
    let rodata_end = &raw const __rodata_end as usize;
    let image_end = KERNEL_VBASE + kernel_image().size;

    let sections = [
        (KERNEL_VBASE, text_end, KERNEL_RX),
        (text_end, rodata_end, KERNEL_RO),
        (rodata_end, image_end, KERNEL_RW),
    ];
    for (start, end, flags) in sections {
        space.map(start, virt_to_phys(start), end - start, flags, alloc);
    }
}

/// Map all RAM and `devices` in the direct map, readable and writable but
/// never executable.
fn map_direct(
    space: &mut AddressSpace,
    boot: &BootInfo,
    devices: &[Region],
    alloc: &mut BootAllocator,
) {
    // TODO: skip reservations marked `no-map` (OpenSBI's own memory, which
    // PMP protects anyway) once the device-tree parser records the flag.
    for ram in boot.memory.iter() {
        assert!(
            ram.end() <= PHYSMAP_SIZE,
            "paging: RAM above {PHYSMAP_SIZE:#x} needs Sv48"
        );
        space.map(
            phys_to_virt(ram.start),
            ram.start,
            ram.size,
            KERNEL_RW,
            alloc,
        );
    }

    for device in devices {
        let start = device.start & !(PAGE_SIZE - 1);
        let size = (device.end() - start).next_multiple_of(PAGE_SIZE);
        space.map(phys_to_virt(start), start, size, KERNEL_RW, alloc);
    }
}

/// An address space being built at boot: a page-table tree, by the physical
/// address of its root.
pub struct AddressSpace {
    root: usize,
}

impl AddressSpace {
    /// An address space with nothing mapped, not even the kernel.
    fn new(alloc: &mut BootAllocator) -> Self {
        Self {
            root: alloc_table(alloc),
        }
    }

    /// A user address space with nothing mapped but the kernel (`make_root`),
    /// for the root task.
    pub fn new_user(alloc: &mut BootAllocator) -> Self {
        let space = Self::new(alloc);
        // SAFETY: a table just made, in no tree.
        unsafe { make_root(space.root) };
        space
    }

    /// Map `size` bytes of user memory at `va` (below `USER_END`) to physical
    /// `pa`, with access rights `perms`. As `map` otherwise.
    pub fn map_user(
        &mut self,
        va: usize,
        pa: usize,
        size: usize,
        perms: Perms,
        alloc: &mut BootAllocator,
    ) {
        let user = va + size <= USER_END;
        assert!(user, "map_user: {va:#x} is not a user address");

        self.map(va, pa, size, Flags::user(perms), alloc);
    }

    /// Map `size` bytes at `va` to physical `pa` with the largest pages that
    /// fit. All three must be page-aligned. Panics if anything is already
    /// mapped there.
    fn map(&mut self, va: usize, pa: usize, size: usize, flags: Flags, alloc: &mut BootAllocator) {
        let aligned = (va | pa | size) % PAGE_SIZE == 0;
        assert!(aligned, "map: unaligned {va:#x} -> {pa:#x} ({size:#x})");

        let mut offset = 0;
        while offset < size {
            let fits = |&level: &usize| {
                let page = level_size(level);
                (va + offset) % page == 0 && (pa + offset) % page == 0 && size - offset >= page
            };
            let level = (0..LEVELS).rev().find(fits).unwrap_or(0);

            self.map_page(va + offset, pa + offset, level, flags, alloc);
            offset += level_size(level);
        }
    }

    /// Map one page at `va` to physical `pa`, of the size `level` implies,
    /// making the tables above it that are missing.
    fn map_page(
        &mut self,
        va: usize,
        pa: usize,
        level: usize,
        flags: Flags,
        alloc: &mut BootAllocator,
    ) {
        // Every table in this tree was made by `alloc_table` for it, so each
        // `table` below is a live page table.
        let mut table = self.root;
        for above in (level + 1..LEVELS).rev() {
            let i = index(va, above);
            // SAFETY: `table` is a table of this tree (above).
            let mut next = unsafe { entry(table, i) };
            if !next.is_valid() {
                next = Entry::new(alloc_table(alloc), Flags::VALID);
                // SAFETY: as above.
                unsafe { set_entry(table, i, next) };
            }
            assert!(!next.is_leaf(), "map: {va:#x} is inside a larger page");
            table = next.pa();
        }

        let i = index(va, level);
        // SAFETY: as above.
        let old = unsafe { entry(table, i) };
        assert!(!old.is_valid(), "map: {va:#x} is already mapped");
        let leaf = Entry::new(pa, flags | Flags::VALID | Flags::ACCESSED | Flags::DIRTY);
        // SAFETY: as above.
        unsafe { set_entry(table, i, leaf) };
    }

    /// Physical address of the root table.
    pub fn root(&self) -> usize {
        self.root
    }

    /// Switch this hart to this address space.
    ///
    /// # Safety
    /// Everything the kernel is about to touch, including its own code,
    /// stack and the direct map it uses for page tables, must be mapped.
    unsafe fn activate(&self) {
        // SAFETY: everything the kernel touches next is mapped in this space
        // (caller's guarantee). ASID 0 is the kernel's own.
        unsafe { satp::set(satp::Mode::Sv39, 0, self.root >> 12) };
        riscv::asm::sfence_vma_all();
    }
}

/// A new, empty page table from the boot allocator.
fn alloc_table(alloc: &mut BootAllocator) -> usize {
    let pa = alloc.alloc_frame();
    // SAFETY: a frame just allocated, in the direct map, used by nothing
    // else.
    unsafe { clear_table(pa) };
    pa
}
