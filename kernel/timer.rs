//! Timers: kernel objects that signal a notification at a set time. They are
//! how a program waits for a time, by itself or, on one notification,
//! together with whatever else it waits for.
//!
//! A timer is made from untyped memory like any object, and needs no
//! authority beyond that: any program can read the time. Its holder gives it
//! the notification to signal, then arms it with a deadline
//! (`crate::invocation::timer`). When the deadline passes, the timer signals
//! the notification once, with the badge of the capability it was given, and
//! is no longer armed.
//!
//! Like an interrupt line (`crate::interrupt`), a timer holds the
//! notification's capability in a slot of its own, on the derivation tree
//! like any other: revoking it, or the memory the notification is in, empties
//! the slot, and the timer then signals nobody.
//!
//! **The armed timers** form a tree, linked through the timers themselves, so
//! arming takes no memory. It is a *radix priority search tree*: ordered as a
//! heap, so the timer due first is at the root, and branching on the bits of
//! the timers' keys, so its depth is bounded. A key is a deadline and, to tell
//! equal ones apart, the timer's address: `KEY_BITS` bits. A timer at depth
//! `d` shares its first `d` bits with everything below it, which is on its
//! side 0 or 1 by the bit after those, and none of which is due before it.
//! So arming and disarming take at most `KEY_BITS` steps, however many timers
//! other programs have armed.
//!
//! That tree, and what is in the timers but their slots, has one lock (`ARMED`),
//! which comes after that on capabilities, and before a notification's. The deadline of the
//! first is also outside of it (`FIRST_DEADLINE`), so that a CPU takes the lock at its
//! ticks only if a timer is due.
//!
//! `crate::clock` shares the machine's one hardware timer between the
//! scheduler's ticks and these: it is told of deadlines earlier
//! than what it is set to (`expect`), and calls `fire_due` when one may have
//! passed.

use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use sap_abi::{error, rights};

use crate::cap::Cap;
use crate::clock;
use crate::lock::{Locked, rank};
use crate::notification;
use crate::slots::{self, Slot};

/// log2 of a timer's size in memory.
pub const TIMER_BITS: usize = 7;

/// The bits of a key.
const KEY_BITS: usize = u128::BITS as usize;

/// The most timers fired at one interrupt, which bounds how long it takes.
const FIRED_AT_ONCE: usize = 8;

/// A timer. All zero, as retyped, it isn't armed and has no notification.
#[repr(C)]
pub struct Timer {
    /// The capability to the notification it signals, or empty.
    notification: Slot,
    /// When it is due, in units of the machine's time, while it is armed.
    deadline: u64,
    armed: bool,
    /// Whether it was deleted. Another CPU may have found it just before.
    is_dead: bool,
    /// Its place in the tree while it is armed; null otherwise.
    parent: *mut Timer,
    children: [*mut Timer; 2],
}

const _: () = assert!(size_of::<Timer>() <= 1 << TIMER_BITS);

/// The tree of armed timers, with its lock.
static ARMED: Locked<Tree, { rank::TIMERS }> = Locked::new(Tree {
    first: ptr::null_mut(),
});

/// When the first armed timer is due; never, `u64::MAX`, if there is none. Written with the
/// lock (`Tree::put`), read without: a CPU that reads an earlier value may miss a timer
/// armed just now, but the CPU that armed it expects that one itself (`clock::expect`).
static FIRST_DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);

/// The tree of armed timers: its root, the one due first, or null.
struct Tree {
    first: *mut Timer,
}

// SAFETY: timers belong to no CPU's memory; what is done with those in the tree is done
// with its lock.
unsafe impl Send for Tree {}

/// The kernel's slot for the notification `timer` signals.
///
/// # Safety
/// `timer` must be a live timer.
pub unsafe fn notification_slot(timer: *mut Timer) -> *mut Slot {
    // SAFETY: `timer` is live (caller's guarantee); this only takes a field's
    // address.
    unsafe { &raw mut (*timer).notification }
}

