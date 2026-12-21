//! The audit's checks of slots and derivation lists (`crate::audit`).
//!
//! The audit only reads, and nothing writes while it runs (one thread
//! of control), so the slots it checks are read as copies. Pointers it
//! follows are checked against the ledger (`Ledger::is_slot`) first.

use super::Slot;
use super::derivation::is_parent_of;
use super::zombie::zombie;
use crate::audit::ledger::{Identity, Ledger};
use crate::cap::Cap;

/// Check the zombie in `slot`: its container is live; a member is in
/// its own container's slot 0; its circle links both ways through live
/// slots holding zombies, and holds exactly one top.
///
/// # Safety
/// `slot` must be a live slot holding a zombie.
unsafe fn circle(slot: *mut Slot, ledger: &Ledger) {
    // SAFETY: a live slot holding a zombie (caller's guarantee).
    let me = unsafe { zombie(slot) };
    // SAFETY: as above.
    let named = unsafe { (*slot).cap }.named();
    let identity = Identity::of(&named).expect("a zombie names an object");
    let live = ledger.live(identity).is_some();
    assert!(live, "audit: zombie {slot:p} stands for a dead container");

    if !me.top {
        assert!(
            slot == me.container.base,
            "audit: member zombie {slot:p} isn't in its container's slot 0"
        );
    }

    let mut tops = 0;
    let mut at = slot;
    for _ in 0..=crate::audit::ledger::CAPACITY {
        let linked = ledger.is_slot(at);
        assert!(
            linked,
            "audit: zombie circle at {slot:p} reaches {at:p}, not a live slot"
        );

        // SAFETY: a live slot (checked against the ledger above).
        let cap = unsafe { (*at).cap };
        assert!(
            matches!(cap, Cap::Zombie { .. }),
            "audit: zombie circle at {slot:p} reaches {at:p}, which holds no zombie"
        );
        // SAFETY: a live slot holding a zombie.
        let here = unsafe { zombie(at) };

        let next_live = ledger.is_slot(here.next);
        assert!(
            next_live,
            "audit: zombie {at:p}'s next, {:p}, isn't a live slot",
            here.next
        );
        // SAFETY: a live slot (just checked).
        let next_cap = unsafe { (*here.next).cap };
        assert!(
            matches!(next_cap, Cap::Zombie { .. }),
            "audit: zombie {at:p}'s next holds no zombie"
        );
        // SAFETY: a live slot holding a zombie.
        let back = unsafe { zombie(here.next) }.prev;
        assert!(back == at, "audit: zombie {at:p}'s next doesn't link back");

        tops += here.top as usize;
        at = here.next;
        if at == slot {
            assert!(
                tops == 1,
                "audit: zombie circle at {slot:p} has {tops} tops"
            );
            return;
        }
    }
    panic!("audit: zombie circle at {slot:p} doesn't close");
}

/// Check `slot` and return its capability. An empty slot is on no list
/// and keeps no flags. A full one is linked both ways with full
/// neighbours, which must be live slots; if it heads a list, the whole
/// list is checked.
///
/// # Safety
/// `slot` must be in memory.
pub unsafe fn slot(slot: *mut Slot, ledger: &Ledger) -> Cap {
    // SAFETY: in memory (caller's guarantee); a copy.
    let s = unsafe { slot.read() };

    if s.cap.is_null() {
        let linked = !s.prev.is_null() || !s.next.is_null();
        assert!(!linked, "audit: empty slot {slot:p} is on a list");
        let flagged = s.revocable || s.first_badged;
        assert!(
            !flagged,
            "audit: empty slot {slot:p} keeps derivation flags"
        );
        return s.cap;
    }

    // Originals and untyped copies are revocable and first with their
    // badge; other copies are neither (`insert_derived`).
    let flags_agree = s.first_badged == s.revocable;
    assert!(
        flags_agree,
        "audit: {slot:p} is first-badged but not revocable, or the reverse"
    );

    if matches!(s.cap, Cap::Untyped { .. }) {
        assert!(
            s.revocable,
            "audit: untyped capability in {slot:p} isn't revocable"
        );
    }
    if matches!(s.cap, Cap::Zombie { .. }) {
        // SAFETY: per the caller's guarantee.
        unsafe { circle(slot, ledger) };
    }

    for neighbour in [s.prev, s.next] {
        if !neighbour.is_null() {
            let live = ledger.is_slot(neighbour);
            assert!(
                live,
                "audit: {slot:p} links to {neighbour:p}, which isn't a live slot"
            );
        }
    }

    if !s.prev.is_null() {
        // SAFETY: a live slot (checked against the ledger above); a copy.
        let prev = unsafe { s.prev.read() };
        assert!(
            prev.next == slot,
            "audit: {slot:p}'s previous slot doesn't link back"
        );
        assert!(!prev.cap.is_null(), "audit: {slot:p} follows an empty slot");
    }
    if !s.next.is_null() {
        // SAFETY: as above.
        let next = unsafe { s.next.read() };
        assert!(
            next.prev == slot,
            "audit: {slot:p}'s next slot doesn't link back"
        );
        assert!(!next.cap.is_null(), "audit: an empty slot follows {slot:p}");
    }

    if s.prev.is_null() {
        // SAFETY: in memory (caller's guarantee).
        unsafe { list(slot, ledger) };
    }

    s.cap
}

