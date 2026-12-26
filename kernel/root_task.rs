//! Loading the root task: the one program the kernel starts by itself, as
//! seL4 does. User programs load every other one (`user/lib/loader`), so this
//! is the only ELF loader in the kernel and it handles only what the user
//! build produces (`user/programs/root-task`, or `test-kernel` with
//! `SAP_ROOT`): a static, position-independent
//! executable whose only relocations are relative ones.
//!
//! The kernel also gives the root task all the authority there is, as
//! capabilities in a CNode it builds here: its own thread, CNode and address
//! space, the frames and page tables of its image, the firmware's
//! description of the machine, every byte of free memory as untyped memory,
//! the devices' registers as untyped device memory, and control of their
//! interrupts. Its boot-info page says where each is.

use elf::ElfBytes;
use elf::abi::{ET_DYN, PF_R, PF_W, PF_X, PT_LOAD};
use elf::endian::LittleEndian;
use elf::segment::{ProgramHeader, SegmentTable};
use sap_abi::root_task::{BootInfo, MAX_BOOT_UNTYPED, UntypedDesc, slot};
use sap_abi::{AddressRange, SlotRange, rights};

use crate::arch::{self, DEVICES_END, USER_END, UserContext};
use crate::boot::{self, Bytes, Region, Regions};
use crate::cap::Cap;
use crate::mm::{self, BootAllocator, PAGE_SIZE, Perms};
use crate::paging::{self, AddressSpace, MAX_UNTYPED_BITS, UserMapping};
use crate::slots::{self, SLOT_BITS, Slot};
use crate::thread::{self, MAX_PRIORITY, Tcb};
use crate::vspace::{self, FRAME_RIGHTS_ALL, PtMapping, VspaceCap};

static IMAGE: &[u8] = include_bytes!(env!("ROOT_TASK_ELF"));

/// Where the image is placed. Leaves the low pages unmapped so null pointer
/// accesses fault.
const LOAD_BASE: usize = 0x1_0000;
/// Enough for the kernel's tests (`user/programs/test-kernel`), which need the most.
const STACK_SIZE: usize = 32 * 1024;
/// The stack ends one page below the top of user space, leaving a guard.
const STACK_TOP: usize = USER_END - PAGE_SIZE;
/// The IPC buffer and boot-info pages sit below the stack, each after a
/// guard page.
const IPC_BUFFER_VA: usize = STACK_TOP - STACK_SIZE - 2 * PAGE_SIZE;
const BOOT_INFO_VA: usize = IPC_BUFFER_VA - 2 * PAGE_SIZE;
/// The addresses that nothing is mapped at end here, a guard page below those pages.
const ADDRESSES_END: usize = BOOT_INFO_VA - PAGE_SIZE;
/// The root task's address-space identifier.
const ASID: u16 = 1;
/// log2 of the number of slots in the root CNode, as seL4's default.
const CNODE_RADIX: usize = 12;

/// The root task's ELF file and its program headers.
type Elf = ElfBytes<'static, LittleEndian>;
type Segments = SegmentTable<'static, LittleEndian>;

