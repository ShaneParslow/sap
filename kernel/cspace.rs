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

use core::ptr;

use crate::cap::Cap;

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
    if bits >= usize::BITS { usize::MAX } else { (1 << bits) - 1 }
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
        let Cap::CNode { ptr, radix, guard_bits, guard } = node else {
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
        // SAFETY: slot is inside a live CNode.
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
    // SAFETY: resolve returns slots inside live CNodes.
    let cap = unsafe { (*slot).cap };
    if cap.is_null() { Err(LookupError::MissingCapability) } else { Ok((slot, cap)) }
}

/// Put an original capability (a boot capability or a newly created
/// object) into empty slot `dest`. If `parent` is given, the new
/// capability becomes its child, placed right after it; otherwise it starts
/// a tree of its own.
///
/// # Safety
/// `dest` (and `parent`) must be slots in live CNodes or TCBs; `dest` empty.
pub unsafe fn insert_original(cap: Cap, parent: Option<*mut Slot>, dest: *mut Slot) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        debug_assert!((*dest).cap.is_null());
        (*dest).cap = cap;
        (*dest).revocable = true;
        (*dest).first_badged = true;
        (*dest).prev = ptr::null_mut();
        (*dest).next = ptr::null_mut();
        if let Some(parent) = parent {
            link_after(parent, dest);
        }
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
/// Both must be slots in live CNodes or TCBs; `dest` empty, `src` not.
pub unsafe fn insert_derived(cap: Cap, src: *mut Slot, dest: *mut Slot) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        debug_assert!((*dest).cap.is_null());
        if let (Cap::Untyped { size_bits, device, base, .. }, Cap::Untyped { size_bits: s2, base: b2, .. }) = ((*src).cap, cap)
            && (base, size_bits) == (b2, s2)
        {
            (*src).cap = Cap::Untyped { size_bits, device, base, free_index: 1 << size_bits };
        }
        (*dest).cap = cap;
        (*dest).revocable = cap.is_revocable_copy(&(*src).cap);
        (*dest).first_badged = (*dest).revocable;
        link_after(src, dest);
    }
}

/// Move the capability in `src` to empty slot `dest`, keeping its place in
/// the derivation tree. `src` ends empty.
///
/// # Safety
/// Both must be slots in live CNodes or TCBs; `dest` empty.
pub unsafe fn move_cap(src: *mut Slot, dest: *mut Slot) {
    // SAFETY: per the caller's guarantee; neighbours on the list are live.
    unsafe {
        if src == dest {
            return;
        }
        let s = &mut *src;
        let d = &mut *dest;
        d.cap = s.cap;
        d.revocable = s.revocable;
        d.first_badged = s.first_badged;
        d.prev = s.prev;
        d.next = s.next;
        if !d.prev.is_null() {
            (*d.prev).next = dest;
        }
        if !d.next.is_null() {
            (*d.next).prev = dest;
        }
        s.cap = Cap::Null;
        s.prev = ptr::null_mut();
        s.next = ptr::null_mut();
        s.revocable = false;
        s.first_badged = false;
    }
}

unsafe fn link_after(prev: *mut Slot, slot: *mut Slot) {
    // SAFETY: both live (caller's guarantee); prev's successor is live.
    unsafe {
        let next = (*prev).next;
        (*slot).prev = prev;
        (*slot).next = next;
        (*prev).next = slot;
        if !next.is_null() {
            (*next).prev = slot;
        }
    }
}

/// Remove `slot` from the derivation tree and empty it.
unsafe fn empty(slot: *mut Slot) {
    // SAFETY: slot is live (caller's guarantee); its neighbours are live.
    unsafe {
        let s = &mut *slot;
        if !s.prev.is_null() {
            (*s.prev).next = s.next;
        }
        if !s.next.is_null() {
            (*s.next).prev = s.prev;
        }
        s.cap = Cap::Null;
        s.prev = ptr::null_mut();
        s.next = ptr::null_mut();
        s.revocable = false;
        s.first_badged = false;
    }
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
    // SAFETY: slot and its neighbours are live (caller's guarantee).
    unsafe {
        let s = &*slot;
        let same = |other: *mut Slot| !other.is_null() && (*other).cap.same_object_as(&s.cap);
        !same(s.prev) && !same(s.next)
    }
}

/// Whether the capability in `slot` has children.
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn has_children(slot: *mut Slot) -> bool {
    // SAFETY: per the caller's guarantee; the next slot is live.
    unsafe {
        let next = (*slot).next;
        !next.is_null() && is_parent_of(&*slot, &*next)
    }
}

