//! Building address spaces at boot, before there are capabilities: the
//! kernel's own, which replaces the entry code's boot page table, and the
//! root task's. Page tables come from the boot allocator, and mistakes
//! panic. Afterwards address spaces are changed through capabilities
//! (`super::user`).

use core::sync::atomic::Ordering;

use super::table::{LEVELS, clear_table, entry, index, level_size, set_entry};
use super::{KERNEL_ROOT, make_root};
use crate::arch::paging::{self, Entry, KERNEL_VBASE, device_to_virt, is_in_reach};
use crate::arch::{USER_END, phys_to_virt, virt_to_phys};
use crate::boot::{BootInfo, Region};
use crate::mm::{BootAllocator, PAGE_SIZE, Perms};

/// The kernel's writable memory: with CHERI it may hold capabilities, since
/// TCBs (in the direct map) hold user registers whole.
/// (User pages may when the mapper asks: `attr::CAPABILITIES`.)
const READ_WRITE: Perms = Perms::READ.union(Perms::WRITE).union(Perms::CAPABILITIES);
/// The kernel's code.
const CODE: Perms = Perms::READ.union(Perms::EXECUTE);
/// The registers of a device it uses.
const DEVICE: Perms = Perms::READ.union(Perms::WRITE).union(Perms::DEVICE);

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
/// all RAM and the registers of the devices the kernel uses.
pub fn init(boot: &BootInfo, alloc: &mut BootAllocator) {
    let mut space = AddressSpace::new(alloc);
    map_image(&mut space, alloc);
    map_direct(&mut space, boot, alloc);

    // SAFETY: the image, the direct map of RAM (which holds every page
    // table and the device tree) and the devices in use are all mapped.
    let asid_bits = unsafe { paging::activate_kernel(space.root) };
    KERNEL_ROOT.store(space.root, Ordering::Relaxed);
    crate::info!(
        "paging: {} on, image {:#x} -> {:#x}, {} page-table frame(s), {} ASID bits",
        paging::NAME,
        KERNEL_VBASE,
        kernel_image().start,
        alloc.allocated(),
        asid_bits
    );
}

/// Switch this CPU, which the boot CPU started, from the entry code's page table to the
/// kernel's address space.
#[cfg_attr(target_arch = "arm", expect(dead_code))] // TODO: the same on Arm (step 8).
pub fn activate_kernel() {
    // SAFETY: `init` made it with everything mapped that the kernel uses.
    unsafe { paging::activate_kernel(KERNEL_ROOT.load(Ordering::Relaxed)) };
}

/// Map the kernel image where it is linked, each section with only the
/// access it needs.
fn map_image(space: &mut AddressSpace, alloc: &mut BootAllocator) {
    let text_end = &raw const __text_end as usize;
    let rodata_end = &raw const __rodata_end as usize;
    let image_end = KERNEL_VBASE + kernel_image().size;

    let sections = [
        (KERNEL_VBASE, text_end, CODE),
        (text_end, rodata_end, Perms::READ),
        (rodata_end, image_end, READ_WRITE),
    ];
    for (start, end, perms) in sections {
        space.map_kernel(start, virt_to_phys(start), end - start, perms, alloc);
    }
}

/// Map all RAM and the kernel's devices in the direct map, readable and
/// writable but never executable.
fn map_direct(space: &mut AddressSpace, boot: &BootInfo, alloc: &mut BootAllocator) {
    // TODO: skip reservations marked `no-map` (OpenSBI's own memory, which
    // PMP protects anyway) once the device-tree parser records the flag.
    for ram in boot.memory.iter() {
        assert!(
            is_in_reach(ram.start, ram.end()),
            "paging: RAM at {:#x}..{:#x} is out of the kernel's reach",
            ram.start,
            ram.end()
        );
        let at = phys_to_virt(ram.start);
        space.map_kernel(at, ram.start, ram.size, READ_WRITE, alloc);
    }

    for device in boot.kernel_devices.iter() {
        let start = device.start & !(PAGE_SIZE - 1);
        let size = (device.end() - start).next_multiple_of(PAGE_SIZE);
        space.map_kernel(device_to_virt(start), start, size, DEVICE, alloc);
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

        let page = |pa, level| Entry::user_page(pa, level, perms);
        self.map(va, pa, size, page, alloc);
    }

    /// The same for the kernel.
    fn map_kernel(
        &mut self,
        va: usize,
        pa: usize,
        size: usize,
        perms: Perms,
        alloc: &mut BootAllocator,
    ) {
        let page = |pa, level| Entry::kernel_page(pa, level, perms);
        self.map(va, pa, size, page, alloc);
    }

    /// Map `size` bytes at `va` to physical `pa` with the largest pages that
    /// fit. All three must be page-aligned. `page` makes the entry for one, from its
    /// physical address and the level of the table it goes in. Panics if anything is
    /// already mapped there.
    fn map(
        &mut self,
        va: usize,
        pa: usize,
        size: usize,
        page: impl Fn(usize, usize) -> Entry,
        alloc: &mut BootAllocator,
    ) {
        let aligned = (va | pa | size) % PAGE_SIZE == 0;
        assert!(aligned, "map: unaligned {va:#x} -> {pa:#x} ({size:#x})");

        let mut offset = 0;
        while offset < size {
            let fits = |&level: &usize| {
                let bytes = level_size(level);
                (va + offset) % bytes == 0 && (pa + offset) % bytes == 0 && size - offset >= bytes
            };
            let level = (0..LEVELS).rev().find(fits).unwrap_or(0);

            self.map_page(va + offset, level, page(pa + offset, level), alloc);
            offset += level_size(level);
        }
    }

    /// Map one page at `va` with the entry `leaf`, in a table at `level`, making the
    /// tables above it that are missing.
    fn map_page(&mut self, va: usize, level: usize, leaf: Entry, alloc: &mut BootAllocator) {
        // Every table in this tree was made by `alloc_table` for it, so each
        // `table` below is a live page table.
        let mut table = self.root;
        for above in (level + 1..LEVELS).rev() {
            let i = index(va, above);
            // SAFETY: `table` is a table of this tree (above).
            let mut next = unsafe { entry(table, i) };
            if !next.is_valid() {
                next = Entry::table(alloc_table(alloc));
                // SAFETY: as above.
                unsafe { set_entry(table, i, next) };
            }
            assert!(!next.is_leaf(above), "map: {va:#x} is inside a larger page");
            table = next.pa();
        }

        let i = index(va, level);
        // SAFETY: as above.
        let old = unsafe { entry(table, i) };
        assert!(!old.is_valid(), "map: {va:#x} is already mapped");
        // SAFETY: as above.
        unsafe { set_entry(table, i, leaf) };
    }

    /// Physical address of the root table.
    pub fn root(&self) -> usize {
        self.root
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
