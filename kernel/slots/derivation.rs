//! The derivation tree: inserting, moving and swapping capabilities while
//! keeping each capability's descendants right after it, and asking a
//! slot about its relatives (see the module above).

/// Put an original capability (a boot capability or a newly created
/// object) into empty slot `dest`. If `parent` is given, the new
/// capability becomes its child, placed right after it; otherwise it starts
/// a tree of its own.
///
/// # Safety
/// `dest` (and `parent`) must be live slots; `dest` empty.
pub unsafe fn insert_original(cap: Cap, parent: Option<*mut Slot>, dest: *mut Slot) {
    // SAFETY: `dest` is a live slot (caller's guarantee).
    debug_assert!(unsafe { (*dest).cap.is_null() });

    let original = Slot {
        cap,
        revocable: true,
        first_badged: true,
        ..Slot::EMPTY
    };
    // SAFETY: `dest` is live and empty, so on no list: nothing else refers
    // to it.
    unsafe { dest.write(original) };

    if let Some(parent) = parent {
        // SAFETY: both live (caller's guarantee); `dest` is on no list.
        unsafe { link_after(parent, dest) };
    }
}

/// Put `cap`, derived from the capability in `src`, into empty slot `dest`,
/// right after `src` in the derivation tree.
///
/// A copy of untyped memory (which can only be made while nothing has been
/// retyped from it) takes the memory over: the source is marked full, as
/// seL4's `setUntypedCapAsFull` does. Otherwise both would start retyping
/// from the bottom of the region, and the same memory would become two
/// objects. The source resets once the copy and everything made through
/// it are gone.
///
/// # Safety
/// Both must be live slots; `dest` empty, `src` not.
pub unsafe fn insert_derived(cap: Cap, src: *mut Slot, dest: *mut Slot) {
    // SAFETY: `dest` is a live slot (caller's guarantee).
    debug_assert!(unsafe { (*dest).cap.is_null() });

    // SAFETY: `src` is a live slot (caller's guarantee).
    let mut source = unsafe { (*src).cap };
    let both_untyped = matches!((source, cap), (Cap::Untyped { .. }, Cap::Untyped { .. }));
    if both_untyped && source.extent() == cap.extent() {
        // The copy takes the whole region over.
        if let Cap::Untyped {
            size_bits,
            waterline,
            ..
        } = &mut source
        {
            *waterline = 1 << *size_bits;
        }
        // SAFETY: as above.
        unsafe { (*src).cap = source };
    }

    let revocable = cap.is_revocable_copy(&source);
    let copy = Slot {
        cap,
        revocable,
        first_badged: revocable,
        ..Slot::EMPTY
    };
    // SAFETY: `dest` is live and empty, so on no list: nothing else refers
    // to it.
    unsafe { dest.write(copy) };
    // SAFETY: both live; `dest` is on no list.
    unsafe { link_after(src, dest) };
}

/// Move the capability in `src` to empty slot `dest`, keeping its place in
/// the derivation tree. `src` ends empty.
///
/// # Safety
/// Both must be live slots; `dest` empty.
pub unsafe fn move_cap(src: *mut Slot, dest: *mut Slot) {
    if src == dest {
        return;
    }

    // SAFETY: `src` is a live slot (caller's guarantee); `Slot` is plain
    // data, so this is a copy.
    let moving = unsafe { src.read() };
    // SAFETY: `dest` is live and empty, so on no list, and isn't `src`
    // (checked above): nothing else refers to it.
    unsafe { dest.write(moving) };
    // SAFETY: `dest` is live and now holds `src`'s links, whose slots are
    // live (linked slots are live).
    unsafe { relink(dest) };
    // SAFETY: `src` is live; nothing on the list points at it any more.
    unsafe { src.write(Slot::EMPTY) };
}

