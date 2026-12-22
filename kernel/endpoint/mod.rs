//! Endpoints: synchronous IPC between threads, as in seL4's MCS
//! configuration. The IPC system calls (`crate::syscall`) and fault
//! delivery (`crate::fault`) come here with the endpoint and the running
//! thread already looked up.
//!
//! An endpoint is a rendezvous point with one queue (`queue`): it holds
//! blocked senders or blocked receivers, never both, since a sender that
//! finds a receiver (or the reverse) hands the message over at once. What
//! handing over moves is in `transfer`; how a CALL gets its answer, through
//! a reply object, is in `reply`.
//!
//! This file has the two sides of the rendezvous, `send` and `recv`, and
//! the ways a waiting thread stops waiting: a signal on its bound
//! notification, being suspended or deleted, or the endpoint going away.

mod queue;
pub mod reply;
mod transfer;

#[cfg(feature = "audit")]
pub(crate) mod audit;

pub use reply::{REPLY_BITS, Reply};
pub use transfer::set_error;

use sap_abi::error;
use sap_abi::message::MessageInfo;
use sap_abi::syscall::recv_source;

use crate::sched;
use crate::thread::{Tcb, ThreadState};
use queue::{dequeue, enqueue, first_in};
use transfer::{received, transfer};

/// log2 of an endpoint's size in memory.
pub const ENDPOINT_BITS: usize = 4;

/// An endpoint, a kernel object threads meet at to pass messages. It
/// stores no messages: a thread whose partner hasn't come waits in the
/// queue, its message still in its own registers and IPC buffer.
#[repr(C)]
pub struct Endpoint {
    /// The first waiting thread, or null; its state says whether the queue
    /// is of senders or receivers.
    head: *mut Tcb,
    /// The last waiting thread, or null.
    tail: *mut Tcb,
}

const _: () = assert!(core::mem::size_of::<Endpoint>() <= 1 << ENDPOINT_BITS);

/// What the sender's endpoint capability allows beyond sending.
#[derive(Clone, Copy)]
pub struct Rights {
    /// The message may carry capabilities.
    pub grant: bool,
    /// The reply to this call may carry capabilities.
    pub grant_reply: bool,
}

/// Send the running thread's message to `ep`: the SEND, NB_SEND and CALL
/// system calls, and a fault's message to its handler. A receiver already
/// waiting gets it at once; otherwise `sender` waits in the queue if this
/// is a `call` or `blocking`, and drops the message if not. After a `call`
/// the sender waits on for the answer.
///
/// `badge` and `rights` are those of the endpoint capability it sent on;
/// the receiver is told the badge.
///
/// # Safety
/// `ep` must be a live endpoint, and `sender` the live, running thread with
/// no reference to its registers live.
pub unsafe fn send(
    ep: *mut Endpoint,
    sender: *mut Tcb,
    badge: usize,
    rights: Rights,
    call: bool,
    blocking: bool,
) {
    // SAFETY: `ep` is live (caller's guarantee).
    let receiver = unsafe { first_in(ep, ThreadState::BlockedOnReceive) };

    if !receiver.is_null() {
        // Hand the message over; the receiver's lent reply object comes
        // back for the call. The receiver is blocked, so it isn't `sender`.
        // SAFETY: `receiver` is in `ep`'s queue.
        unsafe { dequeue(ep, receiver) };
        // SAFETY: a queued thread is live.
        let reply = unsafe { reply::take_back(receiver) };

        // SAFETY: distinct live TCBs; nothing refers to their registers.
        unsafe { transfer(sender, receiver, badge, rights.grant) };
        // SAFETY: `receiver` is live and, dequeued, on no queue.
        unsafe { sched::make_runnable(receiver) };
        // SAFETY: `sender` is the running thread; `reply` null or live.
        unsafe { after_delivery(sender, call, rights.grant_reply, reply, true) };
    } else if blocking || call {
        // Wait in the queue with what the message needs.
        // SAFETY: `sender` is live (caller's guarantee); four fields.
        unsafe {
            (*sender).ipc_badge = badge;
            (*sender).ipc_call = call;
            (*sender).ipc_grant = rights.grant;
            (*sender).ipc_grant_reply = rights.grant_reply;
        }
        // SAFETY: `sender` is the live, running thread.
        unsafe { sched::block(sender, ThreadState::BlockedOnSend, ep as usize) };
        // SAFETY: `ep` is live; `sender`, just blocked, is on no queue.
        unsafe { enqueue(ep, sender) };
    } else {
        // NB_SEND with nobody waiting: the message is dropped, as in seL4.
        // SAFETY: `sender` is live, its registers referred to by nothing
        // else.
        unsafe { set_error(sender, error::OK) };
    }
}

