//! Notifications, as in seL4: a notification is idle, has threads waiting
//! on it, or is active with signals nobody has taken yet. `Signal` hands the
//! signaller's badge to the first waiter, or ORs it into the pending bits;
//! `Wait` takes the pending bits, blocking while there are none; `Poll`
//! takes them without blocking.
//!
//! "Active" is a state of its own rather than "the bits are nonzero", so a
//! signal through an unbadged capability (badge 0) is still pending.
//!
//! The waiter queue is threaded through the waiting threads' TCBs, so a
//! notification is a fixed 32 bytes however many threads wait on it.
//!
//! A notification's lock protects its state, its queue, the registers of the
//! threads in it, and both ends of the link to the thread bound to it. The lock
//! comes before an endpoint's (`crate::lock`), as a signal may take the bound
//! thread from one.
//!
//! The state is read and written as a whole `State` value through the raw
//! pointer, and no reference to a notification or a waiting thread is kept
//! across a call.

use core::ptr;
use core::sync::atomic::Ordering;

use sap_abi::syscall::register::notification::{BITS, ERROR};

use crate::lock::{Held, Lock, rank};
use crate::thread::{self, Tcb, ThreadState};
use crate::{cpu, endpoint, sched};

/// log2 of a notification's size in memory.
pub const NOTIFICATION_BITS: usize = 5;

#[repr(C)]
pub struct Notification {
    lock: Lock<{ rank::NOTIFICATION }>,
    /// Which `State` it is in.
    kind: Kind,
    /// Whether its last capability is being deleted, or is gone: nobody begins to
    /// wait here any more. Who comes with a capability that they looked up before
    /// starts the system call again, and won't find it.
    is_dead: bool,
    /// What `kind` says is there.
    content: Content,
    /// While threads wait: the last of them.
    tail: *mut Tcb,
    /// The thread bound to this notification: a signal wakes it from RECV
    /// on any endpoint.
    bound: *mut Tcb,
}

const _: () = assert!(core::mem::size_of::<Notification>() <= 1 << NOTIFICATION_BITS);

/// The kind of `State` a notification stores. Idle is zero, so a zeroed
/// notification is idle.
#[repr(u8)]
#[derive(Clone, Copy)]
enum Kind {
    Idle = 0,
    Waiting,
    Active,
}

/// The first waiting thread, or the signals' bits.
#[derive(Clone, Copy)]
union Content {
    head: *mut Tcb,
    bits: u64,
}

/// What a notification is doing. Waiters and pending signals never coexist: a
/// signal that finds a thread waiting goes straight to it.
#[derive(Clone, Copy)]
enum State {
    Idle,

    /// Threads blocked in `Wait`, first to last.
    Waiting {
        head: *mut Tcb,
        tail: *mut Tcb,
    },

    /// Signals nobody has taken: the OR of their badges, possibly 0.
    Active {
        bits: u64,
    },
}

/// Take the lock of `ntfn`, until the result is dropped.
///
/// # Safety
/// `ntfn` must be a live notification, and stay one while the lock is held.
unsafe fn hold(ntfn: *mut Notification) -> Held<'static> {
    // SAFETY: `ntfn` is live (caller's guarantee); a reference to the lock alone,
    // which is only ever used by shared ones.
    let lock = unsafe { &(*ntfn).lock };
    lock.hold()
}

/// The state of `ntfn`.
///
/// # Safety
/// `ntfn` must be a live notification whose lock is held.
unsafe fn state(ntfn: *mut Notification) -> State {
    // SAFETY: per the caller's guarantee; fields read by value. The content is
    // what the kind says, as `set_state` writes them together.
    unsafe {
        match (*ntfn).kind {
            Kind::Idle => State::Idle,
            Kind::Waiting => State::Waiting {
                head: (*ntfn).content.head,
                tail: (*ntfn).tail,
            },
            Kind::Active => State::Active {
                bits: (*ntfn).content.bits,
            },
        }
    }
}

