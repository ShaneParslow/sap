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
/// `tcb` must point at a live TCB.
pub unsafe fn set_error(tcb: *mut Tcb, code: usize) {
    // SAFETY: per the caller's guarantee.
    unsafe { (*tcb).context.set_result(ERROR, code) };
}

/// Complete `tcb`'s receive: `badge`, message `info` and what woke it
/// (`recv_source`), with no error. The message words are the caller's.
///
/// # Safety
/// `tcb` must point at a live TCB.
unsafe fn received(tcb: *mut Tcb, badge: usize, info: MessageInfo, source: usize) {
    // SAFETY: per the caller's guarantee.
    let c = unsafe { &mut (*tcb).context };
    c.set_result(BADGE, badge);
    c.set_result(INFO, info.0);
    c.set_result(SOURCE, source);
    c.set_result(ERROR, error::OK);
}

/// Move `from`'s message to `to`, with `badge`, and complete `to`'s
/// receive: the message registers go register to register, the rest from
/// `from`'s IPC buffer to `to`'s. A message longer than the registers is cut
/// to them if either thread lacks an IPC buffer. If `grant`, the
/// capabilities the message names go too (`transfer_caps`).
unsafe fn transfer(from: *mut Tcb, to: *mut Tcb, badge: usize, grant: bool) {
    // SAFETY: both are live TCBs (callers' guarantee); their IPC buffers,
    // if valid, are kernel-mapped frames they hold; `ptr::copy` allows the
    // two buffers to overlap if userspace made them the same memory.
    unsafe {
        if (*from).fault.is_some() {
            // A fault message comes from the recorded fault; the faulting
            // thread's registers are left alone.
            let (info, words) = (*from).fault.message();
            for (i, word) in words.iter().enumerate() {
                (*to).context.set_result(2 + i, *word);
            }
            received(to, badge, info, recv_source::MESSAGE);
            return;
        }

        let info = MessageInfo((*from).context.arg(INFO));
        let mut length = info.length().min(MAX_MESSAGE_LENGTH);
        for i in 0..length.min(MESSAGE_REGISTERS) {
            let word = (*from).context.arg(2 + i);
            (*to).context.set_result(2 + i, word);
        }

        // The words beyond the registers, buffer to buffer.
        if length > MESSAGE_REGISTERS {
            match (thread::ipc_buffer_ptr(from), thread::ipc_buffer_ptr(to)) {
                (Some(src), Some(dst)) => {
                    let n = length - MESSAGE_REGISTERS;
                    let src_words = (&raw const (*src).msg).cast::<usize>();
                    let dst_words = (&raw mut (*dst).msg).cast::<usize>();
                    let src = src_words.add(MESSAGE_REGISTERS);
                    let dst = dst_words.add(MESSAGE_REGISTERS);
                    ptr::copy(src, dst, n);
                }
                _ => length = MESSAGE_REGISTERS,
            }
        }

        let caps = match grant {
            true => transfer_caps(from, to, info.extra_caps()),
            false => 0,
        };
        let delivered = MessageInfo::new(info.label(), caps, length);
        received(to, badge, delivered, recv_source::MESSAGE);
    }
}

/// Move or copy up to `requested` capabilities named in `from`'s IPC buffer
/// into the receive window of `to`'s, in order, stopping at the first that
/// doesn't resolve or can't be copied, or the first full or out-of-range
/// slot. Returns how many arrived; they are in the window's first slots.
unsafe fn transfer_caps(from: *mut Tcb, to: *mut Tcb, requested: usize) -> usize {
    // SAFETY: both TCBs are live; their IPC buffers are kernel-mapped
    // frames they hold, read through raw pointers since they may coincide.
    unsafe {
        let Some(src) = thread::ipc_buffer_ptr(from) else {
            return 0;
        };
        let Some(dst) = thread::ipc_buffer_ptr(to) else {
            return 0;
        };

        // The window: a range of slots in a CNode of the receiver's.
        let to_root = thread::cspace(to);
        let Ok((_, window)) = cspace::lookup_cap(to_root, (*dst).receive_cnode) else {
            return 0;
        };
        if !matches!(window, Cap::CNode { .. }) {
            return 0;
        }
        let first = (*dst).receive_index;
        let room = (*dst).receive_count;

        let from_root = thread::cspace(from);
        let moves = (*src).caps_move;
        let mut sent = 0;
        while sent < requested.min(MAX_EXTRA_CAPS).min(room) {
            let index = first.checked_add(sent);
            let Some(dest) = index.and_then(|i| cspace::cnode_slot(window, i)) else {
                break;
            };
            if !(*dest).cap.is_null() {
                break;
            }

            let Ok((slot, cap)) = cspace::lookup_cap(from_root, (*src).caps[sent]) else {
                break;
            };
            if cap.is_finalising() {
                break;
            }

            if moves & (1 << sent) != 0 {
                cspace::move_cap(slot, dest);
            } else {
                let Ok(copy) = crate::invocation::derive(slot, cap) else {
                    break;
                };
                cspace::insert_derived(copy, slot, dest);
            }
            sent += 1;
        }
        sent
    }
}