/// Load the root task, give it every capability, and make it runnable on
/// the machine `boot` describes. The rest of free memory becomes its untyped
/// memory, so the boot allocator is used up here. The caller then starts the
/// scheduler.
pub fn start(boot: &boot::BootInfo, mut alloc: BootAllocator) {
    let _writer = slots::Writer::begin().expect("there is no thread to be stopped yet");
    let alloc = &mut alloc;
    let elf = Elf::minimal_parse(IMAGE).expect("root task: not an ELF file");
    let is_pie = elf.ehdr.e_machine == arch::program::MACHINE && elf.ehdr.e_type == ET_DYN;
    assert!(
        is_pie,
        "root task: not a position-independent executable for this machine"
    );
    let segments = elf.segments().expect("root task: no program headers");

    let image = load_image(&segments, alloc);
    let relocations = relocate(&elf, image.bytes);
    arch::sync_code(image.pa, image.bytes.len());
    let space = address_space(&segments, image.pa, alloc);

    let cnode = root_cnode(alloc);
    let frame = zeroed_frame(alloc);
    // SAFETY: a fresh, zeroed frame (the boot allocator hands each frame out
    // once), reached through the direct map; nothing else refers to it.
    let tcb = unsafe { Tcb::init(arch::phys_to_virt(frame)) };

    let mut caps = RootCaps {
        cnode,
        next: slot::FIRST_FREE,
    };
    fixed_caps(&mut caps, tcb, &space);
    let image_frames = image_frame_caps(&mut caps, space.root);
    let image_paging = image_table_caps(&mut caps, space.root);
    let device_tree = device_tree_caps(&mut caps, boot.devicetree);
    thread_slots(tcb, &caps, &space);

    let used_frames = alloc.allocated();
    // SAFETY: the boot-info page is a zeroed frame allocated above. It is
    // mapped into the root task's address space, but the root task doesn't
    // run before `start` returns, and nothing in the kernel reaches it
    // another way while this reference lives.
    let info = unsafe { &mut *(arch::phys_to_virt(space.boot_info) as *mut BootInfo) };
    let untyped = untyped_caps(&mut caps, alloc.free(), &device_memory(boot), info);
    let empty = SlotRange {
        start: caps.next,
        end: 1 << CNODE_RADIX,
    };
    fill_boot_info(info, image_frames, image_paging, untyped, empty);
    info.addresses = AddressRange {
        // After a guard page.
        start: LOAD_BASE + image.bytes.len() + PAGE_SIZE,
        end: ADDRESSES_END,
    };
    info.user_end = USER_END;
    if let Some(blob) = boot.devicetree {
        info.device_tree = device_tree;
        info.device_tree_offset = blob.start % PAGE_SIZE;
        info.device_tree_size = blob.size;
    }

    let entry = LOAD_BASE + elf.ehdr.e_entry as usize;
    let ram = || {
        let all = info.untyped_list[..untyped.len()].iter();
        all.filter(|region| region.is_device == 0)
    };
    let untyped_bytes: usize = ram().map(|region| 1usize << region.size_bits).sum();

    crate::info!(
        "root task: {} image, {relocations} relocation(s), entry {entry:#x}",
        Bytes(IMAGE.len())
    );
    crate::info!(
        "root task: {} frame(s), {} page table(s), {} untyped region(s) ({:#}) and {} of \
         device memory, {} boot frame(s), {} slot(s) free",
        image_frames.len(),
        image_paging.len(),
        ram().count(),
        Bytes(untyped_bytes),
        untyped.len() - ram().count(),
        used_frames,
        info.empty.len()
    );

    #[cfg(feature = "audit")]
    crate::audit::register_root_task(cnode_cap(cnode), tcb);

    // SAFETY: tcb is the root task's thread, initialized above, and on no
    // queue yet.
    unsafe { run(tcb, entry) };
}

/// The root task's image, copied into frames.
struct Image {
    /// The physical address of the first frame.
    pa: usize,
    /// All of the frames' bytes.
    bytes: &'static mut [u8],
}

/// The segments to load.
fn loads(segments: &Segments) -> impl Iterator<Item = ProgramHeader> + use<> {
    segments.iter().filter(|s| s.p_type == PT_LOAD)
}