/// Delete the capability in `slot`. If it was the last capability to its
/// object, the object is finalised: a thread stops, a mapped frame is
/// unmapped, and a CNode's or thread's capabilities are deleted in turn,
/// however deeply they nest. The object's memory stays where it is until
/// the untyped memory it came from is revoked.
///
/// Containers (CNodes and threads, which hold slots) are deleted without
/// recursion, so the kernel stack doesn't grow with the nesting. Deleting
/// the last capability to one swaps the capability in its slot 0 into the
/// slot being deleted, as seL4 does, and leaves a *marker* in slot 0: the
/// container's own capability, on no derivation list, with `prev` naming
/// the slot to go back to and `next` the container that slot is in. The
/// container's other slots are deleted from the last down; reaching the
/// marker means it is empty, and deletion goes back to the slot it names,
/// which now holds what slot 0 held. Nothing runs in between (the kernel
/// isn't preemptible), so nothing sees a marker.
///
/// TODO: a deletion takes time in proportion to everything it deletes, with
/// interrupts off, as revoking does; both need preemption points (seL4
/// restarts the call) once latency matters (with MCS scheduling).
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn delete(slot: *mut Slot) {
    // The container whose slots are being deleted and the index looked at.
    // Deletion starts with `slot` as a container of one and ends when that
    // slot is empty; `levels` counts the containers entered and not left.
    let mut at = Container::single(slot);
    let mut index = 0;
    let mut levels = 0;

    // SAFETY: slot is live (caller's guarantee); containers entered are
    // live until their memory is reused, which can't happen during this
    // call; their slots are live slots.
    unsafe {
        loop {
            let current = at.slot(index);

            if levels > 0 && index == 0 {
                // This container is empty: go back to where it was found.
                let (back, parent) = take_marker(current);
                levels -= 1;
                at = if levels == 0 {
                    Container::single(slot)
                } else {
                    Container::marked(parent)
                };
                index = at.index_of(back);
                continue;
            }

            let cap = (*current).cap;
            if cap.is_null() {
                if levels == 0 {
                    return;
                }
                index -= 1;
                continue;
            }

            let last = is_final(current);
            #[cfg(feature = "audit")]
            if last {
                crate::audit::ledger::finalised(&cap);
            }

            if last && let Some(inner) = Container::of(cap) {
                if let Cap::Thread { ptr } = cap {
                    crate::thread::stop(ptr as *mut crate::thread::Tcb);
                }
                empty(current);
                enter(inner, cap, current, at.base);
                at = inner;
                index = inner.count - 1;
                levels += 1;
                continue;
            }

            // Empty the slot before finalising, so nothing finalising does
            // can reach the capability again.
            empty(current);
            finalise(cap, last);
        }
    }
}

/// A run of slots that deletion walks: a CNode's table, a thread's own
/// slots, or the one slot a deletion starts in.
#[derive(Clone, Copy)]
struct Container {
    base: *mut Slot,
    /// Bytes from one slot to the next.
    stride: usize,
    count: usize,
}

impl Container {
    fn single(slot: *mut Slot) -> Container {
        Container {
            base: slot,
            stride: 0,
            count: 1,
        }
    }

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

    /// The container whose slot 0 at `base` holds a marker.
    ///
    /// # Safety
    /// `base` must be such a slot.
    unsafe fn marked(base: *mut Slot) -> Container {
        // SAFETY: per the caller's guarantee.
        let own = unsafe { (*base).cap };
        Container::of(own).expect("a marker names its container")
    }

    fn slot(&self, index: usize) -> *mut Slot {
        self.base.wrapping_byte_add(index * self.stride)
    }

    fn index_of(&self, slot: *mut Slot) -> usize {
        if self.stride == 0 {
            0
        } else {
            (slot.addr() - self.base.addr()) / self.stride
        }
    }
}

/// Enter `inner`, the container that `cap` (just taken from the empty slot
/// `from`, in the container at `from_base`) names: move its slot 0 into
/// `from` and leave the marker there.
///
/// # Safety
/// All live; `from` empty.
unsafe fn enter(inner: Container, cap: Cap, from: *mut Slot, from_base: *mut Slot) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        let first = inner.base;
        move_cap(first, from);
        (*first).cap = cap;
        (*first).prev = from;
        (*first).next = from_base;
    }
}

/// Clear the marker in `slot`, returning the slot it names and the base of
/// the container that slot is in.
///
/// # Safety
/// `slot` must hold a marker.
unsafe fn take_marker(slot: *mut Slot) -> (*mut Slot, *mut Slot) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        let s = &mut *slot;
        let found = (s.prev, s.next);
        s.cap = Cap::Null;
        s.prev = ptr::null_mut();
        s.next = ptr::null_mut();
        found
    }
}

