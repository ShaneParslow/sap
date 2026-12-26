//! Address spaces as capabilities: which root page table each address-space
//! identifier (ASID) names, the page-table, frame and ASID-pool
//! invocations, activating a thread's address space, and what deleting a
//! frame or page-table capability does to the page tables. All as in seL4 on
//! RISC-V, on every machine: they all have the same tables (`crate::paging`).
//!
//! Frame and page-table capabilities record their mapping as (ASID, virtual
//! address), and the kernel finds the root table through the ASID table.
//! Deleting an address space frees its ASID, so a capability still
//! recording a mapping in it can't reach page tables that were reused.

#[cfg(feature = "audit")]
pub mod audit;
mod caps;

pub use caps::{
    FRAME_RIGHTS_ALL, PtMapping, VspaceCap, create_object, is_frame_type, object_bits,
    unmapped_frame,
};

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_abi::args::{asid_pool_assign, frame_get_address, frame_map, page_table_map};
use sap_abi::{attr, error, label, rights};

use crate::arch::paging::{activate as activate_root, flush_asid, flush_page};
use crate::arch::{self, USER_END, phys_to_virt};
use crate::cap::Cap;
use crate::cpu;
use crate::invocation::{Message, Result};
use crate::mm::{PAGE_SIZE, Perms};
use crate::paging::{self, MapError};
use crate::slots::{self, Slot};

/// ASIDs the kernel can hand out. ASID 0 is the kernel's own.
///
/// TODO: seL4 keeps only a small top-level table here and retypes pools of
/// ASIDs from untyped memory, so the count isn't fixed; do the same.
pub const MAX_ASIDS: usize = 4096;

/// Root table physical address per ASID; 0 = free. Changed only with the lock on
/// capabilities (`slots::Writer`).
static ASIDS: [AtomicUsize; MAX_ASIDS] = [const { AtomicUsize::new(0) }; MAX_ASIDS];

/// The ASID table's entry for `asid` (0 = free), if `asid` is in range.
fn table_entry(asid: usize) -> Option<usize> {
    let entry = ASIDS.get(asid)?;
    Some(entry.load(Ordering::Relaxed))
}

/// Set the ASID table's entry for `asid`, which must be in range.
fn set_table_entry(asid: usize, root: usize) {
    ASIDS[asid].store(root, Ordering::Relaxed);
}

/// Record that `asid` names the address space rooted at `root`.
pub fn assign_asid(asid: u16, root: usize) {
    let free = table_entry(asid as usize) == Some(0);
    assert!(asid != 0 && free, "asid {asid} already in use");
    set_table_entry(asid as usize, root);
}

/// The root table of the address space `asid` names, if any.
pub fn asid_root(asid: u16) -> Option<usize> {
    table_entry(asid as usize).filter(|&root| root != 0)
}

/// The root table and ASID of a live address-space capability.
fn vspace_of(cap: Cap) -> Option<(usize, u16)> {
    let Cap::Vspace(VspaceCap::PageTable { pa, mapping }) = cap else {
        return None;
    };
    let PtMapping::Root { asid } = mapping else {
        return None;
    };
    (asid_root(asid) == Some(pa)).then_some((pa, asid))
}

/// Whether `cap` is a live address-space root.
pub fn is_root(cap: Cap) -> bool {
    vspace_of(cap).is_some()
}

/// Switch to the address space a thread's address-space capability names.
/// Returns false if the capability isn't a live address-space root.
pub fn activate(cap: Cap) -> bool {
    match vspace_of(cap) {
        Some((root, asid)) => {
            // First, for who wants to know whether it can be reused (`wait_until_left`).
            let space = root | asid as usize;
            cpu::this().active_space.store(space, Ordering::Release);
            activate_root(root, asid);
            true
        }
        None => false,
    }
}

// Every ASID fits below the address of a root, which is a page's.
const _: () = assert!(MAX_ASIDS <= PAGE_SIZE);

/// Whether `space`, the address space that is active on some CPU (`Cpu::active_space`: its
/// root and its ASID, 0 for the kernel's own), is one that was deleted.
fn is_dead(space: usize) -> bool {
    let root = space & !(PAGE_SIZE - 1);
    let asid = (space % PAGE_SIZE) as u16;
    space != 0 && asid_root(asid) != Some(root)
}

/// If the address space that is active on this CPU was deleted, switch to the kernel's own:
/// the memory of its page tables may be used for something else soon.
pub fn leave_if_dead() {
    let active = &cpu::this().active_space;
    if is_dead(active.load(Ordering::Relaxed)) {
        activate_root(paging::kernel_root(), 0);
        active.store(0, Ordering::Release);
    }
}

