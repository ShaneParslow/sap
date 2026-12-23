//! Address spaces as capabilities: which root page table each address-space
//! identifier (ASID) names, the page-table, frame and ASID-pool
//! invocations, activating a thread's address space, and what deleting a
//! frame or page-table capability does to the page tables. All as in seL4 on
//! RISC-V.
//!
//! Frame and page-table capabilities record their mapping as (ASID, virtual
//! address), and the kernel finds the root table through the ASID table.
//! Deleting an address space frees its ASID, so a capability still
//! recording a mapping in it can't reach page tables that were reused.

use sap_abi::args::{asid_pool_assign, frame_get_address, frame_map, page_table_map};
use sap_abi::{attr, error, label, rights};

use super::caps::{ArchCap, PtMapping};
use super::paging::{self, MapError, USER_END};
use crate::cap::Cap;
use crate::global::Global;
use crate::invocation::{Message, Result};
use crate::mm::Perms;
use crate::slots::Slot;

/// ASIDs the kernel can hand out. ASID 0 is the kernel's own.
///
/// TODO: seL4 keeps only a small top-level table here and retypes pools of
/// ASIDs from untyped memory, so the count isn't fixed; do the same.
pub const MAX_ASIDS: usize = 4096;

/// Root table physical address per ASID; 0 = free.
static ASIDS: Global<[usize; MAX_ASIDS]> = Global::new([0; MAX_ASIDS]);

/// The ASID table's entry for `asid` (0 = free), if `asid` is in range.
fn table_entry(asid: usize) -> Option<usize> {
    // SAFETY: the reference lives for this one read, and nothing else uses
    // the table meanwhile (global.rs: one hart, no re-entry).
    unsafe { ASIDS.get().get(asid).copied() }
}

/// Set the ASID table's entry for `asid`, which must be in range.
fn set_table_entry(asid: usize, root: usize) {
    // SAFETY: as in `table_entry`, for this one write.
    unsafe { ASIDS.get()[asid] = root };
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
    let Cap::Arch(ArchCap::PageTable { pa, mapping }) = cap else {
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
            paging::activate_root(root, asid);
            true
        }
        None => false,
    }
}

