//! Deleting and revoking capabilities, and finalising objects whose last
//! capability goes. Containers are emptied in steps through zombies
//! (`super::zombie`); endpoints and notifications are closed in steps
//! (`super::close`). See design/kernel.md, "Preemptible delete".

use super::close::{can_wait_on, close, close_step};
use super::derivation::{empty, has_children, is_final, move_cap, swap};
use super::zombie::{Zombie, become_zombie, moved, set_remaining, set_top, splice, unlink, zombie};
use super::{SLOT_BITS, Slot};
use crate::cap::Cap;
use crate::cspace::slot_at;
use crate::preempt::{self, Preempted};
use crate::{endpoint, interrupt, notification, timer};

/// Delete the capability in `slot`. If it was the last capability to its
/// object, the object is finalised: a thread stops, the threads waiting on
/// an endpoint or notification are woken, a mapped frame is unmapped, and a
/// CNode's or thread's capabilities are deleted in turn, however deeply they
/// nest. The object's memory stays where it is until the untyped memory it
/// came from is revoked.
///
/// Emptying a container (a CNode, or a thread's slots) can take as long as
/// what it holds, and waking waiters as long as the queue, so both are done
/// in steps, with a preemption point after each; a preempted call is
/// restarted and goes on from where the objects say it was (design/kernel.md,
/// "Preemptible delete"). Waiters are woken one per step (`close`).
///
/// A container's last capability becomes a *top* zombie, in place: `slot`
/// heads the deletion.
/// The last capability to another container found inside swaps with that
/// container's slot 0, which becomes a *member* zombie, linked into the
/// deletion's circle; from then on the two depend on nothing in each other,
/// so members are emptied in any order. A paused deletion's top found
/// inside is *absorbed* the same way, its circle joined to this one.
/// Nothing is left behind and nothing recurses.
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn delete(slot: *mut Slot) -> Result<(), Preempted> {
    // SAFETY: `slot` is live (caller's guarantee). Every slot and container
    // the deletion reaches from here stays live: nothing is reused during a
    // call.
    let cap = unsafe { (*slot).cap };
    match cap {
        Cap::Null => Ok(()),
        // SAFETY: `slot` holds a top zombie.
        Cap::Zombie { top: true, .. } => unsafe { empty_from(slot) },
        // Only revoke reaches a member, through the derivation tree.
        // SAFETY: `slot` holds a zombie.
        Cap::Zombie { top: false, .. } => unsafe { reclaim(slot) },
        // SAFETY: `slot` holds a closing capability.
        Cap::Closing { .. } => unsafe { close(slot) },

        // SAFETY: `slot` is live.
        _ if !unsafe { is_final(slot) } => {
            // SAFETY: as above; `cap` is in it.
            unsafe { remove(slot, cap, false) };
            Ok(())
        }

        _ if Container::of(cap).is_some() => {
            stop_thread(cap);
            // SAFETY: `slot` is live and holds `cap`, the container's last
            // capability.
            unsafe { become_zombie(slot, cap, true) };
            // SAFETY: `slot` now holds a top zombie.
            unsafe { empty_from(slot) }
        }

        // SAFETY: `slot` holds the last capability to an endpoint or
        // notification.
        _ if can_wait_on(cap) => unsafe { close(slot) },

        _ => {
            if let Some(signals) = signal_slot(cap) {
                // SAFETY: the signal slot of a live object is live.
                unsafe { empty_signal_slot(signals) }?;
            }
            // SAFETY: `slot` is live and holds `cap`, which emptying the
            // object's own slot leaves alone.
            unsafe { remove(slot, cap, true) };
            Ok(())
        }
    }
}

/// The slot in which the object `cap` names holds the notification it signals,
/// if it is an interrupt line or a timer. It is live as long as the object.
fn signal_slot(cap: Cap) -> Option<*mut Slot> {
    match cap {
        Cap::InterruptHandler { line } => Some(interrupt::notification_slot(line)),
        // SAFETY: a timer capability names a live timer.
        Cap::Timer { ptr } => Some(unsafe { timer::notification_slot(ptr as *mut _) }),
        _ => None,
    }
}