/// After `sender`'s message was delivered: a CALL links the sender to
/// `reply` and blocks it there; without a reply object it can't be
/// answered, so it continues with NO_REPLY. A plain send completes.
unsafe fn after_delivery(
    sender: *mut Tcb,
    call: bool,
    grant_reply: bool,
    reply: *mut Reply,
    sender_was_running: bool,
) {
    // SAFETY: sender is live; reply is null or live (callers' guarantee).
    unsafe {
        if call && !reply.is_null() {
            (*reply).caller = sender;
            (*reply).grant = grant_reply;
            if sender_was_running {
                sched::block(sender, ThreadState::BlockedOnReply, reply as usize);
            } else {
                (*sender).state = ThreadState::BlockedOnReply;
                (*sender).blocked_on = reply as usize;
            }
            return;
        }

        if (*sender).fault.is_some() {
            // A fault the handler can't answer: the thread stays stopped.
            (*sender).fault.take();
            if sender_was_running {
                sched::make_inactive(sender);
            } else {
                (*sender).state = ThreadState::Inactive;
            }
            return;
        }

        let code = if call { error::NO_REPLY } else { error::OK };
        set_error(sender, code);
        if !sender_was_running {
            sched::make_runnable(sender);
        }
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

/// SEND, NB_SEND or the sending half of CALL, by the running `sender`.
///
/// # Safety
/// `ep` must be a live endpoint and `sender` the live, running thread.
pub unsafe fn send(
    ep: *mut Endpoint,
    sender: *mut Tcb,
    badge: usize,
    rights: Rights,
    call: bool,
    blocking: bool,
) {
    // SAFETY: per the caller's guarantee; queued TCBs and lent reply
    // objects are live.
    unsafe {
        let e = &mut *ep;
        let receiver = e.head;
        let receiving = !receiver.is_null() && (*receiver).state == ThreadState::BlockedOnReceive;
        if receiving {
            // Hand the message over; the receiver's lent reply object comes
            // back for the call.
            dequeue(e, receiver);
            let reply = core::mem::replace(&mut (*receiver).ipc_reply, ptr::null_mut());
            if !reply.is_null() {
                (*reply).receiver = ptr::null_mut();
            }
            transfer(sender, receiver, badge, rights.grant);
            sched::make_runnable(receiver);
            after_delivery(sender, call, rights.grant_reply, reply, true);
        } else if blocking || call {
            // Wait in the queue with what the message needs.
            (*sender).ipc_badge = badge;
            (*sender).ipc_call = call;
            (*sender).ipc_grant = rights.grant;
            (*sender).ipc_grant_reply = rights.grant_reply;
            sched::block(sender, ThreadState::BlockedOnSend, ep as usize);
            enqueue(e, sender);
        } else {
            // NB_SEND with nobody waiting: the message is dropped, as in seL4.
            set_error(sender, error::OK);
        }
    }
}

/// RECV or NB_RECV by the running `receiver`, lending `reply` (or null).
///
/// # Safety
/// `ep` must be a live endpoint, `receiver` the live, running thread, and
/// `reply` null or a live reply object.
pub unsafe fn recv(ep: *mut Endpoint, receiver: *mut Tcb, reply: *mut Reply, blocking: bool) {
    // SAFETY: per the caller's guarantee; queued TCBs are live.
    unsafe {
        // Pending signals on the bound notification come first.
        let bound = (*receiver).bound_notification;
        if !bound.is_null() {
            if let Some(bits) = crate::notification::poll(bound) {
                deliver_signal(receiver, bits);
                return;
            }
        }

        // Lending it again would strand the caller still waiting on it, or,
        // if another receiver waits with it, the caller of whichever message
        // reaches that receiver second.
        let lent = !reply.is_null() && !(*reply).receiver.is_null();
        let answering = !reply.is_null() && !(*reply).caller.is_null();
        if lent || answering {
            set_error(receiver, error::ILLEGAL_OPERATION);
            return;
        }

        let e = &mut *ep;
        let sender = e.head;
        let sending = !sender.is_null() && (*sender).state == ThreadState::BlockedOnSend;
        if sending {
            dequeue(e, sender);
            transfer(sender, receiver, (*sender).ipc_badge, (*sender).ipc_grant);
            let call = (*sender).ipc_call;
            let grant_reply = (*sender).ipc_grant_reply;
            after_delivery(sender, call, grant_reply, reply, false);
        } else if blocking {
            (*receiver).ipc_reply = reply;
            if !reply.is_null() {
                (*reply).receiver = receiver;
            }
            sched::block(receiver, ThreadState::BlockedOnReceive, ep as usize);
            enqueue(e, receiver);
        } else {
            received(receiver, 0, MessageInfo(0), recv_source::NOTHING);
        }
    }
}

/// Complete a receive with a signal from the bound notification.
///
/// # Safety
/// `receiver` must be a live TCB, not queued anywhere.
pub unsafe fn deliver_signal(receiver: *mut Tcb, bits: usize) {
    // SAFETY: per the caller's guarantee.
    unsafe { received(receiver, bits, MessageInfo(0), recv_source::NOTIFICATION) };
}

/// A signal arrived on `receiver`'s bound notification while it waits in
/// RECV: take it out of the endpoint's queue and wake it with the bits.
///
/// # Safety
/// `receiver` must be live and blocked on receive.
pub unsafe fn wake_bound(receiver: *mut Tcb, bits: usize) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        cancel(receiver);
        (*receiver).state = ThreadState::Inactive;
        deliver_signal(receiver, bits);
        sched::make_runnable(receiver);
    }
}