/// Receive a message from `ep` for the running thread: the RECV and NB_RECV
/// system calls, and the second half of REPLY_RECV. A signal pending on the
/// thread's bound notification comes first, then the message of a sender
/// already waiting; otherwise `receiver` waits in the queue, or, not
/// `blocking`, continues with nothing.
///
/// `reply` is the reply object it lends for the message to be answered
/// through if it is a CALL, or null.
///
/// # Safety
/// `ep` must be a live endpoint, `receiver` the live, running thread with
/// no reference to its registers live, and `reply` null or a live reply
/// object.
pub unsafe fn recv(ep: *mut Endpoint, receiver: *mut Tcb, reply: *mut Reply, blocking: bool) {
    // Pending signals on the bound notification come first.
    // SAFETY: `receiver` is live (caller's guarantee); one field.
    let bound = unsafe { (*receiver).bound_notification };
    if !bound.is_null() {
        // SAFETY: a bound notification is live.
        if let Some(bits) = unsafe { crate::notification::poll(bound) } {
            // SAFETY: `receiver` is live and running, so on no queue.
            unsafe { deliver_signal(receiver, bits) };
            return;
        }
    }

    // SAFETY: `reply`, if not null, is live (caller's guarantee).
    if !reply.is_null() && unsafe { reply::in_use(reply) } {
        // SAFETY: `receiver` is live, its registers referred to by nothing
        // else.
        unsafe { set_error(receiver, error::ILLEGAL_OPERATION) };
        return;
    }

    // SAFETY: `ep` is live (caller's guarantee).
    let sender = unsafe { first_in(ep, ThreadState::BlockedOnSend) };
    if !sender.is_null() {
        // The sender is blocked, so it isn't `receiver`.
        // SAFETY: `sender` is in `ep`'s queue.
        unsafe { dequeue(ep, sender) };
        // SAFETY: a queued thread is live; four fields, read by value.
        let (badge, grant, call, grant_reply) = unsafe {
            (
                (*sender).ipc_badge,
                (*sender).ipc_grant,
                (*sender).ipc_call,
                (*sender).ipc_grant_reply,
            )
        };

        // SAFETY: distinct live TCBs; nothing refers to their registers.
        unsafe { transfer(sender, receiver, badge, grant) };
        // SAFETY: `sender` is live, blocked and, dequeued, on no queue;
        // `reply` null or live.
        unsafe { after_delivery(sender, call, grant_reply, reply, false) };
    } else if blocking {
        if !reply.is_null() {
            // SAFETY: both are live, and `reply` isn't in use (above).
            unsafe { reply::lend(reply, receiver) };
        }
        // SAFETY: `receiver` is the live, running thread.
        unsafe { sched::block(receiver, ThreadState::BlockedOnReceive, ep as usize) };
        // SAFETY: `ep` is live; `receiver`, just blocked, is on no queue.
        unsafe { enqueue(ep, receiver) };
    } else {
        // SAFETY: `receiver` is live, its registers referred to by nothing
        // else.
        unsafe { received(receiver, 0, MessageInfo(0), recv_source::NOTHING) };
    }
}

/// Complete `receiver`'s receive with a signal instead of a message: `bits`
/// from its bound notification arrive where a message's badge would.
///
/// # Safety
/// `receiver` must be a live TCB, not queued anywhere, with no reference to
/// its registers live.
pub unsafe fn deliver_signal(receiver: *mut Tcb, bits: usize) {
    // SAFETY: per the caller's guarantee.
    unsafe { received(receiver, bits, MessageInfo(0), recv_source::NOTIFICATION) };
}