/// Empty `slot`, the signal slot of an interrupt line or a timer, a step at a
/// time (`signal_slot_step`), with a preemption point after each.
///
/// # Safety
/// `slot` must be a live signal slot.
pub unsafe fn empty_signal_slot(slot: *mut Slot) -> Result<(), Preempted> {
    // SAFETY: per the caller's guarantee.
    while !unsafe { signal_slot_step(slot) } {
        if preempt::wanted() {
            return Err(Preempted);
        }
    }
    Ok(())
}

/// One step of emptying `slot`, a signal slot: its capability goes, unless it
/// is the notification's last, which wakes one waiter per step. Returns
/// whether the slot is empty.
///
/// # Safety
/// `slot` must be a live signal slot.
unsafe fn signal_slot_step(slot: *mut Slot) -> bool {
    // SAFETY: `slot` is live (caller's guarantee).
    let cap = unsafe { (*slot).cap };
    // SAFETY: as above.
    let last = || unsafe { is_final(slot) };
    match cap {
        Cap::Null => true,

        _ if cap.is_finalising() || last() => {
            // SAFETY: the slot holds the last capability to a notification,
            // or a closing one.
            unsafe { close_step(slot) }
        }

        _ => {
            // SAFETY: the slot is live and holds `cap`.
            unsafe { remove(slot, cap, false) };
            true
        }
    }
}

/// Delete the capability in `slot` as a child of memory being revoked. A
/// zombie there is reclaimed: only the container it stands for is
/// emptied, not the rest of its deletion (`reclaim`).
///
/// # Safety
/// `slot` must be a live slot.
unsafe fn delete_child(slot: *mut Slot) -> Result<(), Preempted> {
    // SAFETY: `slot` is live (caller's guarantee).
    let cap = unsafe { (*slot).cap };
    match cap {
        // SAFETY: `slot` holds a zombie.
        Cap::Zombie { .. } => unsafe { reclaim(slot) },
        // SAFETY: `slot` is live.
        _ => unsafe { delete(slot) },
    }
}

/// Delete every capability derived from the one in `slot`; the capability
/// itself stays. Between children, stops if an interrupt is waiting; the
/// derivation list is its progress, so running it again goes on. A child
/// that is a zombie is reclaimed (`delete_child`).
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn revoke(slot: *mut Slot) -> Result<(), Preempted> {
    // SAFETY: `slot` is live (caller's guarantee); it stays so, since
    // deleting its children never empties it.
    while unsafe { has_children(slot) } {
        // SAFETY: a child follows `slot` on the list: linked slots are live.
        let child = unsafe { (*slot).next };
        // SAFETY: as above.
        unsafe { delete_child(child) }?;

        // SAFETY: as above.
        if unsafe { has_children(slot) } && preempt::wanted() {
            return Err(Preempted);
        }
    }
    Ok(())
}

/// Go on with the deletion headed by the top zombie in `h` until `h` is
/// empty: the top's own slots, then each member's, in place. A member whose
/// table holds `h` itself waits until it is the last.
///
/// Every slot named here is the head, a zombie on its circle, or a slot of
/// a zombie's container: live by "linked slots are live" and "containers
/// are live".
///
/// # Safety
/// `h` must hold a top zombie.
unsafe fn empty_from(mut h: *mut Slot) -> Result<(), Preempted> {
    loop {
        // SAFETY: `h` is the head, live (see above).
        if unsafe { (*h).cap.is_null() } {
            return Ok(());
        }

        // SAFETY: a non-empty head holds its deletion's top zombie.
        let top = unsafe { zombie(h) };
        if top.has_work(h) {
            // SAFETY: `h` holds a zombie with work left and heads the
            // deletion.
            h = worked(unsafe { step(h, h, true) }, h);
        } else if top.next == h {
            // Nothing left: the top goes, and the deletion is done.
            // SAFETY: `h` holds a zombie whose container is empty.
            unsafe { bury(h) };
            return Ok(());
        } else {
            let member = top.next;
            // SAFETY: on the top's circle, so it holds a zombie.
            let m = unsafe { zombie(member) };
            if m.has_work(member) {
                // SAFETY: a zombie with work left; `h` heads the deletion.
                h = worked(unsafe { step(member, h, true) }, h);
            } else if !m.container.contains(h) {
                // SAFETY: a zombie whose container is empty.
                unsafe { bury(member) };
            } else if m.next != h {
                // It holds `h`: let the others go first.
                // SAFETY: `member` and `h` hold zombies of one circle, and
                // after `unlink` `member` is alone in its own.
                unsafe {
                    unlink(member);
                    splice(zombie(h).prev, member);
                }
            } else {
                // Only it is left, and it holds `h`: the top goes, then it.
                // SAFETY: both hold zombies whose containers are empty;
                // `member` is in its own slot 0, outside `h`.
                unsafe {
                    bury(h);
                    bury(member);
                }
                return Ok(());
            }
        }

        if preempt::wanted() {
            return Err(Preempted);
        }
    }
}