/// Walk the list headed by `head` to its end: every slot live, full and
/// linked back to the one before, and no cycle (Brent's algorithm, so
/// the walk needs no memory).
///
/// # Safety
/// `head` must be in memory.
unsafe fn list(head: *mut Slot, ledger: &Ledger) {
    let mut previous = head;
    // SAFETY: in memory (caller's guarantee).
    let mut current = unsafe { (*head).next };
    let mut marker = head;
    let mut power = 1usize;
    let mut steps = 0usize;

    while !current.is_null() {
        let live = ledger.is_slot(current);
        assert!(
            live,
            "audit: list from {head:p} reaches {current:p}, which isn't a live slot"
        );

        // SAFETY: a live slot (checked against the ledger above); a copy.
        let c = unsafe { current.read() };
        assert!(
            c.prev == previous,
            "audit: list from {head:p}: {current:p} doesn't link back"
        );
        assert!(
            !c.cap.is_null(),
            "audit: list from {head:p}: {current:p} is empty"
        );
        assert!(
            current != marker,
            "audit: list from {head:p} is a cycle through {current:p}"
        );

        steps += 1;
        if steps == power {
            marker = current;
            power *= 2;
            steps = 0;
        }

        previous = current;
        current = c.next;
    }
}

/// Whether `slot` starts a run of capabilities to one object: the slot
/// before it holds a capability to another.
///
/// # Safety
/// `slot` and its neighbours must be live slots.
pub unsafe fn starts_run(slot: *mut Slot) -> bool {
    // SAFETY: a live slot (caller's guarantee); a copy.
    let s = unsafe { slot.read() };
    if s.prev.is_null() {
        return true;
    }
    // SAFETY: a live neighbour (caller's guarantee).
    let prev = unsafe { (*s.prev).cap };
    !prev.same_object_as(&s.cap)
}

/// Check the objects in the untyped region whose capability is in
/// `slot`: none is live above its waterline, and every live one is
/// among its descendants, so revoking it reaches them all.
///
/// # Safety
/// `slot` must be a live slot holding an untyped capability, and its
/// list must be live slots.
pub unsafe fn untyped(slot: *mut Slot, ledger: &Ledger) {
    // SAFETY: a live slot (caller's guarantee); a copy.
    let s = unsafe { slot.read() };
    let Cap::Untyped {
        base,
        size_bits,
        waterline,
        ..
    } = s.cap
    else {
        return;
    };
    let end = base + (1usize << size_bits);

    let above = ledger.live_count(base + waterline, end);
    assert!(
        above == 0,
        "audit: untyped {slot:p} has {above} live object(s) above its waterline"
    );

    let mut descendants = 0;
    let mut next = s.next;
    while !next.is_null() {
        // SAFETY: the list is live slots (caller's guarantee); a copy.
        let child = unsafe { next.read() };
        if !is_parent_of(&s, &child) {
            break;
        }
        // SAFETY: as above; its neighbours are on the list too.
        let starts = unsafe { starts_run(next) };
        if starts && Identity::of(&child.cap).is_some() {
            descendants += 1;
        }
        next = child.next;
    }

    let inside = ledger.live_count(base, end);
    assert!(
        descendants == inside,
        "audit: untyped {slot:p} holds {inside} live object(s), \
         {descendants} of them descendants"
    );
}
