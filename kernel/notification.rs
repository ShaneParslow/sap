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
//! The state is read and written as a whole `State` value through the raw
//! pointer, and no reference to a notification or a waiting thread is kept
//! across a call.

use core::ptr;

use crate::sched;
use crate::thread::{Tcb, ThreadState};

/// log2 of a notification's size in memory.
pub const NOTIFICATION_BITS: usize = 5;

// Result registers of WAIT, as `syscall::notification_call` sets them: a0
// the bits, a1 the error code.
const BITS: usize = 0;
const ERROR: usize = 1;

#[repr(C)]
pub struct Notification {
    state: State,
    /// The thread bound to this notification: a signal wakes it from RECV
    /// on any endpoint.
    pub bound: *mut Tcb,
}

/// Waiters and pending signals never coexist: a signal that finds a thread
/// waiting goes straight to it. `Idle` is zero, so a zeroed notification is
/// idle.
#[repr(usize)]
#[derive(Clone, Copy)]
enum State {
    Idle = 0,

    /// Threads blocked in `Wait`, first to last.
    Waiting {
        head: *mut Tcb,
        tail: *mut Tcb,
    },

    /// Signals nobody has taken: the OR of their badges, possibly 0.
    Active {
        bits: usize,
    },
}

const _: () = assert!(core::mem::size_of::<Notification>() <= 1 << NOTIFICATION_BITS);

/// Signal `ntfn` with `badge`: wake the first waiter with it, or add it to
/// the pending bits.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn signal(ntfn: *mut Notification, badge: usize) {
    // SAFETY: per the caller's guarantee; one field, read by value.
    let state = unsafe { (*ntfn).state };
    let pending = match state {
        State::Idle => badge,
        State::Active { bits } => bits | badge,

        State::Waiting { head, .. } => {
            // SAFETY: `head` is in the queue of the live `ntfn`.
            unsafe { dequeue(ntfn, head) };
            // A waiting thread is blocked, so nothing refers to its
            // registers.
            // SAFETY: a queued thread is live; two writes of its registers.
            unsafe {
                (*head).context.set_result(BITS, badge);
                (*head).context.set_result(ERROR, sap_abi::error::OK);
            }
            // SAFETY: live and, dequeued, on no queue.
            unsafe { sched::make_runnable(head) };
            return;
        }
    };

    // A bound thread waiting in RECV on an endpoint takes the signal.
    // SAFETY: `ntfn` is live; one field.
    let bound = unsafe { (*ntfn).bound };
    // SAFETY: a bound thread is live; one field.
    let receiving = !bound.is_null() && unsafe { (*bound).state } == ThreadState::BlockedOnReceive;
    if receiving {
        // SAFETY: `ntfn` is live; one field.
        unsafe { (*ntfn).state = State::Idle };
        // SAFETY: the bound thread is live and blocked on receive, so
        // nothing refers to its registers.
        unsafe { crate::endpoint::wake_bound(bound, pending) };
    } else {
        // SAFETY: `ntfn` is live; one field.
        unsafe { (*ntfn).state = State::Active { bits: pending } };
    }
}

/// Take the pending bits for `tcb`'s `Wait`. Returns them if a signal is
/// pending; otherwise blocks `tcb` on the notification and returns None,
/// and the bits arrive in its registers when it is woken.
///
/// # Safety
/// `ntfn` must be a live notification and `tcb` the live, running thread.
pub unsafe fn wait(ntfn: *mut Notification, tcb: *mut Tcb) -> Option<usize> {
    // SAFETY: `ntfn` is live (caller's guarantee).
    if let Some(bits) = unsafe { poll(ntfn) } {
        return Some(bits);
    }

    // SAFETY: `tcb` is the live, running thread.
    unsafe { sched::block(tcb, ThreadState::BlockedOnNotification, ntfn as usize) };
    // SAFETY: `ntfn` is live with no signal pending (polled above); `tcb`,
    // just blocked, is on no queue.
    unsafe { enqueue(ntfn, tcb) };
    None
}

/// Take the pending bits without blocking: None if no signal is pending.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn poll(ntfn: *mut Notification) -> Option<usize> {
    // SAFETY: per the caller's guarantee; one field, read by value.
    let State::Active { bits } = (unsafe { (*ntfn).state }) else {
        return None;
    };
    // SAFETY: as above; one field.
    unsafe { (*ntfn).state = State::Idle };
    Some(bits)
}

