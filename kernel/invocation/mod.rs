//! Invoking kernel objects: what happens when a thread makes the `CALL`
//! system call on a capability to a kernel object rather than to an
//! endpoint (`syscall.rs` tells the two apart).
//!
//! The kernel finds the capability in the caller's capability space, then
//! hands the call to the module for that object type, which reads the
//! message's label as the operation (`sap_abi::label`) and its words and
//! extra capabilities as the arguments (`sap_abi::args`), and carries it
//! out. The reply goes back in the caller's registers: an error code as its
//! label and any results as message words.
//!
//! - `cnode`: copy, move, delete, revoke and identify capabilities.
//! - `untyped`: make new kernel objects out of untyped memory.
//! - `tcb`: configure and control threads.
//! - `interrupt`: receive interrupts from devices.
//! - `timer`: be signalled at a set time.
//! - Page tables, frames and ASID pools are in `crate::vspace`.
//!
//! Operations follow seL4's invocations of the same name.
//!
//! Most change capabilities, which one CPU does at a time (`slots::Writer`).

mod cnode;
mod interrupt;
mod tcb;
mod timer;
mod untyped;

use sap_abi::message::{MAX_EXTRA_CAPS, MESSAGE_REGISTERS, MessageInfo};
use sap_abi::syscall::register::ipc::{CAPABILITY, INFO, message_register};
use sap_abi::{error, label, message::IpcBuffer, rights};

use crate::arch::UserContext;
use crate::cap::Cap;
use crate::cspace::{self, LookupError};
use crate::slots::{Slot, Writer};
use crate::thread::{self, Tcb};

/// An invocation's result: the number of result words, or an error code.
pub type Result<T = usize> = core::result::Result<T, usize>;

/// Not an error code the caller sees: the invocation stopped at a
/// preemption point, and the call is restarted to go on.
const PREEMPTED: usize = usize::MAX;

impl From<crate::preempt::Preempted> for usize {
    fn from(_: crate::preempt::Preempted) -> usize {
        PREEMPTED
    }
}

impl From<LookupError> for usize {
    fn from(_: LookupError) -> usize {
        error::FAILED_LOOKUP
    }
}

/// The message of an invocation: words in the caller's registers, then its
/// IPC buffer.
///
/// The registers are reached through a raw pointer, one access at a time:
/// an invocation can act on the calling thread itself (suspend it, change
/// its priority, delete its last capability), and that code reaches the
/// same TCB through other pointers, so no reference to the registers may
/// live across the handler.
pub struct Message {
    info: MessageInfo,
    /// The caller's saved registers, inside its TCB.
    context: *mut UserContext,
    /// The calling thread.
    pub tcb: *const Tcb,
}

impl Message {
    pub fn label(&self) -> usize {
        self.info.label()
    }

    /// Set result word `i` to `value`, a number the size of an address.
    pub fn set_result(&mut self, i: usize, value: usize) -> Result<()> {
        self.set_word(i, value as u64)
    }

    /// Set result word `i`: in a register, or the caller's IPC buffer.
    pub fn set_word(&mut self, i: usize, value: u64) -> Result<()> {
        if i < MESSAGE_REGISTERS {
            // SAFETY: the caller's TCB is live (`call`); the reference the
            // call makes to its registers lasts this one write.
            unsafe { (*self.context).set_word(message_register(i), value) };
            return Ok(());
        }

        let buffer = self.ipc_buffer().ok_or(error::INVALID_ARGUMENT)?;
        // SAFETY: the buffer is a kernel-mapped frame the caller holds;
        // nothing else refers to it during the invocation.
        unsafe { (*buffer).msg[i] = value };
        Ok(())
    }

    /// Message word `i`, which is an address, a slot's number or a count. RANGE_ERROR
    /// if it is larger than any of this machine's.
    pub fn word(&self, i: usize) -> Result {
        usize::try_from(self.wide_word(i)?).map_err(|_| error::RANGE_ERROR)
    }

    /// Message word `i` in full, or TRUNCATED_MESSAGE if the message is shorter.
    pub fn wide_word(&self, i: usize) -> Result<u64> {
        if i >= self.info.length() {
            return Err(error::TRUNCATED_MESSAGE);
        }
        if i < MESSAGE_REGISTERS {
            // SAFETY: as in `set_result`, for one read.
            return Ok(unsafe { (*self.context).word(message_register(i)) });
        }

        let buffer = self.ipc_buffer().ok_or(error::TRUNCATED_MESSAGE)?;
        // SAFETY: as in `set_result`, for one read.
        Ok(unsafe { (*buffer).msg[i] })
    }

    /// The slot and capability that extra capability `i` names, or
    /// TRUNCATED_MESSAGE if the message has fewer.
    pub fn extra_cap(&self, i: usize) -> Result<(*mut Slot, Cap)> {
        if i >= self.info.extra_caps() || i >= MAX_EXTRA_CAPS {
            return Err(error::TRUNCATED_MESSAGE);
        }

        let buffer = self.ipc_buffer().ok_or(error::TRUNCATED_MESSAGE)?;
        // SAFETY: as in `set_result`, for one read.
        let cptr = unsafe { (*buffer).caps[i] };
        let cptr = usize::try_from(cptr).map_err(|_| error::FAILED_LOOKUP)?;
        // SAFETY: the caller's TCB is live (`call`); one field.
        let root = unsafe { thread::cspace(self.tcb) };
        Ok(cspace::lookup_cap(root, cptr)?)
    }