/// Copy every segment into one contiguous run of frames, at the same
/// offsets it has in the address space; the gaps and .bss stay zero.
fn load_image(segments: &Segments, alloc: &mut BootAllocator) -> Image {
    let span = loads(segments)
        .map(|s| (s.p_vaddr + s.p_memsz) as usize)
        .max()
        .expect("root task: nothing to load");
    let pages = span.div_ceil(PAGE_SIZE);
    let pa = alloc.alloc_contiguous(pages);

    let start = arch::phys_to_virt(pa) as *mut u8;
    // SAFETY: the frames were just allocated, contiguous, and the direct map
    // covers them. They are mapped into the root task later, but it doesn't
    // run while the kernel uses this slice (only during `start`).
    let bytes = unsafe { core::slice::from_raw_parts_mut(start, pages * PAGE_SIZE) };
    bytes.fill(0);

    for s in loads(segments) {
        let offset = s.p_offset as usize;
        let vaddr = s.p_vaddr as usize;
        let filesz = s.p_filesz as usize;
        bytes[vaddr..vaddr + filesz].copy_from_slice(&IMAGE[offset..offset + filesz]);
    }
    Image { pa, bytes }
}

/// Apply relative relocations to `image`: each one stores load base +
/// addend at an offset in the image (pointers in statics, the GOT).
/// Returns how many there were.
fn relocate(elf: &Elf, image: &mut [u8]) -> usize {
    let headers = elf.section_headers_with_strtab();
    let (sections, strings) = headers.expect("root task: bad section headers");
    let sections = sections.expect("root task: no sections");
    let strings = strings.expect("root task: no strings");
    let is_rela_dyn = |name: &str| name == ".rela.dyn";

    let mut relocations = 0;
    for header in sections.iter() {
        if !strings.get(header.sh_name as usize).is_ok_and(is_rela_dyn) {
            continue;
        }

        let relas = elf.section_data_as_relas(&header);
        for rela in relas.expect("root task: bad relocations") {
            assert!(
                rela.r_type == arch::program::RELATIVE,
                "root task: unsupported relocation {}",
                rela.r_type
            );
            let at = rela.r_offset as usize;
            let value = (LOAD_BASE as i64 + rela.r_addend) as usize;
            image[at..at + size_of::<usize>()].copy_from_slice(&value.to_le_bytes());
            relocations += 1;
        }
    }
    relocations
}

/// The root task's address space and the pages the kernel fills for it.
struct RootSpace {
    /// The root page table.
    root: usize,
    /// Physical addresses of the IPC buffer and boot-info pages.
    ipc_buffer: usize,
    boot_info: usize,
}

/// Build the root task's address space: its segments at `LOAD_BASE` with
/// the image's permissions, its stack, its IPC buffer and its boot-info
/// page; then give it its ASID.
fn address_space(segments: &Segments, image_pa: usize, alloc: &mut BootAllocator) -> RootSpace {
    let mut space = AddressSpace::new_user(alloc);
    for s in loads(segments) {
        let start = s.p_vaddr as usize & !(PAGE_SIZE - 1);
        let end = (s.p_vaddr + s.p_memsz) as usize;
        let size = (end - start).next_multiple_of(PAGE_SIZE);

        let mut perms = Perms::empty();
        perms.set(Perms::READ, s.p_flags & PF_R != 0);
        perms.set(Perms::WRITE, s.p_flags & PF_W != 0);
        perms.set(Perms::EXECUTE, s.p_flags & PF_X != 0);
        assert!(
            !perms.contains(Perms::WRITE | Perms::EXECUTE),
            "root task: segment at {start:#x} is writable and executable"
        );
        space.map_user(LOAD_BASE + start, image_pa + start, size, perms, alloc);
    }

    let read_write = Perms::READ | Perms::WRITE;
    let stack = alloc.alloc_contiguous(STACK_SIZE / PAGE_SIZE);
    space.map_user(STACK_TOP - STACK_SIZE, stack, STACK_SIZE, read_write, alloc);

    let ipc_buffer = zeroed_frame(alloc);
    space.map_user(IPC_BUFFER_VA, ipc_buffer, PAGE_SIZE, read_write, alloc);
    let boot_info = zeroed_frame(alloc);
    space.map_user(BOOT_INFO_VA, boot_info, PAGE_SIZE, Perms::READ, alloc);

    vspace::assign_asid(ASID, space.root());
    RootSpace {
        root: space.root(),
        ipc_buffer,
        boot_info,
    }
}