/// Put `ntfn` in `state`.
///
/// # Safety
/// As for `state`.
unsafe fn set_state(ntfn: *mut Notification, state: State) {
    let (kind, content, tail) = match state {
        State::Idle => (Kind::Idle, Content { bits: 0 }, ptr::null_mut()),
        State::Waiting { head, tail } => (Kind::Waiting, Content { head }, tail),
        State::Active { bits } => (Kind::Active, Content { bits }, ptr::null_mut()),
    };
    // SAFETY: per the caller's guarantee; three fields.
    unsafe {
        (*ntfn).kind = kind;
        (*ntfn).content = content;
        (*ntfn).tail = tail;
    }
}

/// Signal `ntfn` with `badge`: wake the first waiter with it, or add it to
/// the pending bits.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn signal(ntfn: *mut Notification, badge: u64) {
    // SAFETY: per the caller's guarantee.
    let _held = unsafe { hold(ntfn) };
    // SAFETY: live and locked.
    let pending = match unsafe { state(ntfn) } {
        State::Idle => badge,
        State::Active { bits } => bits | badge,

        State::Waiting { head, .. } => {
            // SAFETY: `head` is in the queue of `ntfn`, which is locked.
            unsafe { dequeue(ntfn, head) };
            // A waiting thread is blocked, so nothing refers to its
            // registers.
            // SAFETY: a queued thread is live; two writes of its registers.
            unsafe {
                (*head).context.set_word(BITS, badge);
                (*head).context.set_result(ERROR, sap_abi::error::OK);
            }
            // SAFETY: live and, dequeued, on no queue.
            unsafe { sched::make_runnable(head) };
            return;
        }
    };

    // SAFETY: live and locked.
    unsafe { offer(ntfn, pending) };
}

/// Give `pending`, the bits of all signals on `ntfn` that nobody took, to the thread bound
/// to it, if that waits in RECV on an endpoint; otherwise keep them.
///
/// # Safety
/// `ntfn` must be a live notification that no thread waits on, and its lock held.
unsafe fn offer(ntfn: *mut Notification, pending: u64) {
    // SAFETY: `ntfn` is live and locked; one field.
    let bound = unsafe { (*ntfn).bound };
    // SAFETY: a bound thread is live, and the lock is held.
    let taken = !bound.is_null() && unsafe { endpoint::wake_bound(bound, pending) };
    let state = match taken {
        true => State::Idle,
        false => State::Active { bits: pending },
    };
    // SAFETY: live and locked.
    unsafe { set_state(ntfn, state) };
}

/// Take the pending bits for `tcb`'s `Wait`. Returns them if a signal is
/// pending; otherwise blocks `tcb` on the notification and returns None,
/// and the bits arrive in its registers when it is woken.
///
/// # Safety
/// `ntfn` must be a live notification and `tcb` the live, running thread, with
/// no reference to its registers live.
pub unsafe fn wait(ntfn: *mut Notification, tcb: *mut Tcb) -> Option<u64> {
    // SAFETY: `ntfn` is live (caller's guarantee).
    let _held = unsafe { hold(ntfn) };
    // SAFETY: live and locked.
    if let Some(bits) = unsafe { take_signals(ntfn) } {
        return Some(bits);
    }

    // SAFETY: as above; one field.
    if unsafe { (*ntfn).is_dead } {
        // SAFETY: `tcb` is live, its registers referred to by nothing else.
        unsafe { thread::start_over(tcb) };
        return None;
    }

    // SAFETY: `tcb` is the live, running thread.
    if unsafe { sched::block(tcb, ThreadState::BlockedOnNotification, ntfn as usize) } {
        // SAFETY: `ntfn` is locked, with no signal pending; `tcb`, just blocked,
        // is on no queue.
        unsafe { enqueue(ntfn, tcb) };
    }
    None
}

/// Take the pending bits without blocking: None if no signal is pending.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn poll(ntfn: *mut Notification) -> Option<u64> {
    // SAFETY: per the caller's guarantee.
    let _held = unsafe { hold(ntfn) };
    // SAFETY: live and locked.
    unsafe { take_signals(ntfn) }
}

/// Take the pending bits, if a signal is pending.
///
/// # Safety
/// `ntfn` must be a live notification whose lock is held.
unsafe fn take_signals(ntfn: *mut Notification) -> Option<u64> {
    // SAFETY: per the caller's guarantee.
    let State::Active { bits } = (unsafe { state(ntfn) }) else {
        return None;
    };
    // SAFETY: as above.
    unsafe { set_state(ntfn, State::Idle) };
    Some(bits)
}

