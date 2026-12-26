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
//!
//! An endpoint's lock protects its queue, and what the threads in it wait
//! with: their registers and the `ipc_` fields of their TCBs. A thread starts
//! and stops waiting only with the lock of the object it waits on, so whoever
//! has that finds the thread either waiting, with all that goes with it, or
//! not. The locks are taken in the order notification, endpoint, reply object,
//! scheduler (`crate::lock`).
//!
//! Messages that carry capabilities need the lock on those besides
//! (`slots::Writer`), which comes before all of these: who sends one has it
//! already, and `recv` says so if it finds such a message without it.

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
use sap_abi::syscall::register::ipc::INFO;

use crate::lock::{Held, Lock, rank};
use crate::thread::{self, Tcb, ThreadState};
use crate::{notification, sched};
use queue::{dequeue, enqueue, first_in};
use reply::LockedReply;
use transfer::{received, transfer};

/// log2 of an endpoint's size in memory.
pub const ENDPOINT_BITS: usize = 5;

/// An endpoint, a kernel object threads meet at to pass messages. It
/// stores no messages: a thread whose partner hasn't come waits in the
/// queue, its message still in its own registers and IPC buffer.
#[repr(C)]
pub struct Endpoint {
    lock: Lock<{ rank::ENDPOINT }>,
    /// Whether its last capability is being deleted, or is gone: nobody waits
    /// here any more. Who comes with a capability that they looked up before
    /// starts the system call again, and won't find it.
    is_dead: bool,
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

/// Take the lock of `ep`, until the result is dropped.
///
/// # Safety
/// `ep` must be a live endpoint, and stay one while the lock is held.
unsafe fn hold(ep: *mut Endpoint) -> Held<'static> {
    // SAFETY: `ep` is live (caller's guarantee); a reference to the lock alone,
    // which is only ever used by shared ones.
    let lock = unsafe { &(*ep).lock };
    lock.hold()
}

/// How `recv` ended.
pub enum Received {
    /// The receiver has something, or waits, or has an error.
    Done,
    /// The message that is next carries capabilities, and this CPU doesn't have the
    /// lock on those.
    NeedsWriter,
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
    badge: u64,
    rights: Rights,
    call: bool,
    blocking: bool,
) {
    // SAFETY: `ep` is live (caller's guarantee).
    let _held = unsafe { hold(ep) };
    // SAFETY: as above; one field.
    if unsafe { (*ep).is_dead } {
        // SAFETY: `sender` is live, its registers referred to by nothing else.
        unsafe { thread::start_over(sender) };
        return;
    }

    // SAFETY: as above.
    let receiver = unsafe { first_in(ep, ThreadState::BlockedOnReceive) };
    if !receiver.is_null() {
        // SAFETY: `receiver` is in the queue of `ep`, which is locked.
        unsafe { hand_over(ep, sender, receiver, badge, rights, call) };
    } else if blocking || call {
        // SAFETY: `sender` is the live, running thread.
        if !unsafe { sched::block(sender, ThreadState::BlockedOnSend, ep as usize) } {
            return;
        }
        // Wait in the queue with what the message needs.
        // SAFETY: `sender` is live (caller's guarantee); four fields.
        unsafe {
            (*sender).ipc_badge = badge;
            (*sender).ipc_call = call;
            (*sender).ipc_grant = rights.grant;
            (*sender).ipc_grant_reply = rights.grant_reply;
        }
        // SAFETY: `ep` is live; `sender`, just blocked, is on no queue.
        unsafe { enqueue(ep, sender) };
    } else {
        // NB_SEND with nobody waiting: the message is dropped, as in seL4.
        // SAFETY: `sender` is live, its registers referred to by nothing
        // else.
        unsafe { set_error(sender, error::OK) };
    }
}

