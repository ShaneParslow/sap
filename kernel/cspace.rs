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
//! This module only finds slots. What a slot holds, and how capabilities
//! are copied, moved and deleted, is `crate::slots`.

use crate::cap::Cap;
use crate::slots::{SLOT_BITS, Slot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupError {
    /// The walk reached a slot that isn't a CNode, or the root isn't one.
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

/// Slot `index` of the CNode capability `cnode`, if it is one and the index
/// is in range.
pub fn cnode_slot(cnode: Cap, index: usize) -> Option<*mut Slot> {
    match cnode {
        Cap::CNode { ptr, radix, .. } if index < 1 << radix => Some(slot_at(ptr, index)),
        _ => None,
    }
}

/// Resolve `depth` bits of `cptr` starting at CNode capability `root`.
/// Returns the slot reached and the number of bits left unresolved, which
/// is nonzero when the walk stopped at a capability that isn't a CNode.
/// A depth beyond the word size resolves nothing, as in seL4.
pub fn resolve(root: Cap, cptr: usize, depth: usize) -> Result<(*mut Slot, usize), LookupError> {
    if depth > usize::BITS as usize {
        return Err(LookupError::DepthMismatch);
    }

    let mut node = root;
    let mut left = depth;
    loop {
        let Cap::CNode {
            ptr,
            radix,
            guard_bits,
            guard,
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
        let slot = slot_at(ptr, index);
        left -= level;
        if left == 0 {
            return Ok((slot, 0));
        }
        // SAFETY: `slot` is in the table of the CNode `node` names, and
        // containers are live.
        let next = unsafe { (*slot).cap };
        if !matches!(next, Cap::CNode { .. }) {
            return Ok((slot, left));
        }
        node = next;
    }
}

/// The slot exactly `depth` bits of `cptr` name, starting at `root`: the
/// form CNode invocations use to name a slot that may be empty.
pub fn lookup_target(root: Cap, cptr: usize, depth: usize) -> Result<*mut Slot, LookupError> {
    match resolve(root, cptr, depth)? {
        (slot, 0) => Ok(slot),
        _ => Err(LookupError::DepthMismatch),
    }
}

/// The capability a full-width address names in the space rooted at `root`.
pub fn lookup_cap(root: Cap, cptr: usize) -> Result<(*mut Slot, Cap), LookupError> {
    let (slot, _) = resolve(root, cptr, usize::BITS as usize)?;
    // SAFETY: `resolve` returns a slot in a CNode a capability names, and
    // containers are live.
    let cap = unsafe { (*slot).cap };
    if cap.is_null() {
        Err(LookupError::MissingCapability)
    } else {
        Ok((slot, cap))
    }
}
