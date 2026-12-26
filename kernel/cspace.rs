//! Capability spaces: how a thread names its capabilities.
//!
//! A thread's capability space is the tree of CNodes reachable from the
//! CNode capability its TCB holds (`thread::CSPACE_ROOT_SLOT`, set by
//! TCB_CONFIGURE). A capability address (a CPtr) is resolved through that
//! tree like a page-table walk: each CNode consumes `guard_bits` bits that
//! must equal its guard, then `radix` bits that index a slot. If that slot
//! holds another CNode and bits remain, the walk continues there. As in
//! seL4.
//!
//! A CNode capability that may only put (`Cap::may_put` without
//! `Cap::is_space`) is no part of any space: a walk never goes through it,
//! so nothing in the CNode can be named by it, except an empty slot to put a
//! capability into (`lookup_destination`).
//!
//! This module only finds slots. What a slot holds, and how capabilities
//! are copied, moved and deleted, is `crate::slots`.

use crate::cap::Cap;
use crate::slots::{self, SLOT_BITS, Slot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupError {
    /// The root isn't a CNode, or its capability doesn't allow this.
    InvalidRoot,
    /// A CNode's guard didn't match the address bits.
    GuardMismatch,
    /// The bits left didn't fit the CNode at this level.
    DepthMismatch,
    /// The resolved slot holds no capability (for lookups that need one).
    MissingCapability,
}

fn mask(bits: u32) -> usize {
    if bits >= usize::BITS {
        usize::MAX
    } else {
        (1 << bits) - 1
    }
}

/// The slot at index `i` of the CNode at kernel address `cnode`.
pub(crate) fn slot_at(cnode: usize, i: usize) -> *mut Slot {
    (cnode + (i << SLOT_BITS)) as *mut Slot
}

/// Slot `index` of the CNode capability `cnode`, if it is one that allows
/// every use and the index is in range.
pub fn cnode_slot(cnode: Cap, index: usize) -> Option<*mut Slot> {
    match cnode {
        Cap::CNode { ptr, radix, .. } if cnode.is_space() && index < 1 << radix => {
            Some(slot_at(ptr, index))
        }
        _ => None,
    }
}

/// A slot by the CNode it is in: the capability the walk reached that CNode
/// through, and the slot's index.
#[derive(Clone, Copy)]
pub struct Place {
    pub cnode: Cap,
    pub index: usize,
}

/// Resolve `depth` bits of `cptr` starting at CNode capability `root`.
/// Returns the slot reached and the number of bits left unresolved, which
/// is nonzero when the walk stopped at a capability that isn't a CNode, or
/// is one that doesn't allow it. A depth beyond the word size resolves
/// nothing, as in seL4.
fn resolve(root: Cap, cptr: usize, depth: usize) -> Result<(Place, usize), LookupError> {
    if depth > usize::BITS as usize {
        return Err(LookupError::DepthMismatch);
    }
    if !root.is_space() {
        return Err(LookupError::InvalidRoot);
    }

    let mut node = root;
    let mut left = depth;
    loop {
        let Cap::CNode {
            ptr,
            radix,
            guard_bits,
            guard,
            ..
        } = node
        else {
            return Err(LookupError::InvalidRoot);
        };
        let (radix, guard_bits) = (radix as usize, guard_bits as usize);
        let level = radix + guard_bits;
        if level == 0 || level > left {
            return Err(LookupError::DepthMismatch);
        }
        if guard_bits > 0 {
            let found = (cptr >> (left - guard_bits)) & mask(guard_bits as u32);
            if found != guard & mask(guard_bits as u32) {
                return Err(LookupError::GuardMismatch);
            }
        }

        let index = (cptr >> (left - level)) & mask(radix as u32);
        let place = Place { cnode: node, index };
        left -= level;
        if left == 0 {
            return Ok((place, 0));
        }
        // SAFETY: the slot is in the table of the CNode `node` names, and
        // containers are live.
        let next = unsafe { slots::cap_in(slot_at(ptr, index)) };
        if !next.is_space() {
            return Ok((place, left));
        }
        node = next;
    }
}

/// Where the slot is that exactly `depth` bits of `cptr` name, starting at
/// `root`: for operations on a run of slots, which are the ones after it in
/// the same CNode.
pub fn lookup_place(root: Cap, cptr: usize, depth: usize) -> Result<Place, LookupError> {
    match resolve(root, cptr, depth)? {
        (place, 0) => Ok(place),
        _ => Err(LookupError::DepthMismatch),
    }
}

/// The slot exactly `depth` bits of `cptr` name, starting at `root`: the
/// form CNode invocations use to name a slot that may be empty.
pub fn lookup_target(root: Cap, cptr: usize, depth: usize) -> Result<*mut Slot, LookupError> {
    let place = lookup_place(root, cptr, depth)?;
    cnode_slot(place.cnode, place.index).ok_or(LookupError::InvalidRoot)
}

/// As `lookup_target`, for a slot a capability is to be put into: `root` may
/// also be a CNode capability that only allows that, and then names a slot of
/// that CNode itself, none further in.
pub fn lookup_destination(root: Cap, cptr: usize, depth: usize) -> Result<*mut Slot, LookupError> {
    if root.is_space() || !root.may_put() {
        return lookup_target(root, cptr, depth);
    }

    let Cap::CNode {
        ptr,
        radix,
        guard_bits,
        guard,
        ..
    } = root
    else {
        return Err(LookupError::InvalidRoot);
    };
    let (radix, guard_bits) = (radix as usize, guard_bits as usize);
    if depth == 0 || depth != radix + guard_bits {
        return Err(LookupError::DepthMismatch);
    }
    let bits = cptr & mask(depth as u32);
    if guard_bits > 0 && bits >> radix != guard & mask(guard_bits as u32) {
        return Err(LookupError::GuardMismatch);
    }
    Ok(slot_at(ptr, bits & mask(radix as u32)))
}

/// The capability a full-width address names in the space rooted at `root`.
pub fn lookup_cap(root: Cap, cptr: usize) -> Result<(*mut Slot, Cap), LookupError> {
    let (place, _) = resolve(root, cptr, usize::BITS as usize)?;
    let slot = cnode_slot(place.cnode, place.index).ok_or(LookupError::InvalidRoot)?;
    // SAFETY: `resolve` returns a slot in a CNode a capability names, and
    // containers are live.
    let cap = unsafe { slots::cap_in(slot) };
    if cap.is_null() {
        Err(LookupError::MissingCapability)
    } else {
        Ok((slot, cap))
    }
}