/// Allocate the root CNode, empty; returns its kernel address.
fn root_cnode(alloc: &mut BootAllocator) -> usize {
    let bits = CNODE_RADIX + SLOT_BITS;
    let pa = alloc.alloc_contiguous(1 << (bits - 12));
    let cnode = arch::phys_to_virt(pa);
    // SAFETY: the table's frames were just allocated, contiguous, and the
    // direct map covers them; nothing else refers to them. Zeroed slots are
    // empty.
    unsafe { core::ptr::write_bytes(cnode as *mut u8, 0, 1 << bits) };
    cnode
}

/// The root task's capability to its CNode at `cnode`, guarded so a
/// full-width address resolves in it.
fn cnode_cap(cnode: usize) -> Cap {
    Cap::CNode {
        rights: rights::ALL as u8,
        ptr: cnode,
        radix: CNODE_RADIX as u8,
        guard_bits: (usize::BITS as usize - CNODE_RADIX) as u8,
        guard: 0,
    }
}

/// Frame rights for read-only pages.
const READ_ONLY: u8 = rights::READ as u8;

/// The root task's capability to its address space, rooted at `root`.
fn vspace_cap(root: usize) -> Cap {
    let mapping = PtMapping::Root { asid: ASID };
    Cap::Vspace(VspaceCap::PageTable { pa: root, mapping })
}

/// A capability to the 4 KiB frame at `pa`, mapped at `va`.
fn frame_cap(pa: usize, rights: u8, va: usize) -> Cap {
    Cap::Vspace(VspaceCap::Frame {
        size_bits: 12,
        rights,
        device: false,
        asid: ASID,
        pa,
        va,
    })
}

/// The capabilities in the root CNode's fixed slots (`sap_abi::root_task::slot`): its
/// thread, CNode, address space, IPC buffer, boot-info page, ASID pool and
/// interrupt control.
fn fixed_caps(caps: &mut RootCaps, tcb: *mut Tcb, space: &RootSpace) {
    let ipc_buffer = frame_cap(space.ipc_buffer, FRAME_RIGHTS_ALL, IPC_BUFFER_VA);
    let boot_info = frame_cap(space.boot_info, READ_ONLY, BOOT_INFO_VA);

    caps.put(slot::TCB, Cap::Thread { ptr: tcb as usize });
    caps.put(slot::CNODE, cnode_cap(caps.cnode));
    caps.put(slot::VSPACE, vspace_cap(space.root));
    caps.put(slot::IPC_BUFFER, ipc_buffer);
    caps.put(slot::BOOT_INFO, boot_info);
    caps.put(slot::ASID_POOL, Cap::Vspace(VspaceCap::AsidPool));
    caps.put(slot::INTERRUPT_CONTROL, Cap::InterruptControl);
}

/// Capabilities to every other frame mapped in the address space rooted at
/// `root`: the image's and the stack's. Returns the slots they fill.
fn image_frame_caps(caps: &mut RootCaps, root: usize) -> SlotRange {
    caps.range(|caps| {
        // SAFETY: `root` is the root task's address space, built by
        // `address_space`; the closure only reads what it is given.
        unsafe {
            paging::walk_user(root, |mapping| {
                let UserMapping::Page {
                    pa,
                    va,
                    size_bits,
                    writable,
                } = mapping
                else {
                    return;
                };
                if va == IPC_BUFFER_VA || va == BOOT_INFO_VA {
                    return;
                }

                let rights = if writable {
                    FRAME_RIGHTS_ALL
                } else {
                    READ_ONLY
                };
                caps.push(Cap::Vspace(VspaceCap::Frame {
                    size_bits,
                    rights,
                    device: false,
                    asid: ASID,
                    pa,
                    va,
                }));
            })
        }
    })
}