/// REPLY by `replier` through `reply`: hand the replier's message to the
/// waiting caller and wake it. Nothing happens if no caller waits.
///
/// # Safety
/// Both must be live.
pub unsafe fn reply(reply: *mut Reply, replier: *mut Tcb) {
    // SAFETY: per the caller's guarantee; a linked caller is live.
    unsafe {
        let caller = core::mem::replace(&mut (*reply).caller, ptr::null_mut());
        if caller.is_null() {
            return;
        }

        (*caller).blocked_on = 0;
        if (*caller).fault.is_some() {
            let label = MessageInfo((*replier).context.arg(INFO)).label();
            crate::fault::answered(caller, label);
            return;
        }
        transfer(replier, caller, 0, (*reply).grant);
        sched::make_runnable(caller);
    }
}

/// Take `tcb` out of the queue of the endpoint it is blocked on (sending or
/// receiving), and take back any reply object it had lent.
///
/// # Safety
/// `tcb` must be live and blocked on send or receive.
pub unsafe fn cancel(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        let e = &mut *((*tcb).blocked_on as *mut Endpoint);
        dequeue(e, tcb);
        let reply = core::mem::replace(&mut (*tcb).ipc_reply, ptr::null_mut());
        if !reply.is_null() {
            (*reply).receiver = ptr::null_mut();
        }
    }
}

/// A caller blocked on reply stops waiting: unlink it from the reply
/// object, so a later REPLY finds nobody.
///
/// # Safety
/// `tcb` must be live and blocked on reply.
pub unsafe fn cancel_reply(tcb: *mut Tcb) {
    // SAFETY: per the caller's guarantee.
    unsafe {
        let reply = (*tcb).blocked_on as *mut Reply;
        (*reply).caller = ptr::null_mut();
        (*tcb).blocked_on = 0;
    }
}

/// One step of deleting the last capability to `ep` (`cspace::close`): the
/// first queued thread's system call is restarted, so it runs again, finds
/// the capability gone and fails. A thread delivering a fault re-runs the
/// faulting instruction instead. Returns whether threads are still queued.
///
/// # Safety
/// `ep` must be a live endpoint.
pub unsafe fn wake_first(ep: *mut Endpoint) -> bool {
    // SAFETY: per the caller's guarantee; queued TCBs are live.
    unsafe {
        let tcb = (*ep).head;
        if tcb.is_null() {
            return false;
        }

        cancel(tcb);
        (*tcb).state = ThreadState::Inactive;
        if !(*tcb).fault.take() {
            (*tcb).context.restart_syscall();
        }
        sched::make_runnable(tcb);
        !(*ep).head.is_null()
    }
}

