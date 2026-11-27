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
    // SAFETY: per the caller's guarantee; queued and bound TCBs are live.
    unsafe {
        let n = &mut *ntfn;
        let pending = match n.state {
            State::Idle => badge,
            State::Active { bits } => bits | badge,
            State::Waiting { head, .. } => {
                dequeue(n, head);
                (*head).context.set_result(BITS, badge);
                (*head).context.set_result(ERROR, sap_abi::error::OK);
                sched::make_runnable(head);
                return;
            }
        };

        // A bound thread waiting in RECV on an endpoint takes the signal.
        if !n.bound.is_null() && (*n.bound).state == ThreadState::BlockedOnReceive {
            n.state = State::Idle;
            crate::endpoint::wake_bound(n.bound, pending);
        } else {
            n.state = State::Active { bits: pending };
        }
    }
}

/// Take the pending bits for `tcb`'s `Wait`. Returns them if a signal is
/// pending; otherwise blocks `tcb` on the notification and returns None,
/// and the bits arrive in its registers when it is woken.
///
/// # Safety
/// Both must be live.
pub unsafe fn wait(ntfn: *mut Notification, tcb: *mut Tcb) -> Option<usize> {
    // SAFETY: per the caller's guarantee.
    unsafe {
        if let Some(bits) = poll(ntfn) {
            return Some(bits);
        }

        sched::block(tcb, ThreadState::BlockedOnNotification, ntfn as usize);
        enqueue(&mut *ntfn, tcb);
        None
    }
}

/// Take the pending bits without blocking: None if no signal is pending.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn poll(ntfn: *mut Notification) -> Option<usize> {
    // SAFETY: per the caller's guarantee.
    unsafe {
        let n = &mut *ntfn;
        let State::Active { bits } = n.state else {
            return None;
        };
        n.state = State::Idle;
        Some(bits)
    }
}

/// Take `tcb` off the waiter queue of the notification it is blocked on.
///
/// # Safety
/// `tcb` must be live and blocked on a live notification.
pub unsafe fn cancel(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        let n = &mut *((*tcb).blocked_on as *mut Notification);
        dequeue(n, tcb);
    }
}

/// One step of deleting the last capability to `ntfn` (`cspace::close`):
/// the first waiter's `Wait` is restarted, so it runs again, finds the
/// capability gone and fails. Returns whether threads still wait.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn wake_first(ntfn: *mut Notification) -> bool {
    // SAFETY: per the caller's guarantee; queued TCBs are live.
    unsafe {
        let n = &mut *ntfn;
        let State::Waiting { head, .. } = n.state else {
            return false;
        };

        dequeue(n, head);
        (*head).context.restart_syscall();
        sched::make_runnable(head);
        matches!(n.state, State::Waiting { .. })
    }
}

/// The last capability to `ntfn` is gone, and nothing waits on it
/// (`wake_first`): a bound thread is unbound.
///
/// # Safety
/// `ntfn` must be a live notification.
pub unsafe fn finalise(ntfn: *mut Notification) {
    // SAFETY: per the caller's guarantee; a bound TCB is live.
    unsafe {
        let n = &mut *ntfn;
        debug_assert!(!matches!(n.state, State::Waiting { .. }));
        n.state = State::Idle;

        if !n.bound.is_null() {
            (*n.bound).bound_notification = ptr::null_mut();
            n.bound = ptr::null_mut();
        }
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
        // SAFETY: per the caller's guarantee.
        let n = unsafe { &*ntfn };
        let at = "audit: notification";

        if !n.bound.is_null() {
            let bound = n.bound;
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

        let State::Waiting { head, tail } = n.state else {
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

            // SAFETY: a live thread.
            let t = unsafe { &*thread };
            let waiting = t.state == ThreadState::BlockedOnNotification;
            assert!(
                waiting,
                "{at} {ntfn:p} queues {thread:p}, which isn't waiting"
            );
            assert!(
                t.blocked_on == ntfn as usize,
                "{at} {ntfn:p} queues {thread:p}, blocked elsewhere"
            );
            assert!(
                t.ipc_prev == previous,
                "{at} {ntfn:p}: {thread:p} doesn't link back"
            );

            length += 1;
            assert!(
                length <= MAX_QUEUE,
                "{at} {ntfn:p}'s queue is a cycle or too long"
            );
            previous = thread;
            thread = t.ipc_next;
        }
        assert!(tail == previous, "{at} {ntfn:p}'s tail is wrong");
    }
}

/// Put `tcb` last in `n`'s waiter queue (`n` has no pending signals).
///
/// # Safety
/// `tcb` must be live and on no queue; queued TCBs are live.
unsafe fn enqueue(n: &mut Notification, tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        (*tcb).ipc_next = ptr::null_mut();
        n.state = match n.state {
            State::Waiting { head, tail } => {
                (*tcb).ipc_prev = tail;
                (*tail).ipc_next = tcb;
                State::Waiting { head, tail: tcb }
            }

            _ => {
                (*tcb).ipc_prev = ptr::null_mut();
                State::Waiting {
                    head: tcb,
                    tail: tcb,
                }
            }
        };
    }
}

/// Take `tcb` out of `n`'s waiter queue.
///
/// # Safety
/// `tcb` must be in `n`'s queue; queued TCBs are live.
unsafe fn dequeue(n: &mut Notification, tcb: *mut Tcb) {
    let State::Waiting { mut head, mut tail } = n.state else {
        unreachable!("dequeue from a notification nobody waits on");
    };
    // SAFETY: tcb is in n's queue (caller's guarantee); neighbours are live.
    unsafe {
        let t = &mut *tcb;
        match t.ipc_prev.is_null() {
            true => head = t.ipc_next,
            false => (*t.ipc_prev).ipc_next = t.ipc_next,
        }
        match t.ipc_next.is_null() {
            true => tail = t.ipc_prev,
            false => (*t.ipc_next).ipc_prev = t.ipc_prev,
        }
        t.ipc_next = ptr::null_mut();
        t.ipc_prev = ptr::null_mut();
        t.blocked_on = 0;
    }

    n.state = match head.is_null() {
        true => State::Idle,
        false => State::Waiting { head, tail },
    };
}
