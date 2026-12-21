//! Invoking an untyped memory capability. Retype, its only operation,
//! carves new kernel objects out of the memory (`crate::untyped` does the
//! work); this decodes the request.

use sap_abi::args::untyped_retype::{
    COUNT, NODE_DEPTH, NODE_INDEX, NODE_OFFSET, OBJECT_TYPE, ROOT_CAP, SIZE_BITS,
};
use sap_abi::{error, label};

use super::{Message, Result};
use crate::cspace;
use crate::slots::Slot;

/// Invoke the untyped memory capability in `slot`: UNTYPED_RETYPE makes
/// objects from it, with capabilities to them in a range of empty slots of
/// a CNode the caller names (`sap_abi::args::untyped_retype`).
///
/// # Safety
/// `slot` must be the live slot holding the invoked untyped capability.
pub unsafe fn invoke(slot: *mut Slot, m: &mut Message) -> Result {
    if m.label() != label::UNTYPED_RETYPE {
        return Err(error::ILLEGAL_OPERATION);
    }
    let (_, root) = m.extra_cap(ROOT_CAP)?;

    // As in seL4, depth 0 names the root CNode itself.
    let dest = match m.word(NODE_DEPTH)? {
        0 => root,
        depth => {
            let node = cspace::lookup_target(root, m.word(NODE_INDEX)?, depth)?;
            // SAFETY: a lookup returns a slot of a live CNode.
            unsafe { (*node).cap }
        }
    };

    let request = crate::untyped::Request {
        object_type: m.word(OBJECT_TYPE)?,
        size_bits: m.word(SIZE_BITS)?,
        dest,
        offset: m.word(NODE_OFFSET)?,
        count: m.word(COUNT)?,
    };
    // SAFETY: `slot` is the live slot holding untyped memory (this
    // function's contract); `request.dest` came from a lookup in the
    // caller's own space, so it names a live CNode.
    unsafe { crate::untyped::retype(slot, &request) }?;
    Ok(0)
}
