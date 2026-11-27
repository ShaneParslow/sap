//! Endpoints and reply objects: synchronous IPC, as in seL4's MCS
//! configuration.
//!
//! An endpoint is a rendezvous point with one queue, threaded through the
//! waiting threads' TCBs: it holds blocked senders or blocked receivers,
//! never both, since a sender that finds a receiver (or the reverse) hands
//! the message over at once.
//!
//! A reply object is how a CALL gets answered. A receiver lends one to RECV;
//! when the message it receives is a CALL, the caller is linked to the reply
//! object and blocks until someone replies through it. Because the reply
//! right lives in an object rather than in the server's thread, one thread
//! can hold several pending replies, and (later) a caller's scheduling
//! context can follow the reply object back.
//!
//! The message itself moves in `transfer`: message registers in registers,
//! the rest from the sender's IPC buffer to the receiver's.

use core::ptr;

use sap_abi::{
    MAX_EXTRA_CAPS, MAX_MESSAGE_LENGTH, MESSAGE_REGISTERS, MessageInfo, error, recv_source,
};

use crate::cap::Cap;
use crate::thread::{self, Tcb, ThreadState};
use crate::{cspace, sched};

/// log2 of an endpoint's size in memory.
pub const ENDPOINT_BITS: usize = 4;
/// log2 of a reply object's size in memory.
pub const REPLY_BITS: usize = 5;

#[repr(C)]
pub struct Endpoint {
    /// Blocked senders or blocked receivers; the head's state says which.
    head: *mut Tcb,
    tail: *mut Tcb,
}

const _: () = assert!(core::mem::size_of::<Endpoint>() <= 1 << ENDPOINT_BITS);

#[repr(C)]
pub struct Reply {
    /// The caller waiting for an answer through this object.
    caller: *mut Tcb,
    /// Whether the answer may carry capabilities: the caller's capability
    /// had GRANT_REPLY.
    grant: bool,
    /// The receiver this object is lent to while it waits in RECV.
    receiver: *mut Tcb,
}

const _: () = assert!(core::mem::size_of::<Reply>() <= 1 << REPLY_BITS);

// Result registers of IPC syscalls: a0 badge, a1 message info, a2..a5
// message registers, a6 what woke the receiver, a7 error code.
const BADGE: usize = 0;
const INFO: usize = 1;
const SOURCE: usize = 6;
const ERROR: usize = 7;

/// Set the error result of an IPC syscall on `tcb`.
///
/// # Safety
/// `tcb` must point at a live TCB, and no reference to its registers may be
/// live.
pub unsafe fn set_error(tcb: *mut Tcb, code: usize) {
    // SAFETY: per the caller's guarantee; the reference the call makes to
    // the registers lasts this one write.
    unsafe { (*tcb).context.set_result(ERROR, code) };
}

/// Complete `tcb`'s receive: `badge`, message `info` and what woke it
/// (`recv_source`), with no error. The message words are the caller's.
///
/// # Safety
/// As for `set_error`.
unsafe fn received(tcb: *mut Tcb, badge: usize, info: MessageInfo, source: usize) {
    // SAFETY: per the caller's guarantee; each write makes its own
    // short-lived reference to the registers.
    unsafe {
        (*tcb).context.set_result(BADGE, badge);
        (*tcb).context.set_result(INFO, info.0);
        (*tcb).context.set_result(SOURCE, source);
        (*tcb).context.set_result(ERROR, error::OK);
    }
}

