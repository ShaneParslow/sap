//! Invoking a CNode capability: operations on the capabilities in the
//! CNode's slots. Copy, mint and move put a capability into a slot; delete
//! and revoke remove capabilities (`crate::slots` does the work); identify
//! describes one, and read-badge lets a server recognise its own.

use sap_abi::args::{cnode_copy, cnode_read_badge, cnode_slot};
use sap_abi::{error, identify, label, rights};

use super::{Message, Result};
use crate::cap::Cap;
use crate::cspace;
use crate::slots::{self, Slot};
use crate::vspace::VspaceCap;

/// Invoke the CNode capability `cnode`. Every operation names a slot in it
/// by an address and a depth, resolved from `cnode` as the root
/// (`sap_abi::args::cnode_slot`, or `cnode_copy`'s destination).
///
/// A capability without every right may at most put capabilities into empty
/// slots (`sap_abi::rights`), so whoever holds it can hand capabilities to
/// the CNode's owner and do nothing else there.
pub fn invoke(cnode: Cap, m: &mut Message) -> Result {
    let puts = matches!(
        m.label(),
        label::CNODE_COPY | label::CNODE_MINT | label::CNODE_MOVE
    );
    if !(cnode.is_space() || puts && cnode.may_put()) {
        return Err(error::ILLEGAL_OPERATION);
    }

    match m.label() {
        label::CNODE_REVOKE => {
            let slot = target(cnode, m, cnode_slot::INDEX, cnode_slot::DEPTH)?;
            // SAFETY: a lookup returns a slot of a live CNode.
            unsafe { slots::revoke(slot) }?;
            Ok(0)
        }

        label::CNODE_DELETE => {
            let slot = target(cnode, m, cnode_slot::INDEX, cnode_slot::DEPTH)?;
            // SAFETY: a lookup returns a slot of a live CNode.
            unsafe { slots::delete(slot) }?;
            Ok(0)
        }

        label::CNODE_IDENTIFY => {
            let slot = target(cnode, m, cnode_slot::INDEX, cnode_slot::DEPTH)?;
            identify(slot, m)
        }

        label::CNODE_READ_BADGE => {
            let slot = target(cnode, m, cnode_slot::INDEX, cnode_slot::DEPTH)?;
            read_badge(slot, m)
        }

        op @ (label::CNODE_COPY | label::CNODE_MINT | label::CNODE_MOVE) => {
            let index = m.word(cnode_copy::DEST_INDEX)?;
            let depth = m.word(cnode_copy::DEST_DEPTH)?;
            let dest = cspace::lookup_destination(cnode, index, depth)?;
            copy_or_move(op, dest, m)
        }

        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// The slot that message words `index` (its address) and `depth` (how many
/// bits of the address to resolve) name in the space rooted at `root`.
fn target(root: Cap, m: &Message, index: usize, depth: usize) -> Result<*mut Slot> {
    let address = m.word(index)?;
    let depth = m.word(depth)?;
    Ok(cspace::lookup_target(root, address, depth)?)
}

/// CNODE_IDENTIFY of the capability in `slot`: its object type; whether it
/// is the only capability to its object, is mapped, is device memory, or has
/// others derived from it; and untyped memory's size and physical address.
fn identify(slot: *mut Slot, m: &mut Message) -> Result {
    // SAFETY: a lookup returns a slot of a live CNode.
    let cap = unsafe { slots::cap_in(slot) };
    let object_type = cap.object_type().ok_or(error::FAILED_LOOKUP)?;

    let mut flags = 0;
    // SAFETY: as above, the slot is live.
    let exclusive = !matches!(cap, Cap::Untyped { .. }) && unsafe { slots::is_final(slot) };
    if exclusive {
        flags |= identify::EXCLUSIVE;
    }
    if matches!(cap, Cap::Vspace(a) if a.is_mapped()) {
        flags |= identify::MAPPED;
    }
    // SAFETY: as above, the slot is live.
    if unsafe { slots::has_children(slot) } {
        flags |= identify::HAS_CHILDREN;
    }

    if matches!(
        cap,
        Cap::Untyped { device: true, .. } | Cap::Vspace(VspaceCap::Frame { device: true, .. })
    ) {
        flags |= identify::DEVICE;
    }

    // Untyped memory's size and place.
    let (size_bits, paddr) = match cap {
        Cap::Untyped {
            size_bits, base, ..
        } => (size_bits as usize, base),
        _ => (0, 0),
    };

    m.set_result(identify::OBJECT_TYPE, object_type)?;
    m.set_result(identify::FLAGS, flags)?;
    m.set_result(identify::SIZE_BITS, size_bits)?;
    m.set_result(identify::PADDR, paddr)?;
    Ok(identify::LENGTH)
}

/// CNODE_READ_BADGE of the capability in `slot`: whether it sends to the
/// endpoint the message names (`sap_abi::args::cnode_read_badge`), and its
/// badge and rights.
///
/// The caller must be able to receive on that endpoint: messages sent through
/// the capability would show it the badge, and whether capabilities can come
/// with them and with the reply. A capability that
/// can't send counts as another: holding it gives no use of the object, so
/// showing it to the server mustn't either.
fn read_badge(slot: *mut Slot, m: &mut Message) -> Result {
    // SAFETY: a lookup returns a slot of a live CNode.
    let cap = unsafe { slots::cap_in(slot) };
    if cap.object_type().is_none() {
        return Err(error::FAILED_LOOKUP);
    }

    let (_, endpoint) = m.extra_cap(cnode_read_badge::ENDPOINT_CAP)?;
    let Cap::Endpoint {
        rights: may,
        ptr: asked,
        ..
    } = endpoint
    else {
        return Err(error::INVALID_ARGUMENT);
    };
    if may as usize & rights::READ == 0 {
        return Err(error::ILLEGAL_OPERATION);
    }

    let (rights, badge) = match cap {
        Cap::Endpoint {
            rights: may,
            ptr,
            badge,
        } if ptr == asked && may as usize & rights::WRITE != 0 => (may as usize, badge),

        _ => (0, 0),
    };

    m.set_result(cnode_read_badge::RIGHTS, rights)?;
    m.set_word(cnode_read_badge::BADGE, badge)?;
    Ok(cnode_read_badge::RESULT_LENGTH)
}

/// CNODE_COPY, CNODE_MINT or CNODE_MOVE (`op`) into the empty slot `dest`,
/// from the source slot the message names (`sap_abi::args::cnode_copy`).
fn copy_or_move(op: usize, dest: *mut Slot, m: &mut Message) -> Result {
    use cnode_copy::{DATA, RIGHTS, SOURCE_DEPTH, SOURCE_INDEX, SOURCE_ROOT_CAP};

    let (_, src_root) = m.extra_cap(SOURCE_ROOT_CAP)?;
    let src = target(src_root, m, SOURCE_INDEX, SOURCE_DEPTH)?;

    // SAFETY: lookups return slots of live CNodes.
    let src_cap = unsafe { slots::cap_in(src) };
    // SAFETY: as above.
    let dest_cap = unsafe { slots::cap_in(dest) };
    if !dest_cap.is_null() {
        return Err(error::DELETE_FIRST);
    }
    if src_cap.is_null() {
        return Err(error::FAILED_LOOKUP);
    }
    if src_cap.is_finalising() {
        return Err(error::ILLEGAL_OPERATION);
    }

    if op == label::CNODE_MOVE {
        // SAFETY: both are live slots (lookups), `dest` empty (checked).
        unsafe { slots::move_cap(src, dest) };
        return Ok(0);
    }

    // SAFETY: `src` is a live slot holding `src_cap`.
    let derived = unsafe { slots::derive(src, src_cap) }?;
    let mut new = derived.masked(m.word(RIGHTS)?);
    if op == label::CNODE_MINT {
        new = new.minted(m.wide_word(DATA)?)?;
    }
    // SAFETY: both are live slots, `src` full and `dest` empty (checked).
    unsafe { slots::insert_derived(new, src, dest) };
    Ok(0)
}
