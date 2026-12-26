//! Capability slots: where capabilities live, and the derivation tree
//! recording which capability was made from which. Both follow seL4.
//!
//! **Slots.** A slot holds one capability and its links in the derivation
//! tree. Slots are the entries of a CNode's table, and the few slots inside
//! each TCB that hold what the kernel needs to run the thread
//! (`thread::TCB_SLOTS`). Which slots a thread can name is its capability
//! space (`crate::cspace`); the derivation tree spans every slot in the
//! system, whatever space it is in. The kernel has slots of its own too, the
//! *signal slots*: one in each interrupt line (`crate::interrupt`) and each
//! timer (`crate::timer`), for the notification it signals.
//!
//! **Derivation tree** (`derivation`). Every slot is on one doubly linked
//! list (seL4's "mapping database"), ordered so that a capability's
//! descendants follow it directly. A capability derived from another is
//! inserted right after its source; whether it is a *child* or a sibling is
//! computed (`is_parent_of`), not stored. No memory is allocated: the links
//! live in the slots.
//!
//! **Deleting** (`delete`). Deleting a capability removes it from the tree;
//! deleting the last capability to an object also finalises the object,
//! which for a container (a CNode, a thread's slots) means deleting
//! everything inside it. Revoking deletes a capability's descendants. Both
//! are preemptible: a container being emptied is held by a *zombie*
//! (`zombie`), and an endpoint or notification with waiters by a *closing*
//! capability (`close`), so a preempted call goes on from where it was.
//!
//! # Safety model
//!
//! The functions here work on raw slot pointers. The `// SAFETY:` comments
//! cite these facts by name:
//!
//! - **Live slot**: a slot in a CNode's table, among a thread's own slots or
//!   in a timer, whose memory hasn't been reused, or an interrupt line's.
//!   Callers pass live slots.
//! - **Linked slots are live**: a full slot's neighbours on the derivation
//!   list, and the slots a zombie's circle links, are live slots. The list
//!   and the circles are kept exact by every function here (the audit
//!   checks both).
//! - **Containers are live**: a capability to a CNode or thread, or a
//!   zombie standing for one, names a live container, whose slots are live
//!   slots.
//! - **Nothing is reused during a call**: memory comes back only when a
//!   retype resets a region with nothing left in it. Deleting and revoking
//!   never reuse memory, so every slot and object they reach stays live
//!   until they return. Nor does the memory of anything that another CPU found
//!   before it was deleted, until that CPU leaves the kernel (`writer`).
//! - **One writer**: only the CPU that has the lock on capabilities
//!   (`writer`) changes slots, and debug builds check that it does. So nothing else
//!   touches a slot between two accesses here. Slots are read and written
//!   through their raw pointers, field by field or as whole copies (`Slot`
//!   holds only plain data); no reference to a slot is kept across a call that
//!   could reach it another way.
//!
//! Other CPUs may look a capability up meanwhile. So capabilities are only
//! written by `set_cap`, and read by `cap_in` wherever the reader may not be the
//! one writer, which is everywhere outside this module. The other fields are this
//! module's alone.

mod close;
mod delete;
mod derivation;
mod writer;
mod zombie;

#[cfg(feature = "audit")]
pub(crate) mod audit;

pub use delete::{delete, empty_signal_slot, revoke};
pub use derivation::{derive, has_children, insert_derived, insert_original, is_final, move_cap};
pub use writer::{Writer, is_wanted};

use core::mem::MaybeUninit;
use core::ptr;

use sap_sync::Sequence;

use crate::cap::Cap;

/// log2 of the size of a slot in memory.
pub const SLOT_BITS: usize = 6;

#[repr(C)]
pub struct Slot {
    /// Read and written as the module comment says.
    cap: Cap,
    prev: *mut Slot,
    next: *mut Slot,
    /// Counts the writes of `cap`.
    writes: Sequence,
    /// Whether later capabilities in the run after this one can be its
    /// children (seL4's `mdbRevocable`): true for originals (boot
    /// capabilities and newly retyped objects) and for copies of untyped
    /// memory.
    revocable: bool,
    /// Whether this capability was the first to carry its badge (seL4's
    /// `mdbFirstBadged`): copies with the same badge after it are its
    /// children, so revoking it cuts off the whole badge.
    first_badged: bool,
}

const _: () = assert!(core::mem::size_of::<Slot>() <= 1 << SLOT_BITS);

impl Slot {
    /// An empty slot: no capability, on no list, no flags.
    const EMPTY: Slot = Slot {
        cap: Cap::Null,
        prev: ptr::null_mut(),
        next: ptr::null_mut(),
        writes: Sequence::new(),
        revocable: false,
        first_badged: false,
    };
}

/// The capability in `slot`, as it is at one moment, while another CPU may be
/// changing it.
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn cap_in(slot: *const Slot) -> Cap {
    // SAFETY: `slot` is live (caller's guarantee); a reference to the count alone.
    let writes = unsafe { &(*slot).writes };
    // SAFETY: as above; this only takes the field's address. A capability that is
    // read while it is written may be none at all, so it isn't taken for one yet.
    let cap = unsafe { (&raw const (*slot).cap).cast::<MaybeUninit<Cap>>() };
    // SAFETY: the field is readable; volatile, as it may change meanwhile.
    let copy = writes.read(|| unsafe { cap.read_volatile() });
    // SAFETY: `Sequence::read` returns what was there between two writes, and a slot
    // always holds a capability then (`Cap::Null`, all zero, in new memory).
    unsafe { copy.assume_init() }
}

/// Change the capability in `slot` to `cap`; its place in the derivation tree stays.
///
/// # Safety
/// `slot` must be a live slot, and this CPU have the lock on capabilities (`Writer`).
pub unsafe fn set_cap(slot: *mut Slot, cap: Cap) {
    writer::assert_held();
    // SAFETY: `slot` is live (caller's guarantee); a reference to the count alone.
    let writes = unsafe { &(*slot).writes };
    // SAFETY: as above; this only takes the field's address.
    let place = unsafe { &raw mut (*slot).cap };
    // SAFETY: the field is writable; volatile, as others may read it meanwhile.
    writes.write(|| unsafe { place.write_volatile(cap) });
}

/// Write everything in `slot`: its capability, and its place in the derivation tree.
///
/// # Safety
/// As for `set_cap`. No slot on the list may rely on what was there.
unsafe fn write(slot: *mut Slot, new: Slot) {
    // SAFETY: per the caller's guarantee.
    unsafe { set_cap(slot, new.cap) };
    // SAFETY: `slot` is live, and this is the one writer; four fields.
    unsafe {
        (*slot).prev = new.prev;
        (*slot).next = new.next;
        (*slot).revocable = new.revocable;
        (*slot).first_badged = new.first_badged;
    }
}