/// Move `from`'s message to `to`, with `badge`, and complete `to`'s
/// receive: the message registers go register to register, the rest from
/// `from`'s IPC buffer to `to`'s. A message longer than the registers is cut
/// to them if either thread lacks an IPC buffer. If `grant`, the
/// capabilities the message names go too (`transfer_caps`).
///
/// # Safety
/// `from` and `to` must be distinct live TCBs, with no reference to either's
/// registers live.
unsafe fn transfer(from: *mut Tcb, to: *mut Tcb, badge: usize, grant: bool) {
    // SAFETY: `from` is live (caller's guarantee); one field.
    let faulted = unsafe { (*from).fault.is_some() };
    if faulted {
        // A fault message comes from the recorded fault; the faulting
        // thread's registers are left alone.
        // SAFETY: as above; one field, read by value.
        let (info, words) = unsafe { (*from).fault.message() };
        for (i, word) in words.iter().enumerate() {
            // SAFETY: `to` is live, its registers referred to by nothing
            // else; one write.
            unsafe { (*to).context.set_result(2 + i, *word) };
        }
        // SAFETY: as above.
        unsafe { received(to, badge, info, recv_source::MESSAGE) };
        return;
    }

    // SAFETY: `from` is live, its registers referred to by nothing else;
    // one read.
    let info = MessageInfo(unsafe { (*from).context.arg(INFO) });
    let mut length = info.length().min(MAX_MESSAGE_LENGTH);
    for i in 0..length.min(MESSAGE_REGISTERS) {
        // SAFETY: as above, one read of `from`'s and one write of `to`'s
        // registers; the two threads are distinct.
        unsafe {
            let word = (*from).context.arg(2 + i);
            (*to).context.set_result(2 + i, word);
        }
    }

    // The words beyond the registers, buffer to buffer.
    if length > MESSAGE_REGISTERS {
        // SAFETY: both TCBs are live.
        let buffers = unsafe { (thread::ipc_buffer_ptr(from), thread::ipc_buffer_ptr(to)) };
        match buffers {
            (Some(src), Some(dst)) => {
                let count = length - MESSAGE_REGISTERS;
                // SAFETY: valid IPC buffers are kernel-mapped frames the
                // threads hold, `count` words fit past the registers'
                // share, and `ptr::copy` allows the buffers to overlap, as
                // they may if userspace made them the same memory.
                unsafe {
                    let src_words = (&raw const (*src).msg).cast::<usize>();
                    let dst_words = (&raw mut (*dst).msg).cast::<usize>();
                    let src = src_words.add(MESSAGE_REGISTERS);
                    let dst = dst_words.add(MESSAGE_REGISTERS);
                    ptr::copy(src, dst, count);
                }
            }

            _ => length = MESSAGE_REGISTERS,
        }
    }

    let caps = match grant {
        // SAFETY: both TCBs are live (caller's guarantee).
        true => unsafe { transfer_caps(from, to, info.extra_caps()) },
        false => 0,
    };
    let delivered = MessageInfo::new(info.label(), caps, length);
    // SAFETY: `to` is live, its registers referred to by nothing else.
    unsafe { received(to, badge, delivered, recv_source::MESSAGE) };
}

/// Move or copy up to `requested` capabilities named in `from`'s IPC buffer
/// into the receive window of `to`'s, in order, stopping at the first that
/// doesn't resolve or can't be copied, or the first full or out-of-range
/// slot. Returns how many arrived; they are in the window's first slots.
///
/// # Safety
/// `from` and `to` must be live TCBs.
unsafe fn transfer_caps(from: *mut Tcb, to: *mut Tcb, requested: usize) -> usize {
    // The buffers are kernel-mapped frames the threads hold, read field by
    // field through raw pointers since they may be the same memory.
    // SAFETY: both TCBs are live (caller's guarantee).
    let Some(src) = (unsafe { thread::ipc_buffer_ptr(from) }) else {
        return 0;
    };
    // SAFETY: as above.
    let Some(dst) = (unsafe { thread::ipc_buffer_ptr(to) }) else {
        return 0;
    };

    // The window: a range of slots in a CNode of the receiver's.
    // SAFETY: as above; one field each.
    let to_root = unsafe { thread::cspace(to) };
    // SAFETY: a valid IPC buffer (above); one field each.
    let window_cptr = unsafe { (*dst).receive_cnode };
    // SAFETY: as above.
    let first = unsafe { (*dst).receive_index };
    // SAFETY: as above.
    let room = unsafe { (*dst).receive_count };
    let Ok((_, window)) = cspace::lookup_cap(to_root, window_cptr) else {
        return 0;
    };
    if !matches!(window, Cap::CNode { .. }) {
        return 0;
    }

    // SAFETY: as above.
    let from_root = unsafe { thread::cspace(from) };
    // SAFETY: as above.
    let moves = unsafe { (*src).caps_move };
    let mut sent = 0;
    while sent < requested.min(MAX_EXTRA_CAPS).min(room) {
        let index = first.checked_add(sent);
        let Some(dest) = index.and_then(|i| cspace::cnode_slot(window, i)) else {
            break;
        };
        // SAFETY: a slot of a live CNode.
        if unsafe { !(*dest).cap.is_null() } {
            break;
        }

        // SAFETY: a valid IPC buffer; one field.
        let cptr = unsafe { (*src).caps[sent] };
        let Ok((slot, cap)) = cspace::lookup_cap(from_root, cptr) else {
            break;
        };
        if cap.is_finalising() {
            break;
        }

        if moves & (1 << sent) != 0 {
            // SAFETY: both are live slots (lookups), `slot` full and `dest`
            // empty, so they differ.
            unsafe { cspace::move_cap(slot, dest) };
        } else {
            // SAFETY: `slot` is a live slot holding `cap` (lookup).
            let Ok(copy) = (unsafe { crate::invocation::derive(slot, cap) }) else {
                break;
            };
            // SAFETY: as for the move.
            unsafe { cspace::insert_derived(copy, slot, dest) };
        }
        sent += 1;
    }
    sent
}