/// The last capability to `reply` is gone: a caller waiting on it gets
/// NO_REPLY, and a receiver it is lent to loses it.
///
/// # Safety
/// `reply` must be a live reply object.
pub unsafe fn finalise_reply(reply: *mut Reply) {
    // SAFETY: per the caller's guarantee; linked TCBs are live.
    unsafe {
        let caller = core::mem::replace(&mut (*reply).caller, ptr::null_mut());
        if !caller.is_null() {
            (*caller).blocked_on = 0;
            (*caller).state = ThreadState::Inactive;
            if !(*caller).fault.take() {
                set_error(caller, error::NO_REPLY);
                sched::make_runnable(caller);
            }
        }

        let receiver = core::mem::replace(&mut (*reply).receiver, ptr::null_mut());
        if !receiver.is_null() {
            (*receiver).ipc_reply = ptr::null_mut();
        }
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
        // SAFETY: per the caller's guarantee.
        let e = unsafe { &*ep };
        if e.head.is_null() {
            assert!(
                e.tail.is_null(),
                "audit: endpoint {ep:p} has a tail but no head"
            );
            return;
        }

        let mut previous = ptr::null_mut();
        let mut thread = e.head;
        let mut state = None;
        let mut length = 0;
        while !thread.is_null() {
            let at = "audit: endpoint";
            let index = live_thread(ledger, thread, "an endpoint queue");
            ledger.entries()[index].waits += 1;

            // SAFETY: a live thread.
            let t = unsafe { &*thread };
            let waiting = matches!(
                t.state,
                ThreadState::BlockedOnSend | ThreadState::BlockedOnReceive
            );
            assert!(
                waiting,
                "{at} {ep:p} queues {thread:p}, which isn't sending or receiving"
            );
            let first = *state.get_or_insert(t.state);
            assert!(
                t.state == first,
                "{at} {ep:p} queues senders and receivers together"
            );
            assert!(
                t.blocked_on == ep as usize,
                "{at} {ep:p} queues {thread:p}, blocked elsewhere"
            );
            assert!(
                t.ipc_prev == previous,
                "{at} {ep:p}: {thread:p} doesn't link back"
            );

            length += 1;
            assert!(
                length <= MAX_QUEUE,
                "{at} {ep:p}'s queue is a cycle or too long"
            );
            previous = thread;
            thread = t.ipc_next;
        }
        assert!(e.tail == previous, "audit: endpoint {ep:p}'s tail is wrong");
    }

    /// Check `reply`'s links: its caller waits for a reply through it, and
    /// the receiver it is lent to waits to receive with it.
    ///
    /// # Safety
    /// `reply` must be a live reply object.
    pub unsafe fn reply(reply: *mut Reply, ledger: &Ledger) {
        // SAFETY: per the caller's guarantee; the threads are checked live
        // before they are read.
        unsafe {
            let r = &*reply;

            if !r.caller.is_null() {
                live_thread(ledger, r.caller, "a reply object's caller");
                let c = &*r.caller;
                let waiting = c.state == ThreadState::BlockedOnReply;
                let at = "audit: reply object";
                assert!(waiting, "{at} {reply:p}'s caller isn't waiting for a reply");
                assert!(
                    c.blocked_on == reply as usize,
                    "{at} {reply:p}'s caller waits elsewhere"
                );
            }

            if !r.receiver.is_null() {
                live_thread(ledger, r.receiver, "a reply object's receiver");
                let receiver = &*r.receiver;
                let at = "audit: reply object";
                let receiving = receiver.state == ThreadState::BlockedOnReceive;
                assert!(
                    receiving,
                    "{at} {reply:p} is lent to a thread that isn't receiving"
                );
                assert!(
                    receiver.ipc_reply == reply,
                    "{at} {reply:p}'s receiver holds another"
                );
            }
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

fn enqueue(e: &mut Endpoint, tcb: *mut Tcb) {
    // SAFETY: tcb is live and in no queue; the tail is live.
    unsafe {
        (*tcb).ipc_prev = e.tail;
        (*tcb).ipc_next = ptr::null_mut();
        if e.tail.is_null() {
            e.head = tcb;
        } else {
            (*e.tail).ipc_next = tcb;
        }
        e.tail = tcb;
    }
}

fn dequeue(e: &mut Endpoint, tcb: *mut Tcb) {
    // SAFETY: tcb is in e's queue; its neighbours are live.
    unsafe {
        let t = &mut *tcb;
        match t.ipc_prev.is_null() {
            true => e.head = t.ipc_next,
            false => (*t.ipc_prev).ipc_next = t.ipc_next,
        }
        match t.ipc_next.is_null() {
            true => e.tail = t.ipc_prev,
            false => (*t.ipc_next).ipc_prev = t.ipc_prev,
        }
        t.ipc_next = ptr::null_mut();
        t.ipc_prev = ptr::null_mut();
        t.blocked_on = 0;
    }
}
