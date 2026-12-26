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
//! the caller's TCB (what it waits on) do. The functions here keep both ends of
//! those links; `send` and `recv` (`super`) decide when.
//!
//! Both ends of a link change only with the object's lock (`LockedReply`),
//! which also protects the registers of a caller that waits.

use core::ptr;
use core::sync::atomic::Ordering;

use sap_abi::error;
use sap_abi::message::MessageInfo;
use sap_abi::syscall::register::ipc::INFO;

use super::transfer::{set_error, transfer};
use crate::lock::{Held, Lock, rank};
use crate::sched;
use crate::thread::{Tcb, ThreadState};

/// log2 of a reply object's size in memory.
pub const REPLY_BITS: usize = 5;

/// A reply object, a kernel object holding one caller's wait for an answer.
#[repr(C)]
pub struct Reply {
    lock: Lock<{ rank::REPLY }>,
    /// Whether the last capability to it is gone.
    is_dead: bool,
    /// Whether the answer may carry capabilities: the caller's capability
    /// had GRANT_REPLY.
    grant: bool,
    /// The caller waiting for an answer through this object, or null.
    pub(super) caller: *mut Tcb,
    /// The receiver this object is lent to while it waits in RECV, or null.
    pub(super) receiver: *mut Tcb,
}

const _: () = assert!(core::mem::size_of::<Reply>() <= 1 << REPLY_BITS);

/// A live reply object and its lock, held until this is dropped.
pub(super) struct LockedReply {
    reply: *mut Reply,
    _held: Held<'static>,
}

impl LockedReply {
    /// Take the lock of `reply`.
    ///
    /// # Safety
    /// `reply` must be a live reply object, and stay one while this is held.
    pub(super) unsafe fn hold(reply: *mut Reply) -> LockedReply {
        // SAFETY: `reply` is live (caller's guarantee); a reference to the lock
        // alone, which is only ever used by shared ones.
        let lock = unsafe { &(*reply).lock };
        LockedReply {
            reply,
            _held: lock.hold(),
        }
    }

    /// The object's address, which a caller waits on.
    pub(super) fn address(&self) -> usize {
        self.reply as usize
    }

    /// Whether its last capability was deleted since it was looked up.
    pub(super) fn is_dead(&self) -> bool {
        // SAFETY: the object is live and locked; one field.
        unsafe { (*self.reply).is_dead }
    }

    /// Whether it is lent to a receiver or holds a waiting caller. Lending
    /// it again would strand that caller, or, if another receiver waits with
    /// it, the caller of whichever message reaches that receiver second.
    pub(super) fn in_use(&self) -> bool {
        // SAFETY: the object is live and locked; two fields, read by value.
        let (caller, receiver) = unsafe { ((*self.reply).caller, (*self.reply).receiver) };
        !caller.is_null() || !receiver.is_null()
    }

    /// Lend it to `receiver`, which waits for a message.
    ///
    /// # Safety
    /// It must not be in use, and `receiver` be a live TCB holding none, whose
    /// endpoint's lock is held.
    pub(super) unsafe fn lend(&self, receiver: *mut Tcb) {
        // SAFETY: both are live (caller's guarantee); one field each.
        unsafe {
            (*self.reply).receiver = receiver;
            (*receiver).ipc_reply.store(self.reply, Ordering::Relaxed);
        }
    }

    /// Take it back from `receiver`, which it is lent to, as that stops
    /// waiting.
    ///
    /// # Safety
    /// `receiver` must be the live TCB that it is lent to.
    pub(super) unsafe fn take_back(&self, receiver: *mut Tcb) {
        // SAFETY: both are live (caller's guarantee); one field each.
        unsafe {
            (*self.reply).receiver = ptr::null_mut();
            (*receiver)
                .ipc_reply
                .store(ptr::null_mut(), Ordering::Relaxed);
        }
    }

    /// Make it the way to answer `caller`, whose CALL was just delivered;
    /// `grant` is whether the answer may carry capabilities. The caller's own
    /// end of the link, that it is blocked on the object, is for `super` to set.
    ///
    /// # Safety
    /// It must not be in use, and `caller` be a live TCB that is blocked on it
    /// before its lock is given back.
    pub(super) unsafe fn link_caller(&self, caller: *mut Tcb, grant: bool) {
        // SAFETY: the object is live and locked; two fields.
        unsafe {
            (*self.reply).caller = caller;
            (*self.reply).grant = grant;
        }
    }
}

