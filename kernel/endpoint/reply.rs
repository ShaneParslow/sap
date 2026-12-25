//! Reply objects: how a CALL gets answered.
//!
//! A receiver lends a reply object to RECV; when the message it receives is
//! a CALL, the caller is linked to the object and blocks until someone
//! replies through it. Because the right to reply lives in an object rather
//! than in the server's thread, one thread can hold several pending
//! replies, and (later) a caller's scheduling context can follow the reply
//! object back.
//!
//! So a reply object is in one of three states: free, lent to a receiver
//! that waits, or linked to a caller that waits. Lent, the object and the
//! receiver's TCB (`ipc_reply`) point at each other; linked, the object and
//! the caller's TCB (`blocked_on`) do. The functions here keep both ends of
//! those links; `send` and `recv` (`super`) decide when.

use core::ptr;

use sap_abi::error;
use sap_abi::message::MessageInfo;
use sap_abi::syscall::register::ipc::INFO;

use super::transfer::{set_error, transfer};
use crate::sched;
use crate::thread::{Tcb, ThreadState};

/// log2 of a reply object's size in memory.
pub const REPLY_BITS: usize = 5;

/// A reply object, a kernel object holding one caller's wait for an answer.
#[repr(C)]
pub struct Reply {
    /// The caller waiting for an answer through this object, or null.
    pub(super) caller: *mut Tcb,
    /// Whether the answer may carry capabilities: the caller's capability
    /// had GRANT_REPLY.
    pub(super) grant: bool,
    /// The receiver this object is lent to while it waits in RECV, or null.
    pub(super) receiver: *mut Tcb,
}

const _: () = assert!(core::mem::size_of::<Reply>() <= 1 << REPLY_BITS);

/// Whether `reply` is lent to a receiver or holds a waiting caller. Lending
/// it again would strand that caller, or, if another receiver waits with
/// it, the caller of whichever message reaches that receiver second.
///
/// # Safety
/// `reply` must be a live reply object.
pub(super) unsafe fn in_use(reply: *mut Reply) -> bool {
    // SAFETY: per the caller's guarantee; two fields, read by value.
    let (caller, receiver) = unsafe { ((*reply).caller, (*reply).receiver) };
    !caller.is_null() || !receiver.is_null()
}

/// Lend `reply` to `receiver`, about to wait for a message.
///
/// # Safety
/// `reply` must be a live reply object not in use, and `receiver` a live
/// TCB holding none.
pub(super) unsafe fn lend(reply: *mut Reply, receiver: *mut Tcb) {
    // SAFETY: both are live (caller's guarantee); one field each.
    unsafe {
        (*reply).receiver = receiver;
        (*receiver).ipc_reply = reply;
    }
}

/// Take back the reply object `receiver` was lent, as it stops waiting.
/// Returns it, or null if there was none.
///
/// # Safety
/// `receiver` must be a live TCB.
pub(super) unsafe fn take_back(receiver: *mut Tcb) -> *mut Reply {
    // SAFETY: per the caller's guarantee; one field.
    let reply = unsafe { ptr::replace(&raw mut (*receiver).ipc_reply, ptr::null_mut()) };
    if !reply.is_null() {
        // SAFETY: a lent reply object is live; one field.
        unsafe { (*reply).receiver = ptr::null_mut() };
    }
    reply
}

/// Make `reply` the way to answer `caller`, whose CALL was just delivered;
/// `grant` is whether the answer may carry capabilities. The caller's own
/// end of the link, that it is blocked on `reply`, is for `super` to set.
///
/// # Safety
/// `reply` must be a live reply object not in use, and `caller` a live TCB
/// that is blocked on `reply` before anything else runs.
pub(super) unsafe fn link_caller(reply: *mut Reply, caller: *mut Tcb, grant: bool) {
    // SAFETY: `reply` is live (caller's guarantee); two fields.
    unsafe {
        (*reply).caller = caller;
        (*reply).grant = grant;
    }
}

/// Answer the caller waiting on `reply` with the replier's message, and wake
/// it: the REPLY system call and the first half of REPLY_RECV. An answer to
/// a fault resumes the faulting thread or not, as its label says
/// (`crate::fault`). Nothing happens if no caller waits.
///
/// # Safety
/// `reply` must be a live reply object and `replier` a live TCB, with no
/// reference to its registers live.
pub unsafe fn answer(reply: *mut Reply, replier: *mut Tcb) {
    // SAFETY: `reply` is live (caller's guarantee); one field.
    let caller = unsafe { ptr::replace(&raw mut (*reply).caller, ptr::null_mut()) };
    if caller.is_null() {
        return;
    }

    // The caller waits for the reply, so it isn't the replier.
    // SAFETY: a reply object's caller is live; one field.
    unsafe { (*caller).blocked_on = 0 };
    // SAFETY: as above.
    let faulted = unsafe { (*caller).fault.is_some() };
    if faulted {
        // SAFETY: `replier` is live, its registers referred to by nothing
        // else; one read.
        let label = MessageInfo::from_register(unsafe { (*replier).context.arg(INFO) }).label();
        // SAFETY: the caller is live, waiting for its fault's reply, and on
        // no queue.
        unsafe { crate::fault::answered(caller, label) };
        return;
    }

    // SAFETY: `reply` is live; one field.
    let grant = unsafe { (*reply).grant };
    // SAFETY: distinct live TCBs; nothing refers to their registers.
    unsafe { transfer(replier, caller, 0, grant) };
    // SAFETY: the caller is live and on no queue.
    unsafe { sched::make_runnable(caller) };
}

/// Stop `tcb` waiting for an answer, as when it is suspended or deleted:
/// unlink it from its reply object, so a later REPLY finds nobody.
///
/// # Safety
/// `tcb` must be live and blocked on reply.
pub unsafe fn cancel(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee; one field.
    let reply = unsafe { (*tcb).blocked_on } as *mut Reply;
    // SAFETY: the reply object a caller waits on is live; one field.
    unsafe { (*reply).caller = ptr::null_mut() };
    // SAFETY: `tcb` is live; one field.
    unsafe { (*tcb).blocked_on = 0 };
}

/// Unlink `reply` from every thread before its memory can be reused, when
/// the last capability to it is deleted: a caller waiting on it continues
/// with the error NO_REPLY (one that faulted stays stopped), and a receiver
/// it is lent to waits on without it.
///
/// # Safety
/// `reply` must be a live reply object.
pub unsafe fn finalise(reply: *mut Reply) {
    // SAFETY: per the caller's guarantee; one field.
    let caller = unsafe { ptr::replace(&raw mut (*reply).caller, ptr::null_mut()) };
    if !caller.is_null() {
        // A reply object's caller is live and blocked on it, so on no queue
        // and nothing refers to its registers.
        // SAFETY: as above; two fields.
        unsafe {
            (*caller).blocked_on = 0;
            (*caller).state = ThreadState::Inactive;
        }
        // SAFETY: as above; one field.
        let faulted = unsafe { (*caller).fault.take() };
        if !faulted {
            // SAFETY: as above.
            unsafe { set_error(caller, error::NO_REPLY) };
            // SAFETY: as above.
            unsafe { sched::make_runnable(caller) };
        }
    }

    // SAFETY: `reply` is live; one field.
    let receiver = unsafe { ptr::replace(&raw mut (*reply).receiver, ptr::null_mut()) };
    if !receiver.is_null() {
        // SAFETY: a lent reply object's receiver is live; one field.
        unsafe { (*receiver).ipc_reply = ptr::null_mut() };
    }
}
