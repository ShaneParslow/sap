//! Slots of the supervisor's own capability space, and kernel objects made
//! into them. The supervisor names every capability it holds by its slot.
//! Running out of slots or memory refuses what was asked, and never ends the
//! supervisor.

use alloc::vec::Vec;
use core::hint;

use sap_rt::{slots, untyped};

pub use sap_rt::slots::slot;

use crate::supervisor::StartError;

/// An empty slot, reserved for the caller.
pub fn new_slot() -> Result<usize, StartError> {
    slots::alloc().ok_or(StartError::Full)
}

/// Have the supervisor's heap grow until `bytes` more fit, for what it is about to
/// write down: were it to run out of memory then, it would end.
pub fn make_room(bytes: usize) -> Result<(), StartError> {
    /// For what it writes down only while it answers a call.
    const SPARE: usize = 16 << 10;

    let mut room: Vec<u8> = Vec::new();
    let made = room.try_reserve_exact(bytes.saturating_add(SPARE));
    // Or the compiler may leave out an allocation nothing uses.
    hint::black_box(&room);
    made.map_err(|_| StartError::Full)
}

/// The first free place in `table`, after making one if there is none.
pub fn free_place<T>(table: &mut Vec<Option<T>>) -> usize {
    let free = table.iter().position(Option::is_none);
    free.unwrap_or_else(|| {
        table.push(None);
        table.len() - 1
    })
}

/// Make an object from the untyped memory in slot `memory`, in a new slot.
/// `size_bits` counts only for types without a fixed size.
pub fn new_object(
    memory: usize,
    object_type: usize,
    size_bits: usize,
) -> Result<usize, StartError> {
    let at = new_slot()?;
    match untyped::retype(memory, object_type, size_bits, slot(at), 1) {
        Ok(()) => Ok(at),
        Err(_) => {
            slots::free(at);
            Err(StartError::OverLimit)
        }
    }
}

/// A copy of the capability to an endpoint in slot `endpoint`, with `rights`
/// and `badge`, in a new slot. Fails if there is no slot, or no endpoint any
/// more: whoever pays for one can take its memory back.
pub fn new_badged(endpoint: usize, rights: usize, badge: usize) -> Result<usize, StartError> {
    let at = new_slot()?;
    match slot(at).mint_from(slot(endpoint), rights, badge) {
        Ok(()) => Ok(at),
        Err(_) => {
            slots::free(at);
            Err(StartError::OverLimit)
        }
    }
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
