//! Capability spaces: slots, the derivation tree, and resolving capability
//! addresses. All three follow seL4.
//!
//! **Slots.** A CNode is an array of `Slot`s. Each slot holds a capability
//! and its place in the derivation tree.
//!
//! **Derivation tree.** Every slot in the system is on one doubly linked
//! list (seL4's "mapping database"), ordered so that a capability's
//! descendants follow it directly. A capability derived from another is
//! inserted right after its source; whether it is a *child* or a sibling is
//! computed (`is_parent_of`), not stored. Revoking a capability deletes the
//! run of children that follows it. No memory is allocated: the links live
//! in the slots.
//!
//! **Addresses.** A capability address (a CPtr) is resolved through a tree
//! of CNodes like a page-table walk: each CNode consumes `guard_bits` bits
//! that must equal its guard, then `radix` bits that index a slot. If that
//! slot holds another CNode and bits remain, the walk continues there.
//!
//! # Safety model
//!
//! The functions here work on raw slot pointers. The `// SAFETY:` comments
//! cite these facts by name:
//!
//! - **Live slot**: a slot in a CNode's table or among a thread's own slots
//!   whose memory hasn't been reused. Callers pass live slots.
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
//!   until they return.
//! - **One thread of control**: a kernel call runs alone (one hart,
//!   interrupts off), so nothing else touches a slot between two accesses
//!   here. Slots are read and written through their raw pointers, field by
//!   field or as whole copies (`Slot` holds only plain data); no reference
//!   to a slot is kept across a call that could reach it another way.

use core::ptr;

use crate::cap::Cap;
use crate::preempt::{self, Preempted};
use crate::{endpoint, notification};

/// log2 of the size of a slot in memory.
pub const SLOT_BITS: usize = 6;

#[repr(C)]
pub struct Slot {
    pub cap: Cap,
    prev: *mut Slot,
    next: *mut Slot,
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
        revocable: false,
        first_badged: false,
    };
}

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
fn slot_at(cnode: usize, i: usize) -> *mut Slot {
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
            // SAFETY: `slot` is live and holds `cap`.
            unsafe { remove(slot, cap, true) };
            Ok(())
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

/// Whether threads can wait on the object `cap` names: an endpoint or a
/// notification.
fn can_wait_on(cap: Cap) -> bool {
    matches!(cap, Cap::Endpoint { .. } | Cap::Notification { .. })
}

/// Delete the last capability to an endpoint or notification, in `slot`, a
/// step at a time (`close_step`), with a preemption point after each.
///
/// # Safety
/// `slot` must hold the last capability to an endpoint or notification, or
/// a closing capability.
unsafe fn close(slot: *mut Slot) -> Result<(), Preempted> {
    loop {
        // SAFETY: per the caller's guarantee; until it is empty the slot
        // still holds that capability or a closing one.
        if unsafe { close_step(slot) } {
            return Ok(());
        }
        if preempt::wanted() {
            return Err(Preempted);
        }
    }
}

/// One step in deleting the last capability to an endpoint or notification,
/// in `slot`. While threads wait on the object, the capability is closing
/// and the first waiter's call is restarted: it runs again, finds the
/// capability gone and fails. Once none waits, the object is finalised and
/// the slot emptied. Returns whether the slot is empty.
///
/// The work is as long as the queue, which the deleter pays for: it drops
/// the last reference, and closing keeps anyone from making the queue
/// longer meanwhile.
///
/// # Safety
/// As for `close`.
unsafe fn close_step(slot: *mut Slot) -> bool {
    // SAFETY: `slot` is live (caller's guarantee).
    let object = unsafe { (*slot).cap }.named();
    let (notification, ptr, still_waiting) = match object {
        Cap::Endpoint { ptr, .. } => {
            // SAFETY: the last capability names a live endpoint.
            let waiting = unsafe { endpoint::wake_first(ptr as *mut _) };
            (false, ptr, waiting)
        }

        Cap::Notification { ptr, .. } => {
            // SAFETY: the last capability names a live notification.
            let waiting = unsafe { notification::wake_first(ptr as *mut _) };
            (true, ptr, waiting)
        }

        other => panic!("cspace: closing {other:?}, which nothing waits on"),
    };

    if still_waiting {
        // SAFETY: `slot` is live; its place on the list stays.
        unsafe { (*slot).cap = Cap::Closing { notification, ptr } };
        return false;
    }
    // SAFETY: `slot` is live and holds the object's last capability.
    unsafe { remove(slot, object, true) };
    true
}

/// Delete `cap`, which is in `slot` and isn't a container being emptied.
///
/// # Safety
/// `slot` must be a live slot holding `cap` (or, for a closing capability,
/// the object it stands for); `last` whether it is the object's last.
unsafe fn remove(slot: *mut Slot, cap: Cap, last: bool) {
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

/// A zombie's fields.
#[derive(Clone, Copy)]
struct Zombie {
    top: bool,
    container: Container,
    remaining: usize,
    next: *mut Slot,
    prev: *mut Slot,
}

impl Zombie {
    /// Whether its container has slots left to look at. A zombie in its own
    /// table's slot 0 leaves that slot for last: it is the zombie.
    fn has_work(&self, z: *mut Slot) -> bool {
        let low = (z == self.container.base) as usize;
        self.remaining > low
    }
}

/// The zombie in `z`.
///
/// # Safety
/// `z` must be a live slot holding a zombie.
unsafe fn zombie(z: *mut Slot) -> Zombie {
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
unsafe fn become_zombie(slot: *mut Slot, cap: Cap, top: bool) {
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
    unsafe { (*slot).cap = zombie };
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
    unsafe { (*z).cap = cap };
}

/// Set one field of the zombie in `z`; a slot without one is left alone.
///
/// # Safety
/// `z` must be a live slot.
unsafe fn set_remaining(z: *mut Slot, value: usize) {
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
unsafe fn set_top(z: *mut Slot, value: bool) {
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
unsafe fn splice(a: *mut Slot, b: *mut Slot) {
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
unsafe fn unlink(z: *mut Slot) {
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
unsafe fn moved(old: *mut Slot, new: *mut Slot) {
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

/// A run of slots that deletion walks: a CNode's table or a thread's own
/// slots.
#[derive(Clone, Copy)]
struct Container {
    base: *mut Slot,
    /// Bytes from one slot to the next.
    stride: usize,
    count: usize,
}

impl Container {
    /// The slots `cap` holds, if it names a container.
    fn of(cap: Cap) -> Option<Container> {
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

    fn slot(&self, index: usize) -> *mut Slot {
        self.base.wrapping_byte_add(index * self.stride)
    }

    fn contains(&self, slot: *mut Slot) -> bool {
        let start = self.base.addr();
        let end = start + self.count * self.stride;
        (start..end).contains(&slot.addr())
    }
}

/// Finalise an object that holds no slots, if `last` was its last
/// capability. Nothing waits on an endpoint or notification by now
/// (`close`); an endpoint needs nothing more.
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
            unsafe { endpoint::finalise_reply(ptr as *mut _) };
        }

        Cap::Arch(a) => crate::arch::finalise_cap(a, last),
        _ => {}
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

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of slots and derivation lists (`crate::audit`).
    //!
    //! The audit only reads, and nothing writes while it runs (one thread
    //! of control), so the slots it checks are read as copies. Pointers it
    //! follows are checked against the ledger (`Ledger::is_slot`) first.

    use super::{Cap, Slot, is_parent_of, zombie};
    use crate::audit::ledger::{Identity, Ledger};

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
}