/// Decide what `sender` does once its message is delivered. After a `call`
/// it waits on `reply` for the answer; if the receiver lent no reply object
/// it can't be answered, so it continues with the error NO_REPLY. After a
/// plain send it continues. A faulting thread nobody can answer stays
/// stopped.
///
/// `grant_reply` is whether the answer may carry capabilities.
///
/// # Safety
/// `sender` must be a live TCB, with no reference to its registers live,
/// and the running thread if `sender_was_running` (otherwise blocked and on
/// no queue); `reply` null or a live reply object.
unsafe fn after_delivery(
    sender: *mut Tcb,
    call: bool,
    grant_reply: bool,
    reply: *mut Reply,
    sender_was_running: bool,
) {
    if call && !reply.is_null() {
        // SAFETY: both are live (caller's guarantee), and `sender` waits on
        // `reply` from here on.
        unsafe { reply::link_caller(reply, sender, grant_reply) };
        if sender_was_running {
            // SAFETY: `sender` is the live, running thread.
            unsafe { sched::block(sender, ThreadState::BlockedOnReply, reply as usize) };
        } else {
            // SAFETY: `sender` is live and on no queue; two fields.
            unsafe {
                (*sender).state = ThreadState::BlockedOnReply;
                (*sender).blocked_on = reply as usize;
            }
        }
        return;
    }

    // SAFETY: `sender` is live; one field.
    let faulted = unsafe { (*sender).fault.take() };
    if faulted {
        // A fault the handler can't answer: the thread stays stopped.
        if sender_was_running {
            // SAFETY: `sender` is the live, running thread.
            unsafe { sched::make_inactive(sender) };
        } else {
            // SAFETY: `sender` is live and on no queue; one field.
            unsafe { (*sender).state = ThreadState::Inactive };
        }
        return;
    }

    let code = if call { error::NO_REPLY } else { error::OK };
    // SAFETY: `sender` is live, its registers referred to by nothing else.
    unsafe { set_error(sender, code) };
    if !sender_was_running {
        // SAFETY: `sender` is live and on no queue.
        unsafe { sched::make_runnable(sender) };
    }
}

/// Wake a thread waiting to receive because its bound notification was
/// signalled (`crate::notification`): it leaves the endpoint's queue, and
/// its receive completes with the signal's `bits`.
///
/// # Safety
/// `receiver` must be live and blocked on receive, with no reference to its
/// registers live.
pub unsafe fn wake_bound(receiver: *mut Tcb, bits: usize) {
    // SAFETY: `receiver` is live and blocked on receive (caller's
    // guarantee).
    unsafe { cancel(receiver) };
    // SAFETY: as above; one field.
    unsafe { (*receiver).state = ThreadState::Inactive };
    // SAFETY: live, now on no queue, its registers referred to by nothing
    // else.
    unsafe { deliver_signal(receiver, bits) };
    // SAFETY: live and on no queue.
    unsafe { sched::make_runnable(receiver) };
}

/// Stop `tcb` waiting on an endpoint, as when it is suspended or deleted:
/// take it out of the queue, and take back any reply object it had lent.
/// Its state is left for the caller to set.
///
/// # Safety
/// `tcb` must be live and blocked on send or receive.
pub unsafe fn cancel(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee; one field.
    let ep = unsafe { (*tcb).blocked_on } as *mut Endpoint;
    // SAFETY: a thread blocked on an endpoint is in its queue, and the
    // endpoint is live.
    unsafe { dequeue(ep, tcb) };

    // SAFETY: `tcb` is live (caller's guarantee).
    unsafe { reply::take_back(tcb) };
}

/// Wake the first thread waiting on `ep`, which is going away, and return
/// whether more wait: one step of deleting the last capability to it
/// (`slots::close`), which can be preempted between steps. The thread's
/// system call is restarted, so it runs again, finds the capability gone and
/// fails; a thread delivering a fault re-runs the faulting instruction
/// instead.
///
/// # Safety
/// `ep` must be a live endpoint.
pub unsafe fn wake_first(ep: *mut Endpoint) -> bool {
    // SAFETY: per the caller's guarantee; one field.
    let tcb = unsafe { (*ep).head };
    if tcb.is_null() {
        return false;
    }

    // A queued thread is blocked, so nothing refers to its registers.
    // SAFETY: a queued thread is live and blocked on `ep`.
    unsafe { cancel(tcb) };
    // SAFETY: as above; one field.
    unsafe { (*tcb).state = ThreadState::Inactive };
    // SAFETY: as above; one field.
    let faulted = unsafe { (*tcb).fault.take() };
    if !faulted {
        // SAFETY: as above; one write of its registers.
        unsafe { (*tcb).context.restart_syscall() };
    }
    // SAFETY: live and, cancelled, on no queue.
    unsafe { sched::make_runnable(tcb) };

    // SAFETY: `ep` is live; one field.
    unsafe { !(*ep).head.is_null() }
}