/// Make `timer` signal the notification whose capability, `cap`, is in
/// `source`, from now on; its slot must have been emptied
/// (`slots::empty_signal_slot`).
///
/// # Safety
/// `timer` must be a live timer, and `source` a live slot holding `cap`, a
/// notification capability that may signal.
pub unsafe fn set_notification(timer: *mut Timer, source: *mut Slot, cap: Cap) {
    // SAFETY: `timer` is live, so its slot is, and it is empty; `source` is a
    // live slot holding `cap` (caller's guarantee).
    unsafe { slots::insert_derived(cap.masked(rights::WRITE), source, notification_slot(timer)) };
}

/// Arm `timer` with `deadline`, instead of the one it had if it was armed. If
/// that has passed, it signals at once. Fails, with an error code, if it has
/// no notification to signal, or was deleted.
///
/// # Safety
/// `timer` must be a live timer.
pub unsafe fn arm(timer: *mut Timer, deadline: u64) -> Result<(), usize> {
    let mut tree = ARMED.lock();
    // SAFETY: `timer` is live (caller's guarantee), and the lock is held; one field.
    if unsafe { (*timer).is_dead } {
        return Err(error::INVALID_CAPABILITY);
    }
    // SAFETY: as above; its slot's capability, copied out.
    let cap = unsafe { slots::cap_in(&raw const (*timer).notification) };
    if !matches!(cap, Cap::Notification { .. }) {
        return Err(error::INVALID_CAPABILITY);
    }

    // SAFETY: `timer` is live.
    unsafe { tree.disarm(timer) };
    if deadline <= clock::now() {
        // SAFETY: as above.
        unsafe { signal(timer) };
        return Ok(());
    }

    // SAFETY: as above, and no longer armed.
    unsafe {
        (*timer).deadline = deadline;
        tree.insert(timer);
    }
    drop(tree);
    clock::expect(deadline);
    Ok(())
}

/// Disarm `timer`, if it is armed: it won't signal until it is armed again.
///
/// # Safety
/// `timer` must be a live timer.
pub unsafe fn disarm(timer: *mut Timer) {
    // SAFETY: `timer` is live (caller's guarantee).
    unsafe { ARMED.lock().disarm(timer) };
}

/// Disarm `timer` for good: its last capability is gone.
///
/// # Safety
/// `timer` must be a live timer.
pub unsafe fn finalise(timer: *mut Timer) {
    let mut tree = ARMED.lock();
    // SAFETY: `timer` is live (caller's guarantee), and the lock is held.
    unsafe {
        tree.disarm(timer);
        (*timer).is_dead = true;
    }
}

/// Fire the timers whose deadline has passed by `now`, at most
/// `FIRED_AT_ONCE` of them, the earliest first. Returns the deadline of the
/// first one still armed, which has passed if there were more, or `u64::MAX`.
pub fn fire_due(now: u64) -> u64 {
    let first = FIRST_DEADLINE.load(Ordering::Relaxed);
    if first > now {
        return first;
    }

    let mut tree = ARMED.lock();
    for _ in 0..FIRED_AT_ONCE {
        let timer = tree.first;
        // SAFETY: an armed timer is live: deleting it disarms it.
        if timer.is_null() || unsafe { (*timer).deadline } > now {
            break;
        }
        // SAFETY: as above.
        unsafe {
            tree.remove(timer);
            signal(timer);
        }
    }

    FIRST_DEADLINE.load(Ordering::Relaxed)
}

/// Signal the notification of `timer`, if it still has one.
///
/// # Safety
/// `timer` must be a live timer.
unsafe fn signal(timer: *mut Timer) {
    // SAFETY: `timer` is live (caller's guarantee); its slot's capability,
    // copied out.
    let cap = unsafe { slots::cap_in(&raw const (*timer).notification) };
    if let Cap::Notification { ptr, badge, .. } = cap {
        // SAFETY: a notification capability names a live notification.
        unsafe { notification::signal(ptr as *mut _, badge) };
    }
}

/// What the tree is ordered by: the deadline, then the address, which no two
/// timers share.
///
/// # Safety
/// `timer` must be a live timer.
unsafe fn key(timer: *mut Timer) -> u128 {
    // SAFETY: `timer` is live (caller's guarantee); one field.
    let deadline = unsafe { (*timer).deadline };
    (deadline as u128) << 64 | timer.addr() as u128
}