/// Capabilities to the page tables of the address space rooted at `root`.
/// Returns the slots they fill.
fn image_table_caps(caps: &mut RootCaps, root: usize) -> SlotRange {
    caps.range(|caps| {
        // SAFETY: `root` is the root task's address space, built by
        // `address_space`; the closure only reads what it is given.
        unsafe {
            paging::walk_user(root, |mapping| {
                if let UserMapping::Table { pa, va, level } = mapping {
                    let level = level as u8;
                    let mapping = PtMapping::Mapped {
                        asid: ASID,
                        va,
                        level,
                    };
                    caps.push(Cap::Vspace(VspaceCap::PageTable { pa, mapping }));
                }
            })
        }
    })
}

/// Fill the thread's own slots with copies of its CNode, address space and
/// IPC buffer capabilities, as in seL4.
fn thread_slots(tcb: *mut Tcb, caps: &RootCaps, space: &RootSpace) {
    let cnode = cnode_cap(caps.cnode);
    let vspace = vspace_cap(space.root);
    let buffer = vspace::unmapped_frame(space.ipc_buffer, 12, FRAME_RIGHTS_ALL, false);
    let buffer = Cap::Vspace(buffer);
    let copies = [
        (cnode, slot::CNODE, thread::CSPACE_ROOT_SLOT),
        (vspace, slot::VSPACE, thread::VSPACE_ROOT_SLOT),
        (buffer, slot::IPC_BUFFER, thread::IPC_BUFFER_SLOT),
    ];
    for (copy, source, index) in copies {
        // SAFETY: tcb is the live root thread (`start`); this only takes the
        // address of one of its slots, making no reference.
        let dest = unsafe { &raw mut (*tcb).slots[index] };
        // SAFETY: the source slot in the root CNode holds the original
        // (`fixed_caps`); the thread's slot is empty (`Tcb::init`). Both are
        // live, and no reference to either is held.
        unsafe { slots::insert_derived(copy, caps.slot(source), dest) };
    }

    // SAFETY: tcb is live; one field, no reference held.
    unsafe { (*tcb).ipc_buffer = IPC_BUFFER_VA };
}

/// Read-only capabilities to the frames holding the device tree `blob`, if
/// there is one. Returns the slots they fill.
fn device_tree_caps(caps: &mut RootCaps, blob: Option<Region>) -> SlotRange {
    caps.range(|caps| {
        let Some(blob) = blob else {
            return;
        };
        let first = blob.start & !(PAGE_SIZE - 1);
        for pa in (first..blob.end()).step_by(PAGE_SIZE) {
            caps.push(Cap::Vspace(vspace::unmapped_frame(
                pa, 12, READ_ONLY, false,
            )));
        }
    })
}

/// The machine's device memory: every physical address that is neither RAM
/// nor registers the kernel uses, whether or not a device is there. Firmware
/// keeps what is its own from user mode itself (on RISC-V, with PMP).
fn device_memory(boot: &boot::BootInfo) -> Regions {
    let mut all = Regions::new();
    let (start, size) = (0, DEVICES_END);
    let kept = all.push(Region { start, size });
    assert!(kept, "root task: no room for a region");

    let mut taken = Regions::new();
    for region in boot.memory.iter().chain(boot.kernel_devices.iter()) {
        // Missing one would give the kernel's own memory away.
        let kept = taken.push(*region);
        assert!(kept, "root task: too many regions of RAM and devices");
    }
    mm::free_regions(&all, &taken)
}