/// Take `tcb` off the waiter queue of the notification it is blocked on.
///
/// # Safety
/// `tcb` must be live and blocked on a live notification.
pub unsafe fn cancel(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee; one field.
    let ntfn = unsafe { (*tcb).blocked_on } as *mut Notification;
    // SAFETY: a thread blocked on a notification is in its queue.
    unsafe { dequeue(ntfn, tcb) };
}

/// One step of deleting the last capability to `ntfn` (`cspace::close`):
/// the first waiter's `Wait` is restarted, so it runs again, finds the
/// capability gone and fails. Returns whether threads still wait.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn wake_first(ntfn: *mut Notification) -> bool {
    // SAFETY: per the caller's guarantee; one field, read by value.
    let State::Waiting { head, .. } = (unsafe { (*ntfn).state }) else {
        return false;
    };

    // SAFETY: `head` is in the queue of the live `ntfn`.
    unsafe { dequeue(ntfn, head) };
    // A waiting thread is blocked, so nothing refers to its registers.
    // SAFETY: a queued thread is live; one write of its registers.
    unsafe { (*head).context.restart_syscall() };
    // SAFETY: live and, dequeued, on no queue.
    unsafe { sched::make_runnable(head) };

    // SAFETY: `ntfn` is live; one field.
    matches!(unsafe { (*ntfn).state }, State::Waiting { .. })
}

/// The last capability to `ntfn` is gone, and nothing waits on it
/// (`wake_first`): a bound thread is unbound.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn finalise(ntfn: *mut Notification) {
    // SAFETY: per the caller's guarantee; one field.
    let state = unsafe { (*ntfn).state };
    debug_assert!(!matches!(state, State::Waiting { .. }));
    // SAFETY: as above.
    unsafe { (*ntfn).state = State::Idle };

    // SAFETY: as above.
    let bound = unsafe { (*ntfn).bound };
    if !bound.is_null() {
        // SAFETY: a bound thread is live; one field.
        unsafe { (*bound).bound_notification = ptr::null_mut() };
        // SAFETY: `ntfn` is live; one field.
        unsafe { (*ntfn).bound = ptr::null_mut() };
    }
}

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of notifications (`crate::audit`).

    use core::ptr;

    use sap_abi::object;

    use super::{Notification, State, ThreadState};
    use crate::audit::ledger::{Identity, Ledger};

    /// The longest queue walked before calling it a cycle.
    const MAX_QUEUE: usize = 1 << 16;

    /// Check `ntfn`: its bound thread live and bound to it, and its waiters
    /// live threads, each blocked on it and linked both ways, ending at the
    /// tail. Counts each waiter's queues.
    ///
    /// # Safety
    /// `ntfn` must be a live notification.
    pub unsafe fn notification(ntfn: *mut Notification, ledger: &mut Ledger) {
        // SAFETY: per the caller's guarantee; two fields, read by value.
        let (state, bound) = unsafe { ((*ntfn).state, (*ntfn).bound) };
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
            let back = unsafe { (*bound).bound_notification };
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
            let (t_state, blocked_on, prev, next) = unsafe {
                (
                    (*thread).state,
                    (*thread).blocked_on,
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
/// `ntfn` must be a live notification with no signals pending, and `tcb` a
/// live TCB on no queue; the threads in the queue are live.
unsafe fn enqueue(ntfn: *mut Notification, tcb: *mut Tcb) {
    // SAFETY: `tcb` is live (caller's guarantee); one field.
    unsafe { (*tcb).ipc_next = ptr::null_mut() };

    // SAFETY: `ntfn` is live; one field, read by value.
    let state = unsafe { (*ntfn).state };
    let state = match state {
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
    // SAFETY: `ntfn` is live; one field.
    unsafe { (*ntfn).state = state };
}

/// Take `tcb` out of `ntfn`'s waiter queue.
///
/// # Safety
/// `ntfn` must be a live notification and `tcb` in its queue; the threads
/// in the queue are live.
unsafe fn dequeue(ntfn: *mut Notification, tcb: *mut Tcb) {
    // SAFETY: `ntfn` is live (caller's guarantee); one field, by value.
    let State::Waiting { mut head, mut tail } = (unsafe { (*ntfn).state }) else {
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

    // SAFETY: `tcb` is live; three fields.
    unsafe {
        (*tcb).ipc_next = ptr::null_mut();
        (*tcb).ipc_prev = ptr::null_mut();
        (*tcb).blocked_on = 0;
    }

    let state = match head.is_null() {
        true => State::Idle,
        false => State::Waiting { head, tail },
    };
    // SAFETY: `ntfn` is live; one field.
    unsafe { (*ntfn).state = state };
}