/// The reply object that `receiver`, waiting in RECV, has lent, if any.
///
/// # Safety
/// `receiver` must be a live TCB in the queue of an endpoint whose lock is
/// held.
pub(super) unsafe fn lent_by(receiver: *mut Tcb) -> Option<LockedReply> {
    // SAFETY: per the caller's guarantee; one field.
    let reply = unsafe { (*receiver).ipc_reply.load(Ordering::Relaxed) };
    if reply.is_null() {
        return None;
    }

    // SAFETY: it was lent a moment ago, and what this CPU found isn't reused
    // while it is in the kernel.
    let locked = unsafe { LockedReply::hold(reply) };
    // Its last capability may have been deleted before the lock was taken, which
    // took it from the receiver (`finalise`).
    // SAFETY: live and locked; one field.
    let is_lent = unsafe { (*reply).receiver } == receiver;
    is_lent.then_some(locked)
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
    // SAFETY: `reply` is live (caller's guarantee).
    let _locked = unsafe { LockedReply::hold(reply) };
    // SAFETY: as above; one field.
    let caller = unsafe { ptr::replace(&raw mut (*reply).caller, ptr::null_mut()) };
    if caller.is_null() {
        return;
    }

    // The caller waits for the reply, so it isn't the replier.
    // SAFETY: a reply object's caller is live; one field.
    let faulted = unsafe { (*caller).fault.is_some() };
    if faulted {
        // SAFETY: `replier` is live, its registers referred to by nothing
        // else; one read.
        let label = MessageInfo::from_register(unsafe { (*replier).context.arg(INFO) }).label();
        // SAFETY: the caller is live, waiting for its fault's reply with the
        // lock of what it waits on held, and on no queue.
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

/// Stop `tcb` waiting for an answer through `reply`, as when it is suspended
/// or deleted: unlink it from the object, so a later REPLY finds nobody, and
/// leave it inactive. Returns false, with nothing done, if it doesn't wait
/// there any more.
///
/// # Safety
/// `tcb` must be a live TCB that was found blocked on `reply`, and `reply`
/// a live reply object.
pub unsafe fn cancel(tcb: *mut Tcb, reply: *mut Reply) -> bool {
    // SAFETY: `reply` is live (caller's guarantee).
    let locked = unsafe { LockedReply::hold(reply) };
    // SAFETY: `tcb` is live; one field.
    let activity = unsafe { &(*tcb).activity };
    if activity.get() != (ThreadState::BlockedOnReply, locked.address()) {
        return false;
    }

    // SAFETY: `reply` is live and locked; one field.
    unsafe { (*reply).caller = ptr::null_mut() };
    activity.set(ThreadState::Inactive, 0);
    true
}

/// Unlink `reply` from every thread before its memory can be reused, when
/// the last capability to it is deleted: a caller waiting on it continues
/// with the error NO_REPLY (one that faulted stays stopped), and a receiver
/// it is lent to waits on without it.
///
/// # Safety
/// `reply` must be a live reply object.
pub unsafe fn finalise(reply: *mut Reply) {
    // SAFETY: per the caller's guarantee.
    let locked = unsafe { LockedReply::hold(reply) };
    // SAFETY: live and locked; one field.
    unsafe { (*reply).is_dead = true };

    // SAFETY: as above; one field.
    let caller = unsafe { ptr::replace(&raw mut (*reply).caller, ptr::null_mut()) };
    if !caller.is_null() {
        // A reply object's caller is live and blocked on it, so on no queue
        // and nothing refers to its registers.
        // SAFETY: as above; one field.
        let faulted = unsafe { (*caller).fault.take() };
        if faulted {
            // SAFETY: as above; one field.
            unsafe { (*caller).activity.set(ThreadState::Inactive, 0) };
        } else {
            // SAFETY: as above.
            unsafe { set_error(caller, error::NO_REPLY) };
            // SAFETY: as above.
            unsafe { sched::make_runnable(caller) };
        }
    }

    // SAFETY: `reply` is live and locked; one field.
    let receiver = unsafe { (*reply).receiver };
    if !receiver.is_null() {
        // SAFETY: the receiver it is lent to is live.
        unsafe { locked.take_back(receiver) };
    }
}
