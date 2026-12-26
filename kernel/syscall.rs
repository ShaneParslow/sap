//! System calls from user mode. The architecture's trap handler passes the
//! calling thread; arguments and results are in its saved argument
//! registers, numbered by `UserContext::arg` and `set_result`.
//!
//! `CALL` on a kernel object invokes it (`invocation`); on an endpoint it
//! is IPC, like SEND, RECV, REPLY and REPLY_RECV (`crate::endpoint`). SIGNAL,
//! WAIT and POLL act on notifications (`notification.rs`).
//!
//! The registers are reached through the thread's TCB pointer, one access at
//! a time (`Caller`), never through a reference held across a call: the IPC
//! code also writes them through the TCB, the caller's and other threads'
//! alike.
//!
//! TODO: make the debug calls debug-build only once a userspace log service
//! exists (I6).

use sap_abi::error;
use sap_abi::rights::{GRANT, GRANT_REPLY, READ, WRITE};
use sap_abi::syscall::register::{ipc, notification as ntfn_reg, simple};
use sap_abi::syscall::{
    CALL, DEBUG_HALT, DEBUG_PUTCHAR, DRAIN_WRITES, NB_RECV, NB_SEND, POLL, RECV, REPLY, REPLY_RECV,
    SEND, SIGNAL, WAIT, YIELD,
};
use sap_abi::syscall::{halt, recv_source};

use crate::cap::Cap;
use crate::endpoint::{self, Endpoint, Reply};
use crate::notification::{self, Notification};
use crate::thread::Tcb;
use crate::{cspace, sched, thread};

/// Returned in the first result register for an unknown or unimplemented
/// call.
const ERROR_UNKNOWN: usize = usize::MAX;

/// The running thread whose system call is being handled. Its registers are
/// read and written through its TCB pointer, one access at a time.
#[derive(Clone, Copy)]
struct Caller(*mut Tcb);

impl Caller {
    /// # Safety
    /// `tcb` must be the live, running current thread, and stay so while the
    /// `Caller` is used, and no reference to its registers may be live
    /// meanwhile except for the length of one kernel function that reaches
    /// them through `tcb` itself.
    unsafe fn new(tcb: *mut Tcb) -> Caller {
        Caller(tcb)
    }

    fn tcb(self) -> *mut Tcb {
        self.0
    }

    /// Argument register `i`.
    fn arg(self, i: usize) -> usize {
        // SAFETY: the TCB is live and nothing else refers to its registers
        // (`new`); the reference the call makes lasts this one read.
        unsafe { (*self.0).context.arg(i) }
    }

    /// Set result register `i`.
    fn set_result(self, i: usize, value: usize) {
        // SAFETY: as in `arg`, for this one write.
        unsafe { (*self.0).context.set_result(i, value) };
    }

    /// Set the 64-bit word at result register `i`.
    fn set_word(self, i: usize, word: u64) {
        // SAFETY: as in `arg`, for this one write.
        unsafe { (*self.0).context.set_word(i, word) };
    }

    /// The call's number.
    fn number(self) -> usize {
        // SAFETY: as in `arg`.
        unsafe { (*self.0).context.syscall_number() }
    }

    /// The root of the thread's capability space.
    fn cspace(self) -> Cap {
        // SAFETY: the TCB is live (`new`); one field.
        unsafe { thread::cspace(self.0) }
    }
}

/// Carry out the system call the running thread `tcb` made, leaving its
/// results in `tcb`'s registers, or blocking it until they arrive.
///
/// # Safety
/// `tcb` must be the live, running current thread, and no reference to its
/// registers may be live: everything here reaches them through `tcb`.
pub unsafe fn handle(tcb: *mut Tcb) {
    // SAFETY: exactly this function's own guarantee.
    let caller = unsafe { Caller::new(tcb) };
    let number = caller.number();
    let argument = caller.arg(simple::ARGUMENT);

    match number {
        DEBUG_PUTCHAR => crate::arch::console_write(&[argument as u8]),

        DEBUG_HALT if argument == halt::RESTART => {
            crate::info!("restarted by user");
            crate::power::restart()
        }

        DEBUG_HALT => {
            let failure = argument != halt::SUCCESS;
            let outcome = if failure { "failure" } else { "success" };
            crate::info!("halted by user ({outcome})");
            crate::power::turn_off(failure)
        }

        YIELD => sched::yield_current(),
        DRAIN_WRITES => crate::arch::drain_writes(),
        CALL if is_endpoint(caller, caller.arg(ipc::CAPABILITY)) => ipc(CALL, caller),

        CALL => {
            // SAFETY: the caller is the live current thread and nothing
            // refers to its registers (this function's guarantee).
            unsafe { crate::invocation::call(caller.tcb()) };
        }

        SEND | NB_SEND | RECV | NB_RECV | REPLY | REPLY_RECV => ipc(number, caller),
        SIGNAL | WAIT | POLL => notification_call(number, caller),

        unknown => {
            crate::warn!("syscall: unknown or unimplemented call {unknown:#x}");
            caller.set_result(simple::RESULT, ERROR_UNKNOWN);
        }
    }
}