/// After `sender`'s message was delivered: a CALL links the sender to
/// `reply` and blocks it there; without a reply object it can't be
/// answered, so it continues with NO_REPLY. A plain send completes.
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
        // SAFETY: `reply` is live (caller's guarantee); two fields.
        unsafe {
            (*reply).caller = sender;
            (*reply).grant = grant_reply;
        }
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

/// What the sender's endpoint capability allows beyond sending.
#[derive(Clone, Copy)]
pub struct Rights {
    /// The message may carry capabilities.
    pub grant: bool,
    /// The reply to this call may carry capabilities.
    pub grant_reply: bool,
}

/// The thread first in `ep`'s queue if it is in `state`, else null.
///
/// # Safety
/// `ep` must be a live endpoint.
unsafe fn first_in(ep: *mut Endpoint, state: ThreadState) -> *mut Tcb {
    // SAFETY: per the caller's guarantee; one field.
    let head = unsafe { (*ep).head };
    // SAFETY: a queued thread is live; one field.
    let matches = !head.is_null() && unsafe { (*head).state } == state;
    if matches { head } else { ptr::null_mut() }
}

/// SEND, NB_SEND or the sending half of CALL, by the running `sender`.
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
        // SAFETY: a queued thread is live; one field.
        let reply = unsafe { ptr::replace(&raw mut (*receiver).ipc_reply, ptr::null_mut()) };
        if !reply.is_null() {
            // SAFETY: a lent reply object is live; one field.
            unsafe { (*reply).receiver = ptr::null_mut() };
        }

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

