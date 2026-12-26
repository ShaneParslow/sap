//! Delivering user faults to fault handlers over IPC, as seL4 does.
//!
//! A thread that faults makes an implicit CALL to the endpoint in its fault
//! slot. The message is built from the recorded fault, not from the
//! thread's registers, and the handler's reply doesn't write them: label 0
//! resumes the thread at the faulting instruction, anything else leaves it
//! suspended. A thread without a handler is suspended; if it is the root
//! task, which has nobody to report to, the boot ends with a failure.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_abi::message::MessageInfo;
use sap_abi::{fault, rights};

use crate::cap::Cap;
use crate::endpoint::{self, Endpoint, Rights};
use crate::thread::{FAULT_SLOT, Tcb, ThreadState};
use crate::{sched, slots};

/// A fault waiting to be delivered or answered. `kind` 0 means none.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Fault {
    pub kind: usize,
    pub pc: usize,
    pub address: usize,
    pub cause: usize,
}

impl Fault {
    pub fn is_some(&self) -> bool {
        self.kind != 0
    }

    /// Clear the fault; returns whether there was one.
    pub fn take(&mut self) -> bool {
        core::mem::take(self).is_some()
    }

    /// The fault as an IPC message: label and words.
    pub fn message(&self) -> (MessageInfo, [u64; fault::LENGTH]) {
        let mut words = [0; fault::LENGTH];
        words[fault::PC] = self.pc as u64;
        words[fault::ADDRESS] = self.address as u64;
        words[fault::CAUSE] = self.cause as u64;
        (MessageInfo::new(self.kind, 0, fault::LENGTH), words)
    }
}

/// The root task's TCB, which has no handler to report to.
static ROOT: AtomicUsize = AtomicUsize::new(0);

/// Record the root task's thread, whose fault ends the boot.
pub fn set_root(tcb: *mut Tcb) {
    ROOT.store(tcb as usize, Ordering::Relaxed);
}

/// The running thread `tcb` faulted: deliver it to its handler, or suspend
/// it if it has none.
///
/// # Safety
/// `tcb` must be the live, running thread, with no reference to its
/// registers live.
pub unsafe fn deliver(tcb: *mut Tcb, f: Fault) {
    // SAFETY: per the caller's guarantee; one field, read by value.
    let handler = unsafe { slots::cap_in(&raw const (*tcb).slots[FAULT_SLOT]) };
    let can_send = |r: u8| r as usize & rights::WRITE != 0;

    match handler {
        Cap::Endpoint { ptr, rights, badge } if can_send(rights) => {
            // SAFETY: `tcb` is live; one field.
            unsafe { (*tcb).fault = f };
            let none = Rights {
                grant: false,
                grant_reply: false,
            };
            let ep = ptr as *mut Endpoint;
            // SAFETY: an endpoint capability names a live endpoint; `tcb` is
            // the live, running thread with no reference to its registers.
            unsafe { endpoint::send(ep, tcb, badge, none, true, true) };
        }

        _ => {
            crate::warn!(
                "fault: thread {tcb:p} has no fault handler (kind {}, pc {:#x}, address {:#x}); \
                 suspending it",
                f.kind,
                f.pc,
                f.address
            );
            if tcb as usize == ROOT.load(Ordering::Relaxed) {
                crate::error!("fault: the root task faulted");
                crate::power::turn_off(true);
            }
            // SAFETY: `tcb` is the live, running thread.
            unsafe { sched::make_inactive(tcb) };
        }
    }
}

/// The handler answered `caller`'s fault with `label`: resume it at the
/// faulting instruction if 0, otherwise leave it suspended.
///
/// # Safety
/// `caller` must be live, waiting for its fault's reply, and on no queue, with
/// the lock of the reply object it waits on held.
pub unsafe fn answered(caller: *mut Tcb, label: usize) {
    // SAFETY: per the caller's guarantee; two fields.
    unsafe {
        (*caller).fault.take();
        (*caller).activity.set(ThreadState::Inactive, 0);
    }
    if label == 0 {
        // SAFETY: live and on no queue (caller's guarantee).
        unsafe { sched::make_runnable(caller) };
    }
}