/// On which side of a timer at `depth` one with `key` belongs.
fn side(key: u128, depth: usize) -> usize {
    (key >> (KEY_BITS - 1 - depth)) as usize & 1
}

impl Tree {
    /// Disarm `timer`, if it is armed.
    ///
    /// # Safety
    /// `timer` must be a live timer.
    unsafe fn disarm(&mut self, timer: *mut Timer) {
        // SAFETY: `timer` is live (caller's guarantee), and who has this has the lock;
        // one field.
        if unsafe { (*timer).armed } {
            // SAFETY: as above, and it is armed.
            unsafe { self.remove(timer) };
        }
    }

    /// Put `timer`, or none if it is null, in the tree below `parent` on side
    /// `side`; at the root if `parent` is null.
    ///
    /// # Safety
    /// Both must be null or live timers.
    unsafe fn put(&mut self, parent: *mut Timer, side: usize, timer: *mut Timer) {
        if parent.is_null() {
            self.first = timer;
            let deadline = match timer.is_null() {
                true => u64::MAX,
                // SAFETY: `timer` is live (caller's guarantee); one field.
                false => unsafe { (*timer).deadline },
            };
            FIRST_DEADLINE.store(deadline, Ordering::Relaxed);
        } else {
            // SAFETY: `parent` is live (caller's guarantee); one field.
            unsafe { (*parent).children[side] = timer };
        }
        if !timer.is_null() {
            // SAFETY: `timer` is live (caller's guarantee); one field.
            unsafe { (*timer).parent = parent };
        }
    }

    /// Add `timer`, with its deadline set, to the tree: going down from the root,
    /// it takes the place of the first timer due after it, and that one goes on
    /// down instead, until there is an empty place.
    ///
    /// # Safety
    /// `timer` must be a live timer that isn't armed.
    unsafe fn insert(&mut self, timer: *mut Timer) {
        // SAFETY: `timer` is live (caller's guarantee); one field.
        unsafe { (*timer).armed = true };

        let mut going_down = timer;
        let mut parent = ptr::null_mut();
        let mut at = self.first;
        let mut from_side = 0;
        let mut depth = 0;
        while !at.is_null() {
            // SAFETY: `at` is in the tree, and armed timers are live; so is
            // `going_down`, which is `timer` or was in the tree.
            if unsafe { key(going_down) < key(at) } {
                // SAFETY: as above: `going_down`, on no place, takes `at`'s, with
                // its children, each live or null.
                unsafe {
                    let children = (*at).children;
                    self.put(parent, from_side, going_down);
                    self.put(going_down, 0, children[0]);
                    self.put(going_down, 1, children[1]);
                    (*at).children = [ptr::null_mut(); 2];
                }
                core::mem::swap(&mut going_down, &mut at);
            }

            // SAFETY: as above.
            from_side = side(unsafe { key(going_down) }, depth);
            parent = at;
            // SAFETY: as above; one field.
            at = unsafe { (*parent).children[from_side] };
            depth += 1;
        }
        // SAFETY: an empty place; `parent` is null or in the tree, `going_down`
        // is live.
        unsafe { self.put(parent, from_side, going_down) };
    }

    /// Take `timer` out of the tree: the earlier of its children takes its place,
    /// the earlier of that one's children takes that one's, and so on down. An
    /// only child does too, by itself: were it to bring those below it, they would
    /// all be a step higher than the bits they are placed by.
    ///
    /// # Safety
    /// `timer` must be a live timer that is armed.
    unsafe fn remove(&mut self, timer: *mut Timer) {
        // SAFETY: `timer` is live (caller's guarantee); its links.
        let mut parent = unsafe { (*timer).parent };
        // SAFETY: as above.
        let mut orphans = unsafe { (*timer).children };
        // SAFETY: an armed timer's parent is null or armed, and so live.
        let is_second = !parent.is_null() && unsafe { (*parent).children[1] } == timer;
        let mut from_side = is_second as usize;

        loop {
            let [a, b] = orphans;
            // SAFETY: those that aren't null are armed, and so live.
            let is_b = !b.is_null() && (a.is_null() || unsafe { key(b) < key(a) });
            let earlier_side = is_b as usize;
            let earlier = orphans[earlier_side];
            let other = orphans[1 - earlier_side];
            if earlier.is_null() {
                // SAFETY: `parent` is null or armed, and so live.
                unsafe { self.put(parent, from_side, ptr::null_mut()) };
                break;
            }

            // SAFETY: as above; `other` may be null. The earlier one keeps its
            // side for its own children, which are left to place.
            unsafe {
                orphans = (*earlier).children;
                self.put(parent, from_side, earlier);
                self.put(earlier, 1 - earlier_side, other);
            }
            parent = earlier;
            from_side = earlier_side;
        }

        // SAFETY: `timer` is live; nothing in the tree points at it any more.
        unsafe {
            (*timer).armed = false;
            (*timer).parent = ptr::null_mut();
            (*timer).children = [ptr::null_mut(); 2];
        }
    }
}