/// Reclaim the container the zombie in `z` stands for, because the memory
/// it is in is being revoked: empty that container's own slots, and no more
/// of its deletion. A top then hands the rest of its deletion to a member,
/// promoted into `z`. A member finishes alone, unless it finds a paused
/// deletion's top: then it first leaves its circle and becomes a deletion of
/// its own, in its own slot 0, so a circle is never joined with itself, and
/// absorbs the paused one. A top inside its own table (one that heads a
/// cycle) is emptied completely, since it can't be promoted out of.
///
/// # Safety
/// `z` must hold a zombie.
unsafe fn reclaim(z: *mut Slot) -> Result<(), Preempted> {
    // SAFETY: `z` holds a zombie (caller's guarantee).
    let me = unsafe { zombie(z) };
    if me.top {
        if me.container.contains(z) {
            // SAFETY: `z` holds a top zombie.
            return unsafe { empty_from(z) };
        }
        loop {
            // SAFETY: `z` still holds its zombie: only `promote` or a
            // finished deletion empties it, and both return.
            if !unsafe { zombie(z) }.has_work(z) {
                // SAFETY: a top with no work left, outside its own table.
                unsafe { promote(z) };
                return Ok(());
            }
            // SAFETY: a zombie with work left, heading its deletion.
            let h = worked(unsafe { step(z, z, true) }, z);
            if h != z {
                // Its head moved inside its own table.
                // SAFETY: `step` returns the slot now holding the top.
                return unsafe { empty_from(h) };
            }
            if preempt::wanted() {
                return Err(Preempted);
            }
        }
    }

    loop {
        // SAFETY: `z` holds its member zombie until `bury` below.
        if !unsafe { zombie(z) }.has_work(z) {
            // SAFETY: a zombie whose container is empty.
            unsafe { bury(z) };
            return Ok(());
        }
        // SAFETY: a zombie with work left. As its own head it absorbs
        // nothing (`may_absorb` false), so its circle stays as it is.
        if let Step::FoundTop = unsafe { step(z, z, false) } {
            // SAFETY: `z` holds a zombie; once alone in its circle it can
            // head a deletion of its own.
            unsafe {
                unlink(z);
                set_top(z, true);
                return empty_from(z);
            }
        }
        if preempt::wanted() {
            return Err(Preempted);
        }
    }
}

/// What a step did.
enum Step {
    /// It went on; the deletion's head is now in this slot.
    Head(*mut Slot),
    /// It found a paused deletion's top, which it was told not to absorb.
    FoundTop,
}

fn worked(step: Step, h: *mut Slot) -> *mut Slot {
    match step {
        Step::Head(head) => head,
        Step::FoundTop => h,
    }
}