/// Exchange the capabilities in `a` and `b`, each keeping its place in the
/// derivation tree (seL4's `cteSwap`). Zombies' circles are the callers'
/// to fix (`moved`).
///
/// # Safety
/// Both must be live slots.
unsafe fn swap(a: *mut Slot, b: *mut Slot) {
    if a == b {
        return;
    }

    // SAFETY: both are live (caller's guarantee); copies.
    let (was_a, was_b) = unsafe { (a.read(), b.read()) };

    // Each takes the other's capability, flags and place; a neighbour that
    // was the other is now itself.
    let other = |x: *mut Slot| {
        if x == a {
            b
        } else if x == b {
            a
        } else {
            x
        }
    };
    let new_a = Slot {
        cap: was_b.cap,
        prev: other(was_b.prev),
        next: other(was_b.next),
        revocable: was_b.revocable,
        first_badged: was_b.first_badged,
    };
    let new_b = Slot {
        cap: was_a.cap,
        prev: other(was_a.prev),
        next: other(was_a.next),
        revocable: was_a.revocable,
        first_badged: was_a.first_badged,
    };

    // SAFETY: both are live and distinct (checked above); their new
    // neighbours are each other or the old ones, which are live (linked
    // slots are live).
    unsafe {
        a.write(new_a);
        b.write(new_b);
        relink(a);
        relink(b);
    }
}

/// Point the neighbours `slot` records on the derivation list back at it.
///
/// # Safety
/// `slot` must be live, and its `prev` and `next` null or live slots.
unsafe fn relink(slot: *mut Slot) {
    // SAFETY: `slot` is live (caller's guarantee).
    let prev = unsafe { (*slot).prev };
    if !prev.is_null() {
        // SAFETY: a live slot (caller's guarantee).
        unsafe { (*prev).next = slot };
    }

    // SAFETY: as above.
    let next = unsafe { (*slot).next };
    if !next.is_null() {
        // SAFETY: as above.
        unsafe { (*next).prev = slot };
    }
}

/// Insert `slot` into the derivation list right after `prev`.
///
/// # Safety
/// Both must be live slots; `slot` on no list.
unsafe fn link_after(prev: *mut Slot, slot: *mut Slot) {
    // SAFETY: `prev` is live (caller's guarantee).
    let next = unsafe { (*prev).next };
    // SAFETY: `slot` is live and on no list (caller's guarantee), so these
    // links are its only ones.
    unsafe {
        (*slot).prev = prev;
        (*slot).next = next;
    }
    // SAFETY: `slot`'s neighbours are `prev` and `next`, which are live
    // (linked slots are live).
    unsafe { relink(slot) };
}

/// Remove `slot` from the derivation tree and empty it.
///
/// # Safety
/// `slot` must be a live slot.
unsafe fn empty(slot: *mut Slot) {
    // SAFETY: `slot` is live (caller's guarantee).
    let prev = unsafe { (*slot).prev };
    // SAFETY: as above.
    let next = unsafe { (*slot).next };

    if !prev.is_null() {
        // SAFETY: linked slots are live.
        unsafe { (*prev).next = next };
    }
    if !next.is_null() {
        // SAFETY: linked slots are live.
        unsafe { (*next).prev = prev };
    }

    // SAFETY: `slot` is live, and no slot on the list points at it now.
    unsafe { slot.write(Slot::EMPTY) };
}

/// Whether the capability in `b` is a child of the one in `a` (seL4's
/// `isMDBParentOf`).
fn is_parent_of(a: &Slot, b: &Slot) -> bool {
    if !a.revocable || !a.cap.same_region_as(&b.cap) {
        return false;
    }
    // A badged capability's children are the copies carrying the same
    // badge, up to the next one that was badged afresh. An unbadged
    // original is the parent of every badge.
    match (a.cap.badge(), b.cap.badge()) {
        (Some(0), _) | (None, _) => true,
        (Some(badge), other) => other == Some(badge) && !b.first_badged,
    }
}

/// Whether `slot` holds the last capability to its object: no neighbour on
/// the list names the same object. (Capabilities to one object are always
/// adjacent, since copies are inserted next to their source, and untyped
/// memory can't make the same object twice; see `insert_derived`.)
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn is_final(slot: *mut Slot) -> bool {
    // SAFETY: `slot` is a live slot (caller's guarantee); a copy.
    let s = unsafe { slot.read() };
    let same = |other: *mut Slot| {
        // SAFETY: a neighbour of a live slot: linked slots are live.
        !other.is_null() && unsafe { (*other).cap }.same_object_as(&s.cap)
    };
    !same(s.prev) && !same(s.next)
}

/// Whether the capability in `slot` has children.
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn has_children(slot: *mut Slot) -> bool {
    // SAFETY: `slot` is a live slot (caller's guarantee); a copy.
    let s = unsafe { slot.read() };
    if s.next.is_null() {
        return false;
    }
    // SAFETY: linked slots are live; a copy.
    let next = unsafe { s.next.read() };
    is_parent_of(&s, &next)
}