    /// Extra capability `i`, or none if the message has fewer: for
    /// optional arguments.
    pub fn optional_cap(&self, i: usize) -> Result<Option<(*mut Slot, Cap)>> {
        if self.info.extra_caps() > i {
            Ok(Some(self.extra_cap(i)?))
        } else {
            Ok(None)
        }
    }

    /// The caller's IPC buffer, if it has a valid one.
    fn ipc_buffer(&self) -> Option<*mut IpcBuffer> {
        // SAFETY: the caller's TCB is live (`call`).
        unsafe { thread::ipc_buffer_ptr(self.tcb) }
    }

    /// Answer the invocation: no badge, and the reply's message info.
    fn answer(&mut self, info: MessageInfo) {
        // SAFETY: as in `set_result`, for each write.
        unsafe {
            (*self.context).set_result(CAPABILITY, 0);
            (*self.context).set_result(INFO, info.to_register());
        }
    }

    /// Run the call again when the thread next runs.
    fn restart(&mut self) {
        // SAFETY: as in `set_result`.
        unsafe { (*self.context).restart_syscall() };
    }
}

/// Handle `CALL` on a kernel object from the running thread `tcb`: look the
/// capability up, invoke it, and write the reply into `tcb`'s registers (or
/// arrange for the call to run again if it was preempted).
///
/// # Safety
/// `tcb` must be the live, running current thread, and no reference to its
/// registers may be live: the invocation reaches them through `tcb`.
pub unsafe fn call(tcb: *mut Tcb) {
    // SAFETY: the TCB is live (caller's guarantee); this only takes the
    // address of its registers.
    let context = unsafe { &raw mut (*tcb).context };
    // SAFETY: as above, for one read each.
    let cptr = unsafe { (*context).arg(CAPABILITY) };
    // SAFETY: as above.
    let info = MessageInfo::from_register(unsafe { (*context).arg(INFO) });

    // Before anything is looked up.
    let mut _writer = None;
    if needs_writer(info.label()) {
        _writer = Writer::begin();
        if _writer.is_none() {
            return;
        }
    }
    // SAFETY: the TCB is live; one field.
    let root = unsafe { thread::cspace(tcb) };

    let mut message = Message { info, context, tcb };
    let reply = match cspace::lookup_cap(root, cptr) {
        // SAFETY: lookup returns the live slot holding the capability.
        Ok((slot, cap)) => unsafe { invoke(slot, cap, &mut message) },
        Err(e) => Err(e.into()),
    };

    // Stopped at a preemption point: run the call again when the thread
    // next runs, and it goes on.
    if reply == Err(PREEMPTED) {
        message.restart();
        return;
    }

    let info = match reply {
        Ok(results) => MessageInfo::new(error::OK, 0, results),
        Err(code) => MessageInfo::new(code, 0, 0),
    };
    message.answer(info);
}

/// Whether the operation `label` needs the lock on capabilities (`slots::Writer`): all
/// do but those that only read capabilities or use what one names, which has a lock of
/// its own if it needs one.
fn needs_writer(label: usize) -> bool {
    !matches!(
        label,
        label::CNODE_READ_BADGE
            | label::FRAME_GET_ADDRESS
            | label::INTERRUPT_ACKNOWLEDGE
            | label::TIMER_ARM
            | label::TIMER_DISARM
    )
}

/// Extra capability `i`, and its slot, if it is a notification capability that
/// may signal: what an interrupt line or a timer is given to signal.
fn signaller(message: &Message, i: usize) -> Result<(*mut Slot, Cap)> {
    let (slot, cap) = message.extra_cap(i)?;
    match cap {
        Cap::Notification { rights, .. } if rights as usize & rights::WRITE != 0 => Ok((slot, cap)),
        _ => Err(error::INVALID_CAPABILITY),
    }
}

/// Hand the invocation of `cap` to the module for its object type.
///
/// `cap` is a copy of the capability in `slot`, taken at lookup, for
/// choosing the operation. Handlers that change the capability in place
/// (retype moves an untyped region's waterline) get `slot` and read the
/// capability through it.
///
/// # Safety
/// `slot` must be the live slot holding `cap`.
unsafe fn invoke(slot: *mut Slot, cap: Cap, message: &mut Message) -> Result {
    match cap {
        Cap::CNode { .. } => cnode::invoke(cap, message),
        // SAFETY: `slot` holds this untyped capability (the contract).
        Cap::Untyped { .. } => unsafe { untyped::invoke(slot, message) },
        Cap::Thread { ptr } => tcb::invoke(ptr as *mut Tcb, message),
        // SAFETY: as above, for the interrupt control capability.
        Cap::InterruptControl => unsafe { interrupt::control(slot, message) },
        Cap::InterruptHandler { line } => interrupt::handler(line, message),
        // SAFETY: a timer capability names a live timer.
        Cap::Timer { ptr } => unsafe { timer::invoke(ptr as *mut _, message) },
        // SAFETY: as above, for the capability to a page table, a frame or an ASID pool.
        Cap::Vspace(a) => unsafe { crate::vspace::invoke(slot, a, message) },
        _ => Err(error::ILLEGAL_OPERATION),
    }
}