/// One step on the container the zombie in `z` stands for, in a deletion
/// headed in `h`: look at its next slot, `current`, a slot of a live
/// container.
///
/// # Safety
/// `z` must hold a zombie with work left; `h` a top zombie.
unsafe fn step(z: *mut Slot, h: *mut Slot, may_absorb: bool) -> Step {
    // SAFETY: `z` holds a zombie (caller's guarantee).
    let me = unsafe { zombie(z) };
    let index = me.remaining - 1;
    let current = me.container.slot(index);

    // The zombie itself, or the deletion's head, inside the table.
    if current == z || current == h {
        // SAFETY: `z` holds a zombie.
        unsafe { set_remaining(z, index) };
        return Step::Head(h);
    }

    // SAFETY: a slot of a live container.
    let cap = unsafe { (*current).cap };
    match cap {
        Cap::Null => {
            // SAFETY: `me` is the zombie in `z`; `h` the head.
            let rest = unsafe { empty_run(&me, z, h, index) };
            // SAFETY: `z` holds a zombie.
            unsafe { set_remaining(z, rest) };
            Step::Head(h)
        }

        Cap::Zombie { top: true, .. } => {
            if !may_absorb {
                return Step::FoundTop;
            }
            // SAFETY: a top found inside `z`'s container belongs to another
            // circle: a circle's own top is `h`, checked above.
            Step::Head(unsafe { absorb(z, current, h) })
        }

        Cap::Zombie { top: false, .. } => {
            panic!("cspace: a member zombie outside its own slot 0, at {current:p}")
        }

        Cap::Closing { .. } => {
            // SAFETY: `current` holds a closing capability.
            unsafe { close_step(current) };
            Step::Head(h)
        }

        _ => {
            // SAFETY: `current` is live.
            let last = unsafe { is_final(current) };
            if last && can_wait_on(cap) {
                // SAFETY: the last capability to an endpoint or
                // notification.
                unsafe { close_step(current) };
                return Step::Head(h);
            }
            if last
                && let Some(signals) = signal_slot(cap)
                // SAFETY: the signal slot of a live object is live.
                && !unsafe { signal_slot_step(signals) }
            {
                return Step::Head(h);
            }
            let Some(inner) = Container::of(cap).filter(|_| last) else {
                // SAFETY: `current` is live and holds `cap`.
                unsafe { remove(current, cap, last) };
                return Step::Head(h);
            };

            // The current slot takes the inner container's slot 0, which
            // takes the last capability and becomes its member zombie.
            stop_thread(cap);
            let first = inner.base;
            // SAFETY: `first` is slot 0 of the container `cap` names
            // (containers are live), and `current` is live. After the swap
            // `first` holds `cap`, the container's last capability; its
            // zombie starts a circle of one, which `splice` joins to `z`'s.
            unsafe {
                swap(current, first);
                moved(first, current);
                become_zombie(first, cap, false);
                splice(if z == first { current } else { z }, first);
            }
            Step::Head(if h == first { current } else { h })
        }
    }
}

/// The most empty slots one step passes: each costs little, so a run of
/// them shares a step (and its preemption point).
const EMPTY_RUN: usize = 32;

/// Where a step that found slot `index` of `me`'s container empty leaves
/// `remaining`: below the run of empty slots from `index` down, at most
/// `EMPTY_RUN` long, stopping at the zombie's own slot and the deletion's
/// head, which the next step looks at as usual.
///
/// # Safety
/// `me` must be the zombie in `z`; `h` the deletion's head.
unsafe fn empty_run(me: &Zombie, z: *mut Slot, h: *mut Slot, index: usize) -> usize {
    let low = (z == me.container.base) as usize;
    let stop = index.saturating_sub(EMPTY_RUN - 1).max(low);
    let mut next = index;
    while next > stop {
        let below = me.container.slot(next - 1);
        // SAFETY: a slot of the container `me` stands for, which is live.
        let empty = unsafe { (*below).cap.is_null() };
        if below == z || below == h || !empty {
            break;
        }
        next -= 1;
    }
    next
}

/// Absorb the paused deletion whose top is in `current` (in the container
/// `z` stands for) into the deletion headed in `h`: its top becomes a
/// member, in its own slot 0, whose capability comes to `current`; the
/// circles join. Returns where the head is now.
///
/// # Safety
/// `current` must hold a top zombie of another circle than `z`'s.
unsafe fn absorb(z: *mut Slot, current: *mut Slot, h: *mut Slot) -> *mut Slot {
    // SAFETY: `current` holds a zombie (caller's guarantee).
    let paused = unsafe { zombie(current) };
    let first = paused.container.base;

    // SAFETY: `first` is slot 0 of the paused zombie's container (live).
    // After the swap each holds the other's capability, and `moved` points
    // each one's circle at its new slot.
    unsafe {
        swap(current, first);
        moved(current, first);
        moved(first, current);
    }

    // SAFETY: `first` now holds the paused top, in its own slot 0, as a
    // member; its circle differs from `z`'s (caller's guarantee).
    unsafe {
        set_top(first, false);
        set_remaining(first, paused.remaining.max(1));
        splice(if z == first { current } else { z }, first);
    }
    if h == first { current } else { h }
}

/// The top in `z` is done: it goes, and the next member, if any, becomes the
/// top, moved into `z`.
///
/// # Safety
/// `z` must hold a top zombie with no work left, outside its own table.
unsafe fn promote(z: *mut Slot) {
    // SAFETY: `z` holds a zombie (caller's guarantee).
    let next = unsafe { zombie(z) }.next;
    // SAFETY: as above; its container is empty.
    unsafe { bury(z) };

    if next != z {
        // SAFETY: `next` held a member of `z`'s circle (linked slots are
        // live) and `z` is now empty; `moved` points its circle at `z`.
        unsafe {
            move_cap(next, z);
            moved(next, z);
            set_top(z, true);
        }
    }
}