/// Wait until no other CPU has an address space active that was deleted. This CPU must have
/// the lock on capabilities, and the others have been outside the kernel since the deletion
/// (`cpu::wait_for_others`), so that they don't switch to one any more.
pub fn wait_until_left() {
    for cpu in cpu::others() {
        let space = cpu.active_space.load(Ordering::Acquire);
        if !is_dead(space) {
            continue;
        }

        // It chooses anew what to run, or waits for the lock (`slots::Writer`): either way it
        // leaves it.
        cpu::nudge(cpu);
        while cpu.active_space.load(Ordering::Acquire) == space {
            core::hint::spin_loop();
        }
    }
}

/// A frame capability's fields (`VspaceCap::Frame`).
#[derive(Clone, Copy)]
struct FrameCap {
    size_bits: u8,
    rights: u8,
    device: bool,
    /// The address space it maps the frame in; 0 when unmapped.
    asid: u16,
    pa: usize,
    va: usize,
}

impl FrameCap {
    fn of(cap: VspaceCap) -> Option<FrameCap> {
        match cap {
            VspaceCap::Frame {
                size_bits,
                rights,
                device,
                asid,
                pa,
                va,
            } => Some(FrameCap {
                size_bits,
                rights,
                device,
                asid,
                pa,
                va,
            }),
            _ => None,
        }
    }

    fn cap(self) -> VspaceCap {
        VspaceCap::Frame {
            size_bits: self.size_bits,
            rights: self.rights,
            device: self.device,
            asid: self.asid,
            pa: self.pa,
            va: self.va,
        }
    }

    /// The page-table level whose entries map a frame of this size.
    fn level(self) -> usize {
        (self.size_bits as usize - 12) / 9
    }
}

