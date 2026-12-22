//! Slots of the supervisor's own capability space, and kernel objects made into them.
//! The supervisor names every capability it holds by its slot.

use sap_process::process_slot;
use sap_rt::cnode::SlotRef;
use sap_rt::sys::Error;
use sap_rt::{slots, untyped};

/// Slot `index` of the supervisor's CNode.
pub fn slot(index: usize) -> SlotRef {
    SlotRef::new(process_slot::CNODE, index)
}

/// An empty slot, reserved for the caller.
pub fn new_slot() -> usize {
    slots::alloc().expect("supervisor: out of slots")
}

/// Make an object from the untyped memory in slot `memory`, in a new slot.
/// `size_bits` counts only for types without a fixed size.
pub fn new_object(memory: usize, object_type: usize, size_bits: usize) -> Result<usize, Error> {
    // Depth 0 names the CNode itself as the destination.
    let cnode = SlotRef {
        root: process_slot::CNODE,
        index: 0,
        depth: 0,
    };
    let at = new_slot();
    match untyped::retype(memory, object_type, size_bits, cnode, at, 1) {
        Ok(()) => Ok(at),
        Err(error) => {
            slots::free(at);
            Err(error)
        }
    }
}

/// A copy of the capability to an endpoint in slot `endpoint`, with `rights`
/// and `badge`, in a new slot.
pub fn new_badged(endpoint: usize, rights: usize, badge: usize) -> usize {
    let at = new_slot();
    slot(at)
        .mint_from(slot(endpoint), rights, badge)
        .expect("supervisor: badge");
    at
}

/// Delete the capability in slot `at` and free the slot.
pub fn drop_slot(at: usize) {
    let _ = slot(at).delete();
    slots::free(at);
}

/// Revoke and delete the original in slot `at`, so every copy of it goes
/// too, and free the slot.
pub fn drop_original(at: usize) {
    let _ = slot(at).revoke();
    drop_slot(at);
}