/// The regions `ram` and `devices` become untyped memory, in naturally
/// aligned power-of-two blocks, each described in `info`. The contents of RAM
/// are unknown, so its waterline starts at the top: the first retype from it
/// zeroes it (untyped.rs). Returns the slots they fill.
fn untyped_caps(
    caps: &mut RootCaps,
    ram: &Regions,
    devices: &Regions,
    info: &mut BootInfo,
) -> SlotRange {
    let ram = ram.iter().map(|region| (region, false));
    let devices = devices.iter().map(|region| (region, true));

    caps.range(|caps| {
        let mut count = 0;
        for (region, device) in ram.chain(devices) {
            let mut start = region.start;
            let end = region.end();
            while start < end {
                if count == MAX_BOOT_UNTYPED {
                    crate::warn!(
                        "root task: too many untyped regions, dropping {:#x}..{end:#x}",
                        start
                    );
                    break;
                }

                let aligned = start.trailing_zeros();
                let fits = (end - start).ilog2();
                let bits = aligned.min(fits).min(MAX_UNTYPED_BITS as u32);
                caps.push(Cap::Untyped {
                    base: start,
                    size_bits: bits as u8,
                    waterline: 1 << bits,
                    device,
                });
                info.untyped_list[count] = UntypedDesc {
                    paddr: start,
                    size_bits: bits as u8,
                    is_device: device as u8,
                    _pad: [0; 6],
                };

                count += 1;
                start += 1 << bits;
            }
        }
    })
}

/// Fill the boot-info page: the machine, the root task's own layout, and
/// where its capabilities are.
fn fill_boot_info(
    info: &mut BootInfo,
    image_frames: SlotRange,
    image_paging: SlotRange,
    untyped: SlotRange,
    empty: SlotRange,
) {
    info.cpus = crate::cpu::all().count();
    info.timer_hz = crate::clock::frequency();
    info.cheri = cfg!(feature = "cheri") as usize;
    info.ipc_buffer = IPC_BUFFER_VA;
    info.cnode_radix = CNODE_RADIX;
    info.image_frames = image_frames;
    info.image_paging = image_paging;
    info.untyped = untyped;
    info.empty = empty;
}

/// Start the root task's thread at `entry`, at the highest priority.
///
/// # Safety
/// `tcb` must be the root task's live, initialized thread.
unsafe fn run(tcb: *mut Tcb, entry: usize) {
    // Every thread starts with tp = its IPC buffer (the convention sap-rt
    // relies on).
    let mut context = UserContext::new_user(entry, STACK_TOP, BOOT_INFO_VA);
    context.set_user_reg(sap_abi::reg::TP, IPC_BUFFER_VA);

    // SAFETY: tcb is live and not running (caller's guarantee); field
    // writes through the pointer, no reference held.
    unsafe {
        (*tcb).context = context;
        (*tcb).priority = MAX_PRIORITY;
        (*tcb).mcp = MAX_PRIORITY;
    }

    crate::fault::set_root(tcb);
    // SAFETY: tcb is live, initialized and on no queue (caller's guarantee).
    unsafe { crate::sched::make_runnable(tcb) };
}

/// Allocate a frame and zero it; returns its physical address.
fn zeroed_frame(alloc: &mut BootAllocator) -> usize {
    let pa = alloc.alloc_frame();
    let at = arch::phys_to_virt(pa) as *mut u8;
    // SAFETY: the frame was just allocated, so nothing else refers to it,
    // and the direct map covers it.
    unsafe { core::ptr::write_bytes(at, 0, PAGE_SIZE) };
    pa
}

/// Fills the root CNode: fixed slots by index, the rest in order.
struct RootCaps {
    cnode: usize,
    next: usize,
}

impl RootCaps {
    fn slot(&self, index: usize) -> *mut Slot {
        assert!(index < 1 << CNODE_RADIX, "root task: root CNode full");
        (self.cnode + (index << SLOT_BITS)) as *mut Slot
    }

    fn put(&mut self, index: usize, cap: Cap) {
        // SAFETY: the slot is inside the live root CNode (`slot` checks the
        // index) and empty: fixed slots are each put once, and `push` only
        // fills slots from `FIRST_FREE` on, one after another.
        unsafe { slots::insert_original(cap, None, self.slot(index)) };
    }

    fn push(&mut self, cap: Cap) {
        self.put(self.next, cap);
        self.next += 1;
    }

    /// Run `f`, which pushes capabilities, and return the slots it filled.
    fn range(&mut self, f: impl FnOnce(&mut Self)) -> SlotRange {
        let start = self.next;
        f(self);
        SlotRange {
            start,
            end: self.next,
        }
    }
}
