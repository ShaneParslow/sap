//! The audit's checks of endpoint queues and reply objects
//! (`crate::audit`): every link leads to a live thread that points back.

use core::ptr;
use core::sync::atomic::Ordering;

use sap_abi::object;

use super::{Endpoint, Reply};
use crate::audit::ledger::{Identity, Ledger};
use crate::thread::{Tcb, ThreadState};

/// The longest queue walked before calling it a cycle.
const MAX_QUEUE: usize = 1 << 16;

/// The live thread at `tcb`, or a panic naming `what` points at it.
fn live_thread(ledger: &Ledger, tcb: *mut Tcb, what: &str) -> usize {
    let identity = Identity::at(tcb as usize, object::TCB);
    let found = ledger.live(identity);
    found.unwrap_or_else(|| panic!("audit: {what} points at {tcb:p}, which isn't a live thread"))
}

/// Check `ep`'s queue: live threads, all sending or all receiving, each
/// blocked on `ep` and linked both ways, ending at the tail. Counts each
/// thread's queues.
///
/// # Safety
/// `ep` must be a live endpoint.
pub unsafe fn queue(ep: *mut Endpoint, ledger: &mut Ledger) {
    // SAFETY: per the caller's guarantee; two fields, read by value.
    let (head, tail) = unsafe { ((*ep).head, (*ep).tail) };
    if head.is_null() {
        assert!(
            tail.is_null(),
            "audit: endpoint {ep:p} has a tail but no head"
        );
        return;
    }

    let mut previous = ptr::null_mut();
    let mut thread = head;
    let mut state = None;
    let mut length = 0;
    while !thread.is_null() {
        let at = "audit: endpoint";
        let index = live_thread(ledger, thread, "an endpoint queue");
        ledger.entries()[index].waits += 1;

        // SAFETY: a live thread (checked above); fields read by value.
        let ((t_state, blocked_on), prev, next) = unsafe {
            (
                (*thread).activity.get(),
                (*thread).ipc_prev,
                (*thread).ipc_next,
            )
        };
        let waiting = matches!(
            t_state,
            ThreadState::BlockedOnSend | ThreadState::BlockedOnReceive
        );
        assert!(
            waiting,
            "{at} {ep:p} queues {thread:p}, which isn't sending or receiving"
        );
        let first = *state.get_or_insert(t_state);
        assert!(
            t_state == first,
            "{at} {ep:p} queues senders and receivers together"
        );
        assert!(
            blocked_on == ep as usize,
            "{at} {ep:p} queues {thread:p}, blocked elsewhere"
        );
        assert!(
            prev == previous,
            "{at} {ep:p}: {thread:p} doesn't link back"
        );

        length += 1;
        assert!(
            length <= MAX_QUEUE,
            "{at} {ep:p}'s queue is a cycle or too long"
        );
        previous = thread;
        thread = next;
    }
    assert!(tail == previous, "audit: endpoint {ep:p}'s tail is wrong");
}

/// Check `reply`'s links: its caller waits for a reply through it, and
/// the receiver it is lent to waits to receive with it.
///
/// # Safety
/// `reply` must be a live reply object.
pub unsafe fn reply(reply: *mut Reply, ledger: &Ledger) {
    let at = "audit: reply object";
    // SAFETY: per the caller's guarantee; two fields, read by value.
    let (caller, receiver) = unsafe { ((*reply).caller, (*reply).receiver) };

    if !caller.is_null() {
        live_thread(ledger, caller, "a reply object's caller");
        // SAFETY: a live thread (checked above); one field.
        let (state, blocked_on) = unsafe { (*caller).activity.get() };
        let waiting = state == ThreadState::BlockedOnReply;
        assert!(waiting, "{at} {reply:p}'s caller isn't waiting for a reply");
        assert!(
            blocked_on == reply as usize,
            "{at} {reply:p}'s caller waits elsewhere"
        );
    }

    if !receiver.is_null() {
        live_thread(ledger, receiver, "a reply object's receiver");
        // SAFETY: as above.
        let (state, lent) = unsafe {
            let lent = (*receiver).ipc_reply.load(Ordering::Relaxed);
            ((*receiver).activity.state(), lent)
        };
        let receiving = state == ThreadState::BlockedOnReceive;
        assert!(
            receiving,
            "{at} {reply:p} is lent to a thread that isn't receiving"
        );
        assert!(lent == reply, "{at} {reply:p}'s receiver holds another");
    }
}

/// The thread waiting for an answer through `reply`.
///
/// # Safety
/// `reply` must be a live reply object.
pub unsafe fn caller(reply: *mut Reply) -> *mut Tcb {
    // SAFETY: per the caller's guarantee.
    unsafe { (*reply).caller }
}

/// The thread `reply` is lent to.
///
/// # Safety
/// `reply` must be a live reply object.
pub unsafe fn receiver(reply: *mut Reply) -> *mut Tcb {
    // SAFETY: per the caller's guarantee.
    unsafe { (*reply).receiver }
}
