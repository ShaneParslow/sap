//! An endpoint's queue of waiting threads: a doubly linked list through
//! the threads' own TCBs (`ipc_prev`, `ipc_next`), so waiting needs no
//! memory of the kernel's. The endpoint holds the first and last; the first
//! one's state says whether the queue is of senders or receivers.
//!
//! All of it is protected by the endpoint's lock, which the callers hold.

use core::ptr;

use super::Endpoint;
use crate::thread::{Tcb, ThreadState};

/// The first thread waiting on `ep` if it is in `state` (waiting to send,
/// or to receive), else null.
///
/// # Safety
/// `ep` must be a live endpoint.
pub(super) unsafe fn first_in(ep: *mut Endpoint, state: ThreadState) -> *mut Tcb {
    // SAFETY: per the caller's guarantee; one field.
    let head = unsafe { (*ep).head };
    // SAFETY: a queued thread is live; one field.
    let matches = !head.is_null() && unsafe { (*head).activity.state() } == state;
    if matches { head } else { ptr::null_mut() }
}

/// Put `tcb` last in `ep`'s queue.
///
/// # Safety
/// `ep` must be a live endpoint and `tcb` a live TCB on no queue; the
/// threads in the queue are live.
pub(super) unsafe fn enqueue(ep: *mut Endpoint, tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee; one field.
    let tail = unsafe { (*ep).tail };
    // SAFETY: `tcb` is live; two fields.
    unsafe {
        (*tcb).ipc_prev = tail;
        (*tcb).ipc_next = ptr::null_mut();
    }

    if tail.is_null() {
        // SAFETY: `ep` is live; one field.
        unsafe { (*ep).head = tcb };
    } else {
        // SAFETY: a queued thread is live; one field.
        unsafe { (*tail).ipc_next = tcb };
    }
    // SAFETY: as above.
    unsafe { (*ep).tail = tcb };
}

/// Take `tcb` out of `ep`'s queue.
///
/// # Safety
/// `ep` must be a live endpoint and `tcb` in its queue; the threads in the
/// queue are live.
pub(super) unsafe fn dequeue(ep: *mut Endpoint, tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee; two fields.
    let (prev, next) = unsafe { ((*tcb).ipc_prev, (*tcb).ipc_next) };

    if prev.is_null() {
        // SAFETY: `ep` is live; one field.
        unsafe { (*ep).head = next };
    } else {
        // SAFETY: a queued neighbour is live; one field.
        unsafe { (*prev).ipc_next = next };
    }
    if next.is_null() {
        // SAFETY: as above.
        unsafe { (*ep).tail = prev };
    } else {
        // SAFETY: as above.
        unsafe { (*next).ipc_prev = prev };
    }

    // SAFETY: `tcb` is live; two fields.
    unsafe {
        (*tcb).ipc_next = ptr::null_mut();
        (*tcb).ipc_prev = ptr::null_mut();
    }
}
