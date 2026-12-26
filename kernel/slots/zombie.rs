//! Zombies: the last capability to a container (a CNode, or a thread's
//! slots) while the container is being emptied. A zombie records how many
//! of the container's slots are left to look at, and links to the other
//! zombies of the same deletion in a circle (`Cap::Zombie`'s `next` and
//! `prev`), so the deletion can go on in any order after a preemption.

use core::ptr;

use super::delete::Container;
use super::{Slot, set_cap};
use crate::cap::Cap;

/// A zombie's fields.
#[derive(Clone, Copy)]
pub(super) struct Zombie {
    pub(super) top: bool,
    pub(super) container: Container,
    pub(super) remaining: usize,
    pub(super) next: *mut Slot,
    pub(super) prev: *mut Slot,
}

impl Zombie {
    /// Whether its container has slots left to look at. A zombie in its own
    /// table's slot 0 leaves that slot for last: it is the zombie.
    pub(super) fn has_work(&self, z: *mut Slot) -> bool {
        let low = (z == self.container.base) as usize;
        self.remaining > low
    }
}

/// The zombie in `z`.
///
/// # Safety
/// `z` must be a live slot holding a zombie.
pub(super) unsafe fn zombie(z: *mut Slot) -> Zombie {
    // SAFETY: per the caller's guarantee.
    let cap = unsafe { (*z).cap };
    let Cap::Zombie {
        top,
        remaining,
        next,
        prev,
        ..
    } = cap
    else {
        panic!("cspace: no zombie at {z:p}");
    };
    Zombie {
        top,
        container: Container::of(cap.named()).expect("a zombie names a container"),
        remaining,
        next: ptr::with_exposed_provenance_mut(next),
        prev: ptr::with_exposed_provenance_mut(prev),
    }
}

/// Make the last capability to a container, `cap` in `slot`, its zombie,
/// alone in its circle, with all its slots to go.
///
/// # Safety
/// `slot` must be a live slot holding `cap`.
pub(super) unsafe fn become_zombie(slot: *mut Slot, cap: Cap, top: bool) {
    let (thread, radix, ptr) = match cap {
        Cap::CNode { radix, ptr, .. } => (false, radix, ptr),
        Cap::Thread { ptr } => (true, 0, ptr),
        _ => panic!("cspace: only containers become zombies"),
    };
    let remaining = Container::of(cap).expect("a container").count;
    let here = slot.expose_provenance();
    let zombie = Cap::Zombie {
        top,
        thread,
        radix,
        ptr,
        remaining,
        next: here,
        prev: here,
    };
    // SAFETY: `slot` is live (caller's guarantee); its place in the
    // derivation tree stays.
    unsafe { set_cap(slot, zombie) };
}

/// Change the capability in `z` with `change`: read, changed, written back.
///
/// # Safety
/// `z` must be a live slot.
unsafe fn update(z: *mut Slot, change: impl FnOnce(&mut Cap)) {
    // SAFETY: per the caller's guarantee.
    let mut cap = unsafe { (*z).cap };
    change(&mut cap);
    // SAFETY: as above.
    unsafe { set_cap(z, cap) };
}

/// Set one field of the zombie in `z`; a slot without one is left alone.
///
/// # Safety
/// `z` must be a live slot.
pub(super) unsafe fn set_remaining(z: *mut Slot, value: usize) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        update(z, |cap| {
            if let Cap::Zombie { remaining, .. } = cap {
                *remaining = value;
            }
        })
    };
}

/// As `set_remaining`, for `top`.
///
/// # Safety
/// As for `set_remaining`.
pub(super) unsafe fn set_top(z: *mut Slot, value: bool) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        update(z, |cap| {
            if let Cap::Zombie { top, .. } = cap {
                *top = value;
            }
        })
    };
}

/// As `set_remaining`, for the circle's `next` link.
///
/// # Safety
/// As for `set_remaining`.
unsafe fn set_next(z: *mut Slot, value: *mut Slot) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        update(z, |cap| {
            if let Cap::Zombie { next, .. } = cap {
                *next = value.expose_provenance();
            }
        })
    };
}

/// As `set_remaining`, for the circle's `prev` link.
///
/// # Safety
/// As for `set_remaining`.
unsafe fn set_prev(z: *mut Slot, value: *mut Slot) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        update(z, |cap| {
            if let Cap::Zombie { prev, .. } = cap {
                *prev = value.expose_provenance();
            }
        })
    };
}

/// Join the circle of the zombie in `a` and that of the zombie in `b`,
/// which must be different circles: `b`'s goes in after `a`.
///
/// # Safety
/// `a` and `b` must hold zombies of different circles.
pub(super) unsafe fn splice(a: *mut Slot, b: *mut Slot) {
    // SAFETY: both hold zombies (caller's guarantee).
    let after_a = unsafe { zombie(a) }.next;
    // SAFETY: as above.
    let before_b = unsafe { zombie(b) }.prev;

    // SAFETY: `a`, `b` and their circle neighbours hold zombies (linked
    // slots are live).
    unsafe {
        set_next(a, b);
        set_prev(b, a);
        set_next(before_b, after_a);
        set_prev(after_a, before_b);
    }
}

/// Take the zombie in `z` out of its circle, alone.
///
/// # Safety
/// `z` must hold a zombie.
pub(super) unsafe fn unlink(z: *mut Slot) {
    // SAFETY: per the caller's guarantee.
    let me = unsafe { zombie(z) };
    // SAFETY: `z` and its circle neighbours hold zombies (linked slots are
    // live).
    unsafe {
        set_next(me.prev, me.next);
        set_prev(me.next, me.prev);
        set_next(z, z);
        set_prev(z, z);
    }
}

/// The capability in `new` came from `old`: if it is a zombie, its circle
/// neighbours point at `old`; point them at `new`.
///
/// # Safety
/// `new` must be a live slot.
pub(super) unsafe fn moved(old: *mut Slot, new: *mut Slot) {
    // SAFETY: per the caller's guarantee.
    if !matches!(unsafe { (*new).cap }, Cap::Zombie { .. }) {
        return;
    }

    // SAFETY: `new` holds a zombie.
    let me = unsafe { zombie(new) };
    if me.next == old {
        // Alone (a circle of one names itself).
        // SAFETY: as above.
        unsafe {
            set_next(new, new);
            set_prev(new, new);
        }
    } else {
        // SAFETY: its circle neighbours hold zombies (linked slots are
        // live).
        unsafe {
            set_prev(me.next, new);
            set_next(me.prev, new);
        }
    }
}