/// Handle an invocation of the capability `cap`, found in `slot`.
///
/// # Safety
/// `slot` must be the live slot holding `cap`. The operations below take
/// the same promise about the `slot` they are given.
pub unsafe fn invoke(slot: *mut Slot, cap: VspaceCap, m: &mut Message) -> Result {
    if let Some(frame) = FrameCap::of(cap) {
        // SAFETY: slot holds the frame's capability (caller's guarantee).
        return unsafe {
            match m.label() {
                label::FRAME_MAP => map_frame(slot, frame, m),
                label::FRAME_UNMAP => {
                    unmap_frame(slot, frame);
                    Ok(0)
                }
                label::FRAME_GET_ADDRESS => {
                    m.set_result(frame_get_address::ADDRESS, frame.pa)?;
                    Ok(frame_get_address::LENGTH)
                }
                _ => Err(error::ILLEGAL_OPERATION),
            }
        };
    }

    match (cap, m.label()) {
        (VspaceCap::PageTable { pa, mapping }, label::PAGE_TABLE_MAP) => match mapping {
            // SAFETY: slot holds the table's capability (caller's guarantee).
            PtMapping::Unmapped => unsafe { map_table(slot, pa, m) },
            _ => Err(error::INVALID_CAPABILITY),
        },

        (VspaceCap::PageTable { pa, mapping }, label::PAGE_TABLE_UNMAP) => match mapping {
            PtMapping::Mapped { asid, level, va } => {
                // SAFETY: as above.
                unsafe { unmap_table(slot, pa, asid, level, va) }
            }
            // Not mapped, or a root: nothing to undo.
            _ => Ok(0),
        },

        (VspaceCap::AsidPool, label::ASID_POOL_ASSIGN) => assign_from_pool(m),
        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// PAGE_TABLE_MAP of the unmapped table at `pa` (in `slot`): install it in
/// the address space the message names, at the address it gives, in the
/// first level that lacks a table there (`sap_abi::args::page_table_map`).
///
/// # Safety
/// `slot` must be the live slot holding the table's capability.
unsafe fn map_table(slot: *mut Slot, pa: usize, m: &mut Message) -> Result {
    let va = m.word(page_table_map::VADDR)?;
    let space = vspace_of(m.extra_cap(page_table_map::VSPACE_CAP)?.1);
    let (root, asid) = space.ok_or(error::INVALID_CAPABILITY)?;
    if va >= USER_END {
        return Err(error::INVALID_ARGUMENT);
    }

    // SAFETY: `vspace_of` gives a live address space's root; an unmapped
    // table's capability is its only one, and its table is in no tree.
    let installed = unsafe { paging::install_table(root, va, pa) };
    let (level, base) = installed.map_err(|_| error::DELETE_FIRST)?;
    let level = level as u8;
    let mapping = PtMapping::Mapped {
        asid,
        level,
        va: base,
    };
    // SAFETY: slot holds the table's capability (caller's guarantee).
    unsafe { set_cap(slot, VspaceCap::PageTable { pa, mapping }) };
    Ok(0)
}

/// PAGE_TABLE_UNMAP of the table at `pa` (in `slot`), mapped at `level` for
/// `va` in `asid`. As in seL4, only the last capability to a table unmaps
/// it: the others would still say it is mapped.
///
/// # Safety
/// As for `map_table`.
unsafe fn unmap_table(slot: *mut Slot, pa: usize, asid: u16, level: u8, va: usize) -> Result {
    // SAFETY: slot is the live slot the capability was found in.
    let last = unsafe { slots::is_final(slot) };
    if !last {
        return Err(error::REVOKE_FIRST);
    }

    // A table at `level` is pointed to by an entry one level up.
    unmap(asid, va, level as usize + 1, pa);
    // SAFETY: the entry that pointed at the table is cleared (or its space
    // is gone), so no tree points at it.
    unsafe { paging::clear_table(pa) };
    let mapping = PtMapping::Unmapped;
    // SAFETY: as above.
    unsafe { set_cap(slot, VspaceCap::PageTable { pa, mapping }) };
    Ok(0)
}

/// FRAME_MAP of `frame` (in `slot`): map it in the address space the message
/// names, at the address, with the rights and attributes it gives
/// (`sap_abi::args::frame_map`).
///
/// # Safety
/// `slot` must be the live slot holding the frame's capability.
unsafe fn map_frame(slot: *mut Slot, frame: FrameCap, m: &mut Message) -> Result {
    if frame.asid != 0 {
        // Each frame capability maps once; copy it to map again.
        return Err(error::INVALID_CAPABILITY);
    }
    let va = m.word(frame_map::VADDR)?;
    let wanted = m.word(frame_map::RIGHTS)?;
    let attributes = m.word(frame_map::ATTRIBUTES)?;
    let space = vspace_of(m.extra_cap(frame_map::VSPACE_CAP)?.1);
    let (root, asid) = space.ok_or(error::INVALID_CAPABILITY)?;

    let size = 1usize << frame.size_bits;
    let uncached = attributes & attr::UNCACHED != 0 && !frame.device;
    if uncached && size != PAGE_SIZE {
        // Emptying the caches of a larger one would hold interrupts back for too long.
        return Err(error::INVALID_ARGUMENT);
    }
    if va % size != 0 {
        return Err(error::ALIGNMENT_ERROR);
    }
    if va.checked_add(size).is_none_or(|end| end > USER_END) {
        return Err(error::INVALID_ARGUMENT);
    }
    let granted = wanted & frame.rights as usize;
    if granted & rights::READ == 0 {
        // No machine has write-only pages, and an inaccessible page isn't a
        // mapping.
        return Err(error::INVALID_ARGUMENT);
    }

    let mut perms = Perms::READ;
    perms.set(Perms::WRITE, granted & rights::WRITE != 0);
    // Registers aren't code, and can't hold capabilities, whatever the mapper asks.
    let executable = attributes & attr::EXECUTE_NEVER == 0 && !frame.device;
    perms.set(Perms::EXECUTE, executable);
    let capabilities = attributes & attr::CAPABILITIES != 0 && !frame.device;
    perms.set(Perms::CAPABILITIES, capabilities);
    perms.set(Perms::DEVICE, frame.device);
    perms.set(Perms::UNCACHED, uncached);
    // SAFETY: `vspace_of` gives a live address space's root.
    let mapped = unsafe { paging::map_user_page(root, va, frame.pa, frame.level(), perms) };
    mapped.map_err(|e| match e {
        MapError::MissingTable => error::FAILED_LOOKUP,
        MapError::Occupied => error::DELETE_FIRST,
    })?;

    if executable {
        // Whoever maps code has written it before.
        // TODO: a way to say that it was written later, once a program makes code
        // while it runs.
        arch::sync_code(frame.pa, size);
    }
    if uncached {
        // What is still cached was written when it was mapped otherwise, or zeroed.
        arch::empty_caches(frame.pa, size);
    }
    flush_page(asid, va);
    // SAFETY: slot holds the frame's capability (caller's guarantee).
    unsafe { set_cap(slot, FrameCap { asid, va, ..frame }.cap()) };
    Ok(0)
}

/// FRAME_UNMAP of `frame` (in `slot`), if it is mapped.
///
/// # Safety
/// As for `map_frame`.
unsafe fn unmap_frame(slot: *mut Slot, frame: FrameCap) {
    if frame.asid != 0 {
        unmap(frame.asid, frame.va, frame.level(), frame.pa);
    }
    let unmapped = FrameCap {
        asid: 0,
        va: 0,
        ..frame
    };
    // SAFETY: as in `map_frame`.
    unsafe { set_cap(slot, unmapped.cap()) };
}

/// ASID_POOL_ASSIGN: make the unmapped page table the message names the
/// root of a new address space, with a free ASID.
fn assign_from_pool(m: &mut Message) -> Result {
    let (target, cap) = m.extra_cap(asid_pool_assign::PAGE_TABLE_CAP)?;
    let Cap::Vspace(VspaceCap::PageTable { pa, mapping }) = cap else {
        return Err(error::INVALID_CAPABILITY);
    };
    if mapping != PtMapping::Unmapped {
        return Err(error::INVALID_CAPABILITY);
    }

    let free = (1..MAX_ASIDS).find(|&a| table_entry(a) == Some(0));
    let asid = free.ok_or(error::NOT_ENOUGH_MEMORY)? as u16;
    // SAFETY: an unmapped table's capability is its only one, and its table
    // is in no tree.
    unsafe { paging::make_root(pa) };
    flush_asid(asid);
    assign_asid(asid, pa);

    let mapping = PtMapping::Root { asid };
    // SAFETY: `extra_cap` returns the live slot holding the capability.
    unsafe { set_cap(target, VspaceCap::PageTable { pa, mapping }) };
    Ok(0)
}

/// Replace the capability in `slot` with `cap`, the same object with new
/// state (its mapping).
///
/// # Safety
/// `slot` must be a live slot holding a capability to the same object.
unsafe fn set_cap(slot: *mut Slot, cap: VspaceCap) {
    // SAFETY: slot is live (caller's guarantee); only the capability's own
    // state changes, not its place in the derivation tree.
    unsafe { slots::set_cap(slot, Cap::Vspace(cap)) };
}

/// What deleting such a capability does to the page tables. A frame capability that
/// maps its frame unmaps it, whether or not it was the last capability to
/// the frame (each capability is its own mapping). Deleting the last
/// capability to a page table unmaps it, or frees the ASID of a root.
pub fn finalise(cap: VspaceCap, last: bool) {
    match cap {
        VspaceCap::Frame { .. } => {
            let frame = FrameCap::of(cap).expect("a frame capability");
            if frame.asid != 0 {
                unmap(frame.asid, frame.va, frame.level(), frame.pa);
            }
        }

        VspaceCap::PageTable { pa, mapping } if last => match mapping {
            PtMapping::Mapped { asid, va, level } => {
                // A table at `level` is pointed to by an entry one level up.
                unmap(asid, va, level as usize + 1, pa);
            }

            PtMapping::Root { asid } if asid_root(asid) == Some(pa) => {
                set_table_entry(asid as usize, 0);
                // The space may be active; its mappings must not survive.
                flush_asid(asid);
            }

            _ => {}
        },

        _ => {}
    }
}

/// Unmap the page or table at physical `pa` from `va` in address space
/// `asid`, if the entry at `level` still points at it.
fn unmap(asid: u16, va: usize, level: usize, pa: usize) {
    let Some(root) = asid_root(asid) else {
        return;
    };
    // SAFETY: the ASID table names live roots.
    let cleared = unsafe { paging::clear_entry(root, va, level, pa) };
    if !cleared {
        return;
    }

    // A table entry covers more than one page; flush the whole space.
    if level == 0 {
        flush_page(asid, va);
    } else {
        flush_asid(asid);
    }
}

/// The kernel address of a thread's IPC buffer at user address `va` in the
/// frame `frame` names. The kernel reads and writes messages there on the
/// thread's behalf, so the capability must allow both, and be to RAM, as the
/// kernel can't reach other frames; and the whole buffer, aligned, must be
/// inside the frame. Returns an error code (`sap_abi::error`) otherwise.
pub fn ipc_buffer_address(frame: Cap, va: usize) -> core::result::Result<usize, usize> {
    const SIZE: usize = core::mem::size_of::<sap_abi::message::IpcBuffer>();
    let Cap::Vspace(VspaceCap::Frame {
        pa,
        size_bits,
        rights: FRAME_RIGHTS_ALL,
        device: false,
        ..
    }) = frame
    else {
        return Err(error::INVALID_CAPABILITY);
    };

    let offset = va & ((1 << size_bits) - 1);
    if va % SIZE != 0 || offset + SIZE > 1 << size_bits {
        return Err(error::ALIGNMENT_ERROR);
    }
    Ok(phys_to_virt(pa + offset))
}