/// RECV or NB_RECV by the running `receiver`, lending `reply` (or null).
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

    // Lending it again would strand the caller still waiting on it, or,
    // if another receiver waits with it, the caller of whichever message
    // reaches that receiver second.
    // SAFETY: `reply`, if not null, is live (caller's guarantee); one field
    // each.
    let lent = !reply.is_null() && unsafe { !(*reply).receiver.is_null() };
    // SAFETY: as above.
    let answering = !reply.is_null() && unsafe { !(*reply).caller.is_null() };
    if lent || answering {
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
        // SAFETY: `receiver` is live; one field.
        unsafe { (*receiver).ipc_reply = reply };
        if !reply.is_null() {
            // SAFETY: `reply` is live; one field.
            unsafe { (*reply).receiver = receiver };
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

/// Complete a receive with a signal from the bound notification.
///
/// # Safety
/// `receiver` must be a live TCB, not queued anywhere, with no reference to
/// its registers live.
pub unsafe fn deliver_signal(receiver: *mut Tcb, bits: usize) {
    // SAFETY: per the caller's guarantee.
    unsafe { received(receiver, bits, MessageInfo(0), recv_source::NOTIFICATION) };
}

/// A signal arrived on `receiver`'s bound notification while it waits in
/// RECV: take it out of the endpoint's queue and wake it with the bits.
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

/// REPLY by `replier` through `reply`: hand the replier's message to the
/// waiting caller and wake it. Nothing happens if no caller waits.
///
/// # Safety
/// `reply` must be a live reply object and `replier` a live TCB, with no
/// reference to its registers live.
pub unsafe fn reply(reply: *mut Reply, replier: *mut Tcb) {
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
        let label = MessageInfo(unsafe { (*replier).context.arg(INFO) }).label();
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

/// Take `tcb` out of the queue of the endpoint it is blocked on (sending or
/// receiving), and take back any reply object it had lent.
///
/// # Safety
/// `tcb` must be live and blocked on send or receive.
pub unsafe fn cancel(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee; one field.
    let ep = unsafe { (*tcb).blocked_on } as *mut Endpoint;
    // SAFETY: a thread blocked on an endpoint is in its queue, and the
    // endpoint is live.
    unsafe { dequeue(ep, tcb) };

    // SAFETY: `tcb` is live; one field.
    let reply = unsafe { ptr::replace(&raw mut (*tcb).ipc_reply, ptr::null_mut()) };
    if !reply.is_null() {
        // SAFETY: a lent reply object is live; one field.
        unsafe { (*reply).receiver = ptr::null_mut() };
    }
}

/// A caller blocked on reply stops waiting: unlink it from the reply
/// object, so a later REPLY finds nobody.
///
/// # Safety
/// `tcb` must be live and blocked on reply.
pub unsafe fn cancel_reply(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee; one field.
    let reply = unsafe { (*tcb).blocked_on } as *mut Reply;
    // SAFETY: the reply object a caller waits on is live; one field.
    unsafe { (*reply).caller = ptr::null_mut() };
    // SAFETY: `tcb` is live; one field.
    unsafe { (*tcb).blocked_on = 0 };
}

/// One step of deleting the last capability to `ep` (`cspace::close`): the
/// first queued thread's system call is restarted, so it runs again, finds
/// the capability gone and fails. A thread delivering a fault re-runs the
/// faulting instruction instead. Returns whether threads are still queued.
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

/// The last capability to `reply` is gone: a caller waiting on it gets
/// NO_REPLY, and a receiver it is lent to loses it.
///
/// # Safety
/// `reply` must be a live reply object.
pub unsafe fn finalise_reply(reply: *mut Reply) {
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

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of endpoint queues and reply objects
    //! (`crate::audit`).

    use core::ptr;

    use sap_abi::object;

    use super::{Endpoint, Reply, Tcb, ThreadState};
    use crate::audit::ledger::{Identity, Ledger};

    /// The longest queue walked before calling it a cycle.
    const MAX_QUEUE: usize = 1 << 16;

    /// The live thread at `tcb`, or a panic naming `what` points at it.
    fn live_thread(ledger: &Ledger, tcb: *mut Tcb, what: &str) -> usize {
        let identity = Identity::at(tcb as usize, object::TCB);
        let found = ledger.live(identity);
        found
            .unwrap_or_else(|| panic!("audit: {what} points at {tcb:p}, which isn't a live thread"))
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
            let (t_state, blocked_on, prev, next) = unsafe {
                (
                    (*thread).state,
                    (*thread).blocked_on,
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
            // SAFETY: a live thread (checked above); fields read by value.
            let (state, blocked_on) = unsafe { ((*caller).state, (*caller).blocked_on) };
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
            let (state, lent) = unsafe { ((*receiver).state, (*receiver).ipc_reply) };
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
}

/// Put `tcb` last in `ep`'s queue.
///
/// # Safety
/// `ep` must be a live endpoint and `tcb` a live TCB on no queue; the
/// threads in the queue are live.
unsafe fn enqueue(ep: *mut Endpoint, tcb: *mut Tcb) {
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
unsafe fn dequeue(ep: *mut Endpoint, tcb: *mut Tcb) {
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

    // SAFETY: `tcb` is live; three fields.
    unsafe {
        (*tcb).ipc_next = ptr::null_mut();
        (*tcb).ipc_prev = ptr::null_mut();
        (*tcb).blocked_on = 0;
    }
}