/// Remove the zombie in `z`, whose container is empty: unlink it from its
/// circle and empty the slot. Its container is finalised.
///
/// # Safety
/// `z` must hold a zombie whose container has nothing left to empty.
unsafe fn bury(z: *mut Slot) {
    #[cfg(feature = "audit")]
    // SAFETY: `z` is live (caller's guarantee).
    crate::audit::ledger::finalised(&unsafe { (*z).cap }.named());

    // SAFETY: `z` holds a zombie; once unlinked, nothing in its circle
    // names it.
    unsafe {
        unlink(z);
        empty(z);
    }
}

/// Delete `cap`, which is in `slot` and isn't a container being emptied.
///
/// # Safety
/// `slot` must be a live slot holding `cap` (or, for a closing capability,
/// the object it stands for); `last` whether it is the object's last.
pub(super) unsafe fn remove(slot: *mut Slot, cap: Cap, last: bool) {
    #[cfg(feature = "audit")]
    if last {
        crate::audit::ledger::finalised(&cap);
    }

    // Emptying the slot before finalising keeps what finalising does from
    // reaching it again.
    // SAFETY: `slot` is live (caller's guarantee).
    unsafe { empty(slot) };
    // SAFETY: `cap` names a live object: nothing is reused during a call.
    unsafe { finalise(cap, last) };
}

fn stop_thread(cap: Cap) {
    if let Cap::Thread { ptr } = cap {
        // SAFETY: a thread capability names a live TCB.
        unsafe { crate::thread::stop(ptr as *mut crate::thread::Tcb) };
    }
}

/// A run of slots that deletion walks: a CNode's table or a thread's own
/// slots.
#[derive(Clone, Copy)]
pub(super) struct Container {
    pub(super) base: *mut Slot,
    /// Bytes from one slot to the next.
    pub(super) stride: usize,
    pub(super) count: usize,
}

impl Container {
    /// The slots `cap` holds, if it names a container.
    pub(super) fn of(cap: Cap) -> Option<Container> {
        match cap {
            Cap::CNode { ptr, radix, .. } => Some(Container {
                base: slot_at(ptr, 0),
                stride: 1 << SLOT_BITS,
                count: 1 << radix,
            }),

            Cap::Thread { ptr } => {
                let tcb = ptr as *mut crate::thread::Tcb;
                // SAFETY: a thread capability names a live TCB; this only
                // takes the address of its slots.
                let slots = unsafe { &raw mut (*tcb).slots };
                Some(Container {
                    base: slots.cast(),
                    stride: core::mem::size_of::<Slot>(),
                    count: crate::thread::TCB_SLOTS,
                })
            }

            _ => None,
        }
    }

    pub(super) fn slot(&self, index: usize) -> *mut Slot {
        self.base.wrapping_byte_add(index * self.stride)
    }

    pub(super) fn contains(&self, slot: *mut Slot) -> bool {
        let start = self.base.addr();
        let end = start + self.count * self.stride;
        (start..end).contains(&slot.addr())
    }
}

/// Finalise an object that holds no capabilities, if `last` was its last
/// capability. Nothing waits on an endpoint or notification by now
/// (`close`), and the signal slot of an interrupt line or a timer is empty;
/// an endpoint needs nothing more.
///
/// # Safety
/// `cap` must name a live object.
unsafe fn finalise(cap: Cap, last: bool) {
    match cap {
        Cap::Notification { ptr, .. } if last => {
            // SAFETY: a live notification (caller's guarantee).
            unsafe { notification::finalise(ptr as *mut _) };
        }

        Cap::Reply { ptr } if last => {
            // SAFETY: a live reply object (caller's guarantee).
            unsafe { endpoint::reply::finalise(ptr as *mut _) };
        }

        Cap::Timer { ptr } if last => {
            // SAFETY: a live timer (caller's guarantee).
            unsafe { timer::finalise(ptr as *mut _) };
        }

        Cap::InterruptHandler { line } if last => interrupt::release(line),
        Cap::Vspace(a) => crate::vspace::finalise(a, last),
        _ => {}
    }
}