#[cfg(feature = "audit")]
pub mod audit {
    //! The audit's checks of timers (`crate::audit`).

    use core::mem::offset_of;

    use sap_abi::object;

    use super::{ARMED, KEY_BITS, Timer, key, side};
    use crate::audit::ledger::{Identity, Ledger};

    /// Where a timer's slot is in it.
    pub const SLOT_OFFSET: usize = offset_of!(Timer, notification);

    /// Whether `timer` is a live one that is armed.
    fn is_armed(timer: *mut Timer, ledger: &Ledger) -> bool {
        let identity = Identity::at(timer.addr(), object::TIMER);
        // SAFETY: a live timer, once the ledger says so; one field.
        ledger.live(identity).is_some() && unsafe { (*timer).armed }
    }

    /// Check that the root of the tree is an armed timer, or none.
    pub fn root(ledger: &Ledger) {
        let root = ARMED.lock().first;
        assert!(
            root.is_null() || is_armed(root, ledger),
            "audit: the first timer, {root:p}, isn't live and armed"
        );
    }

    /// Check `timer`'s place: none if it isn't armed; otherwise on a path to
    /// the root where every timer links both ways, is due no later than the
    /// one below it, and has it on the side its key says.
    ///
    /// # Safety
    /// `timer` must be a live timer.
    pub unsafe fn timer(timer: *mut Timer, ledger: &Ledger) {
        // SAFETY: a live timer (caller's guarantee); its fields, by value.
        let (armed, parent, children) =
            unsafe { ((*timer).armed, (*timer).parent, (*timer).children) };
        if !armed {
            let linked = !parent.is_null() || children.iter().any(|child| !child.is_null());
            assert!(!linked, "audit: {timer:p} isn't armed but has links");
            assert!(
                ARMED.lock().first != timer,
                "audit: {timer:p} isn't armed but is the first"
            );
            return;
        }

        for child in children.into_iter().filter(|child| !child.is_null()) {
            // SAFETY: live, once `is_armed` says so; one field.
            let linked = is_armed(child, ledger) && unsafe { (*child).parent } == timer;
            assert!(linked, "audit: {timer:p}'s child {child:p} isn't its own");
        }

        // The timers above it, nearest first, then what each says of it.
        let mut depth = 0;
        let mut at = timer;
        // SAFETY: `at` is live throughout: checked before going on to it.
        while !unsafe { (*at).parent }.is_null() {
            // SAFETY: as above.
            at = unsafe { (*at).parent };
            assert!(
                is_armed(at, ledger),
                "audit: {at:p}, above {timer:p}, isn't live and armed"
            );
            depth += 1;
            assert!(depth <= KEY_BITS, "audit: {timer:p} is too deep");
        }
        assert!(
            at == ARMED.lock().first,
            "audit: {timer:p} isn't below the first timer"
        );

        let mut below = timer;
        // SAFETY: live, and so is everything above it (checked above).
        let own = unsafe { key(timer) };
        while depth > 0 {
            depth -= 1;
            // SAFETY: as above.
            let above = unsafe { (*below).parent };
            // SAFETY: as above.
            let (above_key, child) = unsafe { (key(above), (*above).children[side(own, depth)]) };
            assert!(
                child == below,
                "audit: {timer:p} is on the wrong side of {above:p}"
            );
            assert!(
                above_key < own,
                "audit: {timer:p} is due before {above:p}, above it"
            );
            below = above;
        }
    }
}