/// Give the message of `sender`, the running thread, to `receiver`, which
/// waits in `ep`'s queue: the half of `send` with a receiver there. If the
/// message is a `call` and the receiver lent a reply object, the sender waits
/// on that.
///
/// # Safety
/// `ep` must be a live endpoint whose lock is held, `receiver` in its queue,
/// and `sender` the live, running thread with no reference to its registers
/// live.
unsafe fn hand_over(
    ep: *mut Endpoint,
    sender: *mut Tcb,
    receiver: *mut Tcb,
    badge: u64,
    rights: Rights,
    call: bool,
) {
    // Locked to the end: once the receiver runs, on another CPU, it may answer,
    // and has to find the caller.
    // SAFETY: `receiver` is in the queue of `ep`, whose lock is held.
    let lent = unsafe { reply::lent_by(receiver) };
    let answered_through = lent.as_ref().filter(|_| call);
    if let Some(reply) = answered_through {
        // SAFETY: `sender` is the live, running thread.
        if !unsafe { sched::block(sender, ThreadState::BlockedOnReply, reply.address()) } {
            return;
        }
    }

    // The receiver is blocked, so it isn't `sender`.
    // SAFETY: `receiver` is in `ep`'s queue.
    unsafe { dequeue(ep, receiver) };
    if let Some(reply) = &lent {
        // SAFETY: the receiver, a live TCB, has lent it.
        unsafe { reply.take_back(receiver) };
    }

    // SAFETY: distinct live TCBs; nothing refers to their registers.
    unsafe { transfer(sender, receiver, badge, rights.grant) };
    // SAFETY: `receiver` is live and, dequeued, on no queue.
    unsafe { sched::make_runnable(receiver) };

    match answered_through {
        // SAFETY: just taken back, so not in use; `sender` is blocked on it.
        Some(reply) => unsafe { reply.link_caller(sender, rights.grant_reply) },
        // SAFETY: `sender` is the live, running thread.
        None => unsafe { go_on(sender, call, true) },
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
/// Without `has_writer`, the lock on capabilities, a message that carries some
/// can't be taken: then nothing happens, and this has to be called again with it.
///
/// # Safety
/// `ep` must be a live endpoint, `receiver` the live, running thread with
/// no reference to its registers live, and `reply` null or a live reply
/// object.
#[must_use]
pub unsafe fn recv(
    ep: *mut Endpoint,
    receiver: *mut Tcb,
    reply: *mut Reply,
    blocking: bool,
    has_writer: bool,
) -> Received {
    // Pending signals on the bound notification come first. It stays locked
    // until the thread is in the queue, or a signal in between would find it
    // neither receiving nor about to look.
    // SAFETY: `receiver` is live (caller's guarantee).
    let bound = unsafe { notification::hold_bound(receiver) };
    if let Some(bits) = bound.as_ref().and_then(|bound| bound.take_signals()) {
        // SAFETY: `receiver` is live and running, so on no queue.
        unsafe { deliver_signal(receiver, bits) };
        return Received::Done;
    }

    // SAFETY: `ep` is live (caller's guarantee).
    let _held = unsafe { hold(ep) };
    // SAFETY: `reply`, if not null, is live (caller's guarantee).
    let reply = (!reply.is_null()).then(|| unsafe { LockedReply::hold(reply) });

    // SAFETY: `ep` is live; one field.
    let is_dead = unsafe { (*ep).is_dead };
    if is_dead || reply.as_ref().is_some_and(LockedReply::is_dead) {
        // SAFETY: `receiver` is live, its registers referred to by nothing
        // else.
        unsafe { thread::start_over(receiver) };
        return Received::Done;
    }
    if reply.as_ref().is_some_and(LockedReply::in_use) {
        // SAFETY: as above.
        unsafe { set_error(receiver, error::ILLEGAL_OPERATION) };
        return Received::Done;
    }

    // SAFETY: `ep` is live (caller's guarantee).
    let sender = unsafe { first_in(ep, ThreadState::BlockedOnSend) };
    if !sender.is_null() {
        // SAFETY: a queued thread is live, and `ep` is locked.
        if !has_writer && unsafe { carries_caps(sender) } {
            return Received::NeedsWriter;
        }
        // SAFETY: `sender` is in the queue of `ep`, which is locked;
        // `receiver` is the running thread, and `reply` not in use.
        unsafe { take_over(ep, receiver, sender, reply) };
    } else if blocking {
        // SAFETY: `receiver` is the live, running thread.
        if !unsafe { sched::block(receiver, ThreadState::BlockedOnReceive, ep as usize) } {
            return Received::Done;
        }
        if let Some(reply) = &reply {
            // SAFETY: it isn't in use (above), and `receiver` waits on `ep`,
            // which is locked.
            unsafe { reply.lend(receiver) };
        }
        // SAFETY: `ep` is live; `receiver`, just blocked, is on no queue.
        unsafe { enqueue(ep, receiver) };
    } else {
        // SAFETY: `receiver` is live, its registers referred to by nothing
        // else.
        unsafe { received(receiver, 0, MessageInfo(0), recv_source::NOTHING) };
    }
    Received::Done
}

/// Whether the message that `sender` waits with carries capabilities.
///
/// # Safety
/// `sender` must be live, in the queue of an endpoint whose lock is held.
unsafe fn carries_caps(sender: *mut Tcb) -> bool {
    // SAFETY: per the caller's guarantee; two fields.
    let (grant, faulted) = unsafe { ((*sender).ipc_grant, (*sender).fault.is_some()) };
    if !grant || faulted {
        return false;
    }
    // SAFETY: as above, its registers referred to by nothing else; one read.
    let info = MessageInfo::from_register(unsafe { (*sender).context.arg(INFO) });
    info.extra_caps() > 0
}

/// Take the message of `sender`, which waits in `ep`'s queue, for `receiver`,
/// the running thread: the half of `recv` with a sender there. If the message
/// is a CALL, the sender goes on to wait on `reply`, if there is one.
///
/// # Safety
/// `ep` must be a live endpoint whose lock is held, `sender` in its queue,
/// `receiver` the live, running thread with no reference to its registers
/// live, and `reply` not in use.
unsafe fn take_over(
    ep: *mut Endpoint,
    receiver: *mut Tcb,
    sender: *mut Tcb,
    reply: Option<LockedReply>,
) {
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
    match reply.filter(|_| call) {
        Some(reply) => {
            // SAFETY: not in use (caller's guarantee); `sender` waits on it from
            // here on.
            unsafe { reply.link_caller(sender, grant_reply) };
            // SAFETY: `sender` is live, blocked and on no queue; one field.
            let activity = unsafe { &(*sender).activity };
            activity.set(ThreadState::BlockedOnReply, reply.address());
        }
        // SAFETY: `sender` is live, blocked and, dequeued, on no queue.
        None => unsafe { go_on(sender, call, false) },
    }
}

/// Complete `receiver`'s receive with a signal instead of a message: `bits`
/// from its bound notification arrive where a message's badge would.
///
/// # Safety
/// `receiver` must be a live TCB, not queued anywhere, with no reference to
/// its registers live.
unsafe fn deliver_signal(receiver: *mut Tcb, bits: u64) {
    // SAFETY: per the caller's guarantee.
    unsafe { received(receiver, bits, MessageInfo(0), recv_source::NOTIFICATION) };
}

/// Let `sender` go on, once its message is delivered, without an answer to
/// wait for. After a `call` it gets the error NO_REPLY, as the receiver lent no
/// reply object. A faulting thread, which nobody can answer, stays stopped.
///
/// # Safety
/// `sender` must be a live TCB, with no reference to its registers live,
/// and the running thread if `is_running`; otherwise blocked, on no queue, and
/// with the lock of what it was blocked on held.
unsafe fn go_on(sender: *mut Tcb, call: bool, is_running: bool) {
    // SAFETY: `sender` is live; one field.
    let faulted = unsafe { (*sender).fault.take() };
    if faulted {
        if is_running {
            // SAFETY: `sender` is the live, running thread.
            unsafe { sched::make_inactive(sender) };
        } else {
            // SAFETY: `sender` is live and on no queue; one field.
            unsafe { (*sender).activity.set(ThreadState::Inactive, 0) };
        }
        return;
    }

    let code = if call { error::NO_REPLY } else { error::OK };
    // SAFETY: `sender` is live, its registers referred to by nothing else.
    unsafe { set_error(sender, code) };
    if !is_running {
        // SAFETY: `sender` is live and on no queue.
        unsafe { sched::make_runnable(sender) };
    }
}

/// Wake `receiver`, if it waits to receive, because its bound notification was
/// signalled (`crate::notification`): it leaves the endpoint's queue, and its
/// receive completes with the signal's `bits`. Returns whether it did.
///
/// # Safety
/// `receiver` must be a live TCB whose bound notification's lock is held.
pub unsafe fn wake_bound(receiver: *mut Tcb, bits: u64) -> bool {
    // SAFETY: `receiver` is live (caller's guarantee); one field.
    let activity = unsafe { &(*receiver).activity };
    let waiting = activity.get();
    if waiting.0 != ThreadState::BlockedOnReceive {
        return false;
    }

    let ep = waiting.1 as *mut Endpoint;
    // SAFETY: a thread waited on it a moment ago, and what this CPU found isn't
    // reused while it is in the kernel.
    let _held = unsafe { hold(ep) };
    if activity.get() != waiting {
        // A message came first. It doesn't wait to receive again yet: that
        // takes the notification's lock.
        return false;
    }

    // SAFETY: `receiver` is in the queue of `ep`, which is locked.
    unsafe { leave(ep, receiver) };
    // SAFETY: live, now on no queue, its registers referred to by nothing
    // else.
    unsafe { deliver_signal(receiver, bits) };
    // SAFETY: live and on no queue.
    unsafe { sched::make_runnable(receiver) };
    true
}

/// Take `tcb` out of `ep`'s queue, and back any reply object it had lent. Its
/// state is left for the caller to set.
///
/// # Safety
/// `ep` must be a live endpoint whose lock is held, and `tcb` in its queue.
unsafe fn leave(ep: *mut Endpoint, tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee.
    unsafe { dequeue(ep, tcb) };
    // SAFETY: as above.
    if let Some(reply) = unsafe { reply::lent_by(tcb) } {
        // SAFETY: `tcb` is live, and has lent it.
        unsafe { reply.take_back(tcb) };
    }
}

/// Stop `tcb` waiting in `state`, to send or receive, on `ep`, as when it is
/// suspended or deleted, and leave it inactive. Returns false, with nothing
/// done, if it doesn't wait there any more.
///
/// # Safety
/// `tcb` must be a live TCB that was found in `state` on `ep`, and `ep` a live
/// endpoint.
pub unsafe fn cancel(tcb: *mut Tcb, state: ThreadState, ep: *mut Endpoint) -> bool {
    // SAFETY: `ep` is live (caller's guarantee).
    let _held = unsafe { hold(ep) };
    // SAFETY: `tcb` is live; one field.
    let activity = unsafe { &(*tcb).activity };
    if activity.get() != (state, ep as usize) {
        return false;
    }

    // SAFETY: a thread blocked on an endpoint is in its queue.
    unsafe { leave(ep, tcb) };
    activity.set(ThreadState::Inactive, 0);
    true
}

/// Wake the first thread waiting on `ep`, which is going away, and return
/// whether more wait: one step of deleting the last capability to it
/// (`slots::close`), which can be preempted between steps. From the first one
/// on nobody can begin to wait. The thread's system call is restarted, so it
/// runs again, finds the capability gone and fails; a thread delivering a fault
/// re-runs the faulting instruction instead.
///
/// # Safety
/// `ep` must be a live endpoint.
pub unsafe fn wake_first(ep: *mut Endpoint) -> bool {
    // SAFETY: per the caller's guarantee.
    let _held = unsafe { hold(ep) };
    // SAFETY: as above; one field.
    unsafe { (*ep).is_dead = true };
    // SAFETY: as above; one field.
    let tcb = unsafe { (*ep).head };
    if tcb.is_null() {
        return false;
    }

    // A queued thread is blocked, so nothing refers to its registers.
    // SAFETY: a queued thread is live, and `ep` is locked.
    unsafe { leave(ep, tcb) };
    // SAFETY: as above.
    unsafe { thread::start_over(tcb) };
    // SAFETY: live and on no queue.
    unsafe { sched::make_runnable(tcb) };

    // SAFETY: `ep` is live; one field.
    unsafe { !(*ep).head.is_null() }
}