/// Finalise an object that holds no slots, if `last` was its last
/// capability.
unsafe fn finalise(cap: Cap, last: bool) {
    // SAFETY: the object is live until its memory is reused, which can't
    // happen while this kernel call runs.
    unsafe {
        match cap {
            Cap::Notification { ptr, .. } if last => {
                crate::notification::finalise(ptr as *mut crate::notification::Notification);
            }

            Cap::Endpoint { ptr, .. } if last => {
                crate::endpoint::finalise_endpoint(ptr as *mut crate::endpoint::Endpoint);
            }

            Cap::Reply { ptr } if last => {
                crate::endpoint::finalise_reply(ptr as *mut crate::endpoint::Reply);
            }

            Cap::Arch(a) => crate::arch::finalise_cap(a, last),
            _ => {}
        }
    }
}

/// Delete every capability derived from the one in `slot`; the capability
/// itself stays. Between children, stops if an interrupt is waiting; the
/// derivation list is its progress, so running it again goes on.
///
/// # Safety
/// `slot` must be a live slot.
pub unsafe fn revoke(slot: *mut Slot) -> Result<(), crate::preempt::Preempted> {
    // SAFETY: per the caller's guarantee; children are live slots.
    unsafe {
        while has_children(slot) {
            delete((*slot).next);
            if has_children(slot) && crate::preempt::wanted() {
                return Err(crate::preempt::Preempted);
            }
        }
    }
    Ok(())
}

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of slots and derivation lists (`crate::audit`).

    use super::{Cap, Slot, is_parent_of};
    use crate::audit::ledger::{Identity, Ledger};

    /// Check `slot` and return its capability. An empty slot is on no list
    /// and keeps no flags. A full one is linked both ways with full
    /// neighbours, which must be live slots; if it heads a list, the whole
    /// list is checked.
    ///
    /// # Safety
    /// `slot` must be in memory.
    pub unsafe fn slot(slot: *mut Slot, ledger: &Ledger) -> Cap {
        // SAFETY: per the caller's guarantee.
        let s = unsafe { &*slot };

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

        for neighbour in [s.prev, s.next] {
            if !neighbour.is_null() {
                let live = ledger.is_slot(neighbour);
                assert!(
                    live,
                    "audit: {slot:p} links to {neighbour:p}, which isn't a live slot"
                );
            }
        }

        // SAFETY: the neighbours are live slots.
        unsafe {
            if !s.prev.is_null() {
                assert!(
                    (*s.prev).next == slot,
                    "audit: {slot:p}'s previous slot doesn't link back"
                );
                assert!(
                    !(*s.prev).cap.is_null(),
                    "audit: {slot:p} follows an empty slot"
                );
            }
            if !s.next.is_null() {
                assert!(
                    (*s.next).prev == slot,
                    "audit: {slot:p}'s next slot doesn't link back"
                );
                assert!(
                    !(*s.next).cap.is_null(),
                    "audit: an empty slot follows {slot:p}"
                );
            }
        }

        if s.prev.is_null() {
            // SAFETY: per the caller's guarantee.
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
        // SAFETY: per the caller's guarantee.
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

            // SAFETY: a live slot.
            let c = unsafe { &*current };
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
        // SAFETY: per the caller's guarantee.
        unsafe {
            let s = &*slot;
            s.prev.is_null() || !(*s.prev).cap.same_object_as(&s.cap)
        }
    }

    /// Check the objects in the untyped region whose capability is in
    /// `slot`: none is live above its watermark, and every live one is
    /// among its descendants, so revoking it reaches them all.
    ///
    /// # Safety
    /// `slot` must be a live slot holding an untyped capability, and its
    /// list must be live slots.
    pub unsafe fn untyped(slot: *mut Slot, ledger: &Ledger) {
        // SAFETY: per the caller's guarantee.
        let s = unsafe { &*slot };
        let Cap::Untyped {
            base,
            size_bits,
            free_index,
            ..
        } = s.cap
        else {
            return;
        };
        let end = base + (1usize << size_bits);

        let above = ledger.live_count(base + free_index, end);
        assert!(
            above == 0,
            "audit: untyped {slot:p} has {above} live object(s) above its watermark"
        );

        let mut descendants = 0;
        let mut next = s.next;
        // SAFETY: the list is live slots (caller's guarantee).
        unsafe {
            while !next.is_null() && is_parent_of(s, &*next) {
                if starts_run(next) && Identity::of(&(*next).cap).is_some() {
                    descendants += 1;
                }
                next = (*next).next;
            }
        }

        let inside = ledger.live_count(base, end);
        assert!(
            descendants == inside,
            "audit: untyped {slot:p} holds {inside} live object(s), {descendants} of them descendants"
        );
    }
}