/// A frame capability's fields (`ArchCap::Frame`).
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
    fn of(cap: ArchCap) -> Option<FrameCap> {
        match cap {
            ArchCap::Frame {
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

    fn cap(self) -> ArchCap {
        ArchCap::Frame {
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

/// Handle an invocation of the architecture capability `cap`, found in
/// `slot`.
///
/// # Safety
/// `slot` must be the live slot holding `cap`. The operations below take
/// the same promise about the `slot` they are given.
pub unsafe fn invoke(slot: *mut Slot, cap: ArchCap, m: &mut Message) -> Result {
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
        (ArchCap::PageTable { pa, mapping }, label::PAGE_TABLE_MAP) => match mapping {
            // SAFETY: slot holds the table's capability (caller's guarantee).
            PtMapping::Unmapped => unsafe { map_table(slot, pa, m) },
            _ => Err(error::INVALID_CAPABILITY),
        },

        (ArchCap::PageTable { pa, mapping }, label::PAGE_TABLE_UNMAP) => match mapping {
            PtMapping::Mapped { asid, level, va } => {
                // SAFETY: as above.
                unsafe { unmap_table(slot, pa, asid, level, va) }
            }
            // Not mapped, or a root: nothing to undo.
            _ => Ok(0),
        },

        (ArchCap::AsidPool, label::ASID_POOL_ASSIGN) => assign_from_pool(m),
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
    unsafe { set_cap(slot, ArchCap::PageTable { pa, mapping }) };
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
    let last = unsafe { crate::slots::is_final(slot) };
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
    unsafe { set_cap(slot, ArchCap::PageTable { pa, mapping }) };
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
    if va % size != 0 {
        return Err(error::ALIGNMENT_ERROR);
    }
    if va.checked_add(size).is_none_or(|end| end > USER_END) {
        return Err(error::INVALID_ARGUMENT);
    }
    let granted = wanted & frame.rights as usize;
    if granted & rights::READ == 0 {
        // RISC-V has no write-only pages, and an inaccessible page isn't a
        // mapping.
        return Err(error::INVALID_ARGUMENT);
    }

    let mut perms = Perms::READ;
    perms.set(Perms::WRITE, granted & rights::WRITE != 0);
    perms.set(Perms::EXECUTE, attributes & attr::EXECUTE_NEVER == 0);
    // Registers can't hold capabilities, whatever the mapper asks.
    let capabilities = attributes & attr::CAPABILITIES != 0 && !frame.device;
    perms.set(Perms::CAPABILITIES, capabilities);
    // TODO: map device memory strongly ordered and uncached where the page
    // table says so (Svpbmt, or the T-Head bits on the D1); QEMU and most
    // boards fix it by address. Before a driver on the D1.
    // SAFETY: `vspace_of` gives a live address space's root.
    let mapped = unsafe { paging::map_user_page(root, va, frame.pa, frame.level(), perms) };
    mapped.map_err(|e| match e {
        MapError::MissingTable => error::FAILED_LOOKUP,
        MapError::Occupied => error::DELETE_FIRST,
    })?;

    paging::flush_page(asid, va);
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
    let Cap::Arch(ArchCap::PageTable { pa, mapping }) = cap else {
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
    paging::flush_asid(asid);
    assign_asid(asid, pa);

    let mapping = PtMapping::Root { asid };
    // SAFETY: `extra_cap` returns the live slot holding the capability.
    unsafe { set_cap(target, ArchCap::PageTable { pa, mapping }) };
    Ok(0)
}

/// Replace the capability in `slot` with `cap`, the same object with new
/// state (its mapping).
///
/// # Safety
/// `slot` must be a live slot holding a capability to the same object.
unsafe fn set_cap(slot: *mut Slot, cap: ArchCap) {
    // SAFETY: slot is live (caller's guarantee); only the capability's own
    // state changes, not its place in the derivation tree.
    unsafe { (*slot).cap = Cap::Arch(cap) };
}

/// What deleting an architecture capability does. A frame capability that
/// maps its frame unmaps it, whether or not it was the last capability to
/// the frame (each capability is its own mapping). Deleting the last
/// capability to a page table unmaps it, or frees the ASID of a root.
pub fn finalise(cap: ArchCap, last: bool) {
    match cap {
        ArchCap::Frame { .. } => {
            let frame = FrameCap::of(cap).expect("a frame capability");
            if frame.asid != 0 {
                unmap(frame.asid, frame.va, frame.level(), frame.pa);
            }
        }

        ArchCap::PageTable { pa, mapping } if last => match mapping {
            PtMapping::Mapped { asid, va, level } => {
                // A table at `level` is pointed to by an entry one level up.
                unmap(asid, va, level as usize + 1, pa);
            }

            PtMapping::Root { asid } if asid_root(asid) == Some(pa) => {
                set_table_entry(asid as usize, 0);
                // The space may be active; its mappings must not survive.
                paging::flush_asid(asid);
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
        paging::flush_page(asid, va);
    } else {
        paging::flush_asid(asid);
    }
}

#[cfg(feature = "audit")]
pub mod audit {
    //! The audit's checks of address spaces (`crate::audit`).

    use sap_abi::object;

    use super::super::paging::{self, UserMapping};
    use super::{ArchCap, MAX_ASIDS, asid_root};
    use crate::audit::ledger::{Identity, Ledger};
    use crate::cap::Cap;

    /// Whether `cap` is a frame capability whose recorded mapping is in
    /// place: the entry where it says it maps its frame points at the frame.
    pub fn mapping_in_place(cap: &Cap) -> bool {
        let Cap::Arch(ArchCap::Frame {
            size_bits,
            asid,
            pa,
            va,
            ..
        }) = *cap
        else {
            return false;
        };
        let Some(root) = (asid != 0).then(|| asid_root(asid)).flatten() else {
            return false;
        };

        let level = (size_bits as usize - 12) / 9;
        // SAFETY: the ASID table names live roots.
        unsafe { paging::points_at(root, va, level, pa) }
    }

    /// Check every address space the ASID table names: its root and every
    /// page table in it a live page table, and every page a live frame of
    /// the page's size. Counts each table's and frame's references.
    pub fn address_spaces(ledger: &mut Ledger) {
        for asid in 1..MAX_ASIDS {
            let Some(root) = asid_root(asid as u16) else {
                continue;
            };

            let identity = Identity {
                pa: root,
                bits: 12,
                object_type: object::PAGE_TABLE,
            };
            reference(ledger, identity, asid, 0);

            // SAFETY: `root` was just found live in the ledger (`reference`
            // panics otherwise), and the ASID table names only roots; the
            // closure only counts.
            unsafe {
                paging::walk_user(root, |mapping| match mapping {
                    UserMapping::Table { pa, va, .. } => {
                        let identity = Identity {
                            pa,
                            bits: 12,
                            object_type: object::PAGE_TABLE,
                        };
                        reference(ledger, identity, asid, va);
                    }

                    UserMapping::Page {
                        pa, va, size_bits, ..
                    } => {
                        let object_type = match size_bits {
                            12 => object::FRAME_4K,
                            21 => object::FRAME_2M,
                            _ => object::FRAME_1G,
                        };
                        let identity = Identity {
                            pa,
                            bits: size_bits,
                            object_type,
                        };
                        reference(ledger, identity, asid, va);
                    }
                })
            };
        }
    }

    fn reference(ledger: &mut Ledger, identity: Identity, asid: usize, va: usize) {
        let Some(index) = ledger.live(identity) else {
            panic!("audit: ASID {asid} maps {identity:?} at {va:#x}, which isn't live");
        };
        ledger.entries()[index].refs += 1;
    }
}