/// SIGNAL, WAIT and POLL. Results: `a0` = badge bits, `a1` = error code;
/// for POLL, `a2` = whether a signal was pending.
fn notification_call(number: usize, caller: Caller) {
    let cptr = caller.arg(ntfn_reg::CAPABILITY);
    let Ok((_, cap)) = cspace::lookup_cap(caller.cspace(), cptr) else {
        return fail(caller, error::FAILED_LOOKUP);
    };
    let Cap::Notification {
        ptr,
        rights: cap_rights,
        badge,
    } = cap
    else {
        return fail(caller, error::INVALID_CAPABILITY);
    };

    let needed = if number == SIGNAL { WRITE } else { READ };
    if cap_rights as usize & needed == 0 {
        return fail(caller, error::INVALID_CAPABILITY);
    }

    let ntfn = ptr as *mut Notification;
    match number {
        SIGNAL => {
            // SAFETY: a notification capability names a live notification.
            unsafe { notification::signal(ntfn, badge) };
            caller.set_word(ntfn_reg::BITS, 0);
        }

        WAIT => {
            // SAFETY: the notification is live (as above); the caller is the
            // live, running thread (`Caller`).
            let pending = unsafe { notification::wait(ntfn, caller.tcb()) };
            match pending {
                Some(bits) => caller.set_word(ntfn_reg::BITS, bits),
                // Blocked: the results arrive when a signal wakes it.
                None => return,
            }
        }

        _ => {
            // SAFETY: the notification is live (as above).
            let pending = unsafe { notification::poll(ntfn) };
            caller.set_word(ntfn_reg::BITS, pending.unwrap_or(0));
            caller.set_result(ntfn_reg::PENDING, pending.is_some() as usize);
        }
    }
    caller.set_result(ntfn_reg::ERROR, error::OK);
}

/// End a notification call with error `code`.
fn fail(caller: Caller, code: usize) {
    caller.set_word(ntfn_reg::BITS, 0);
    caller.set_result(ntfn_reg::ERROR, code);
}

/// Whether `cptr` names an endpoint in the caller's space.
fn is_endpoint(caller: Caller, cptr: usize) -> bool {
    let found = cspace::lookup_cap(caller.cspace(), cptr);
    matches!(found, Ok((_, Cap::Endpoint { .. })))
}

/// End an IPC call with error `code`: nothing received.
fn ipc_fail(caller: Caller, code: usize) {
    caller.set_result(ipc::SOURCE, recv_source::NOTHING);
    // SAFETY: the caller's TCB is live and nothing refers to its registers
    // (`Caller`).
    unsafe { endpoint::set_error(caller.tcb(), code) };
}

/// Endpoint IPC: CALL (on an endpoint), SEND, NB_SEND, RECV, NB_RECV, REPLY,
/// REPLY_RECV. `a0` = endpoint, `a6` = reply object (0 for none); results,
/// including the `a7` error code, are written by `crate::endpoint`.
fn ipc(number: usize, caller: Caller) {
    let ep_cptr = caller.arg(ipc::CAPABILITY);
    let reply_cptr = caller.arg(ipc::REPLY);
    let root = caller.cspace();
    let tcb = caller.tcb();

    // The reply object, for the calls that take one.
    let mut reply: *mut Reply = core::ptr::null_mut();
    let takes_reply = matches!(number, RECV | NB_RECV | REPLY | REPLY_RECV);
    if takes_reply && reply_cptr != 0 {
        match cspace::lookup_cap(root, reply_cptr) {
            Ok((_, Cap::Reply { ptr })) => reply = ptr as *mut Reply,
            Ok(_) => return ipc_fail(caller, error::INVALID_CAPABILITY),
            Err(_) => return ipc_fail(caller, error::FAILED_LOOKUP),
        }
    }

    if matches!(number, REPLY | REPLY_RECV) && !reply.is_null() {
        // SAFETY: a reply capability names a live reply object; the caller
        // is the live, running thread with no reference to its registers
        // live (`Caller`).
        unsafe { endpoint::reply::answer(reply, tcb) };
    }
    if number == REPLY {
        // SAFETY: as above.
        unsafe { endpoint::set_error(tcb, error::OK) };
        return;
    }

    let Ok((_, cap)) = cspace::lookup_cap(root, ep_cptr) else {
        return ipc_fail(caller, error::FAILED_LOOKUP);
    };
    let Cap::Endpoint {
        ptr,
        rights: cap_rights,
        badge,
    } = cap
    else {
        return ipc_fail(caller, error::INVALID_CAPABILITY);
    };

    let cap_rights = cap_rights as usize;
    let receiving = matches!(number, RECV | NB_RECV | REPLY_RECV);
    let needed = if receiving { READ } else { WRITE };
    if cap_rights & needed == 0 {
        return ipc_fail(caller, error::INVALID_CAPABILITY);
    }

    let ep = ptr as *mut Endpoint;
    if receiving {
        // SAFETY: an endpoint capability names a live endpoint; the reply
        // object is null or live (looked up above); the caller is the live,
        // running thread with no reference to its registers live.
        unsafe { endpoint::recv(ep, tcb, reply, number != NB_RECV) };
    } else {
        let grants = endpoint::Rights {
            grant: cap_rights & GRANT != 0,
            grant_reply: cap_rights & GRANT_REPLY != 0,
        };
        let call = number == CALL;
        let blocking = number == SEND;
        // SAFETY: as above, for the endpoint and the caller.
        unsafe { endpoint::send(ep, tcb, badge, grants, call, blocking) };
    }
}