/// The notification bound to a thread, and its lock, held until this is dropped.
pub struct Bound {
    ntfn: *mut Notification,
    _held: Held<'static>,
}

impl Bound {
    /// Take the pending bits, if a signal is pending.
    pub fn take_signals(&self) -> Option<u64> {
        // SAFETY: a bound notification is live, and this has the lock.
        unsafe { take_signals(self.ntfn) }
    }
}

/// Take the lock of the notification bound to `tcb`, if there is one. While it is
/// held, no signal comes, and the two stay bound.
///
/// # Safety
/// `tcb` must be a live TCB.
pub unsafe fn hold_bound(tcb: *mut Tcb) -> Option<Bound> {
    loop {
        // SAFETY: per the caller's guarantee; one field.
        let ntfn = unsafe { (*tcb).bound_notification.load(Ordering::Relaxed) };
        if ntfn.is_null() {
            return None;
        }

        // SAFETY: it was bound a moment ago, so live, and what this CPU found isn't
        // reused while it is in the kernel.
        let held = unsafe { hold(ntfn) };
        // Unless another CPU unbound them before the lock was taken.
        // SAFETY: as above, and locked; one field.
        if unsafe { (*ntfn).bound } == tcb {
            return Some(Bound { ntfn, _held: held });
        }
    }
}

/// Bind `ntfn` and `tcb` to each other. Returns false, with nothing done, if
/// either is bound already.
///
/// # Safety
/// `ntfn` must be a live notification and `tcb` a live TCB. This CPU must have the lock on
/// capabilities (`slots::Writer`) and no other.
pub unsafe fn bind(ntfn: *mut Notification, tcb: *mut Tcb) -> bool {
    // SAFETY: per the caller's guarantee.
    if !unsafe { link(ntfn, tcb) } {
        return false;
    }

    // The thread may have begun to receive on another CPU just before, without looking
    // for signals here. From now on it does, but there may be one already.
    cpu::wait_for_others();
    // SAFETY: as above.
    let _held = unsafe { hold(ntfn) };
    // SAFETY: live and locked.
    if let State::Active { bits } = unsafe { state(ntfn) } {
        // SAFETY: as above, and nobody waits while signals are pending.
        unsafe { offer(ntfn, bits) };
    }
    true
}

/// Have `ntfn` and `tcb` name each other (`bind`), unless either is bound.
///
/// # Safety
/// `ntfn` must be a live notification and `tcb` a live TCB.
unsafe fn link(ntfn: *mut Notification, tcb: *mut Tcb) -> bool {
    // SAFETY: per the caller's guarantee.
    let _held = unsafe { hold(ntfn) };
    // SAFETY: `tcb` is live; one field.
    let of_thread = unsafe { &(*tcb).bound_notification };
    // SAFETY: `ntfn` is live and locked; one field.
    let is_bound = unsafe { !(*ntfn).bound.is_null() };
    if is_bound || !of_thread.load(Ordering::Relaxed).is_null() {
        return false;
    }

    of_thread.store(ntfn, Ordering::Relaxed);
    // SAFETY: as above.
    unsafe { (*ntfn).bound = tcb };
    true
}

/// Have `tcb` and the notification bound to it, if any, let go of each other.
///
/// # Safety
/// `tcb` must be a live TCB.
pub unsafe fn unbind(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee.
    if let Some(bound) = unsafe { hold_bound(tcb) } {
        // SAFETY: both are live, and the lock is held; one field each.
        unsafe {
            (*bound.ntfn).bound = ptr::null_mut();
            (*tcb)
                .bound_notification
                .store(ptr::null_mut(), Ordering::Relaxed);
        }
    }
}

/// Stop `tcb` waiting on `ntfn`, as when it is suspended or deleted, and leave it
/// inactive. Returns false, with nothing done, if it doesn't wait there any more.
///
/// # Safety
/// `tcb` must be a live TCB that was found blocked on `ntfn`, and `ntfn` a live
/// notification.
pub unsafe fn cancel(tcb: *mut Tcb, ntfn: *mut Notification) -> bool {
    // SAFETY: `ntfn` is live (caller's guarantee).
    let _held = unsafe { hold(ntfn) };
    // SAFETY: `tcb` is live; one field.
    let activity = unsafe { &(*tcb).activity };
    if activity.get() != (ThreadState::BlockedOnNotification, ntfn as usize) {
        return false;
    }

    // SAFETY: a thread blocked on a notification is in its queue.
    unsafe { dequeue(ntfn, tcb) };
    activity.set(ThreadState::Inactive, 0);
    true
}

/// One step of deleting the last capability to `ntfn` (`slots::close`):
/// the first waiter's `Wait` is restarted, so it runs again, finds the
/// capability gone and fails. From the first step on nobody can begin to wait.
/// Returns whether threads still wait.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn wake_first(ntfn: *mut Notification) -> bool {
    // SAFETY: per the caller's guarantee.
    let _held = unsafe { hold(ntfn) };
    // SAFETY: live and locked; one field.
    unsafe { (*ntfn).is_dead = true };
    // SAFETY: as above.
    let State::Waiting { head, .. } = (unsafe { state(ntfn) }) else {
        return false;
    };

    // SAFETY: `head` is in the queue of `ntfn`, which is locked.
    unsafe { dequeue(ntfn, head) };
    // SAFETY: a queued thread is live, and blocked, so nothing refers to its
    // registers.
    unsafe { thread::start_over(head) };
    // SAFETY: live and, dequeued, on no queue.
    unsafe { sched::make_runnable(head) };

    // SAFETY: `ntfn` is live and locked.
    matches!(unsafe { state(ntfn) }, State::Waiting { .. })
}

/// The last capability to `ntfn` is gone, and nothing waits on it
/// (`wake_first`): a bound thread is unbound.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn finalise(ntfn: *mut Notification) {
    let bound = {
        // SAFETY: per the caller's guarantee.
        let _held = unsafe { hold(ntfn) };
        // SAFETY: live and locked.
        let state = unsafe { state(ntfn) };
        debug_assert!(!matches!(state, State::Waiting { .. }));
        // SAFETY: as above.
        unsafe { set_state(ntfn, State::Idle) };
        // SAFETY: as above; one field.
        unsafe { (*ntfn).bound }
    };

    if !bound.is_null() {
        // SAFETY: a bound thread is live.
        unsafe { unbind(bound) };
    }
}

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of notifications (`crate::audit`).

    use core::ptr;
    use core::sync::atomic::Ordering;

    use sap_abi::object;

    use super::{Notification, State, ThreadState, state};
    use crate::audit::ledger::{Identity, Ledger};
    use crate::thread::Tcb;

    /// The longest queue walked before calling it a cycle.
    const MAX_QUEUE: usize = 1 << 16;

    /// The thread bound to `ntfn`.
    ///
    /// # Safety
    /// `ntfn` must be a live notification.
    pub unsafe fn bound(ntfn: *mut Notification) -> *mut Tcb {
        // SAFETY: per the caller's guarantee.
        unsafe { (*ntfn).bound }
    }

    /// Check `ntfn`: its bound thread live and bound to it, and its waiters
    /// live threads, each blocked on it and linked both ways, ending at the
    /// tail. Counts each waiter's queues.
    ///
    /// # Safety
    /// `ntfn` must be a live notification.
    pub unsafe fn notification(ntfn: *mut Notification, ledger: &mut Ledger) {
        // SAFETY: per the caller's guarantee, and nothing else runs.
        let (state, bound) = unsafe { (state(ntfn), bound(ntfn)) };
        let at = "audit: notification";

        if !bound.is_null() {
            let live = ledger
                .live(Identity::at(bound as usize, object::TCB))
                .is_some();
            assert!(
                live,
                "{at} {ntfn:p} is bound to {bound:p}, which isn't a live thread"
            );
            // SAFETY: a live thread.
            let back = unsafe { (*bound).bound_notification.load(Ordering::Relaxed) };
            assert!(
                back == ntfn,
                "{at} {ntfn:p}'s bound thread isn't bound to it"
            );
        }

        let State::Waiting { head, tail } = state else {
            return;
        };
        assert!(!head.is_null(), "{at} {ntfn:p} is waited on by nobody");

        let mut previous = ptr::null_mut();
        let mut thread = head;
        let mut length = 0;
        while !thread.is_null() {
            let Some(index) = ledger.live(Identity::at(thread as usize, object::TCB)) else {
                panic!("{at} {ntfn:p} queues {thread:p}, which isn't a live thread");
            };
            ledger.entries()[index].waits += 1;

            // SAFETY: a live thread (checked above); fields read by value.
            let ((t_state, blocked_on), prev, next) = unsafe {
                (
                    (*thread).activity.get(),
                    (*thread).ipc_prev,
                    (*thread).ipc_next,
                )
            };
            let waiting = t_state == ThreadState::BlockedOnNotification;
            assert!(
                waiting,
                "{at} {ntfn:p} queues {thread:p}, which isn't waiting"
            );
            assert!(
                blocked_on == ntfn as usize,
                "{at} {ntfn:p} queues {thread:p}, blocked elsewhere"
            );
            assert!(
                prev == previous,
                "{at} {ntfn:p}: {thread:p} doesn't link back"
            );

            length += 1;
            assert!(
                length <= MAX_QUEUE,
                "{at} {ntfn:p}'s queue is a cycle or too long"
            );
            previous = thread;
            thread = next;
        }
        assert!(tail == previous, "{at} {ntfn:p}'s tail is wrong");
    }
}

/// Put `tcb` last in `ntfn`'s waiter queue.
///
/// # Safety
/// `ntfn` must be a live notification with no signals pending, whose lock is
/// held, and `tcb` a live TCB on no queue; the threads in the queue are live.
unsafe fn enqueue(ntfn: *mut Notification, tcb: *mut Tcb) {
    // SAFETY: `tcb` is live (caller's guarantee); one field.
    unsafe { (*tcb).ipc_next = ptr::null_mut() };

    // SAFETY: `ntfn` is live and locked.
    let state = match unsafe { state(ntfn) } {
        State::Waiting { head, tail } => {
            // SAFETY: `tcb` and the queued `tail` are live; one field each.
            unsafe {
                (*tcb).ipc_prev = tail;
                (*tail).ipc_next = tcb;
            }
            State::Waiting { head, tail: tcb }
        }

        _ => {
            // SAFETY: `tcb` is live; one field.
            unsafe { (*tcb).ipc_prev = ptr::null_mut() };
            State::Waiting {
                head: tcb,
                tail: tcb,
            }
        }
    };
    // SAFETY: `ntfn` is live and locked.
    unsafe { set_state(ntfn, state) };
}

/// Take `tcb` out of `ntfn`'s waiter queue.
///
/// # Safety
/// `ntfn` must be a live notification whose lock is held, and `tcb` in its
/// queue; the threads in the queue are live.
unsafe fn dequeue(ntfn: *mut Notification, tcb: *mut Tcb) {
    // SAFETY: `ntfn` is live and locked (caller's guarantee).
    let State::Waiting { mut head, mut tail } = (unsafe { state(ntfn) }) else {
        unreachable!("dequeue from a notification nobody waits on");
    };
    // SAFETY: `tcb` is live; two fields, read by value.
    let (prev, next) = unsafe { ((*tcb).ipc_prev, (*tcb).ipc_next) };

    if prev.is_null() {
        head = next;
    } else {
        // SAFETY: a queued neighbour is live; one field.
        unsafe { (*prev).ipc_next = next };
    }
    if next.is_null() {
        tail = prev;
    } else {
        // SAFETY: as above.
        unsafe { (*next).ipc_prev = prev };
    }

    // SAFETY: `tcb` is live; two fields.
    unsafe {
        (*tcb).ipc_next = ptr::null_mut();
        (*tcb).ipc_prev = ptr::null_mut();
    }

    let state = match head.is_null() {
        true => State::Idle,
        false => State::Waiting { head, tail },
    };
    // SAFETY: `ntfn` is live and locked.
    unsafe { set_state(ntfn, state) };
}
