//! Invoking a thread capability: configure a thread (the spaces it runs
//! in, its IPC buffer, its fault handler, its bound notification), read and
//! write its registers, start and stop it, and set its priority and its CPU.

use sap_abi::args::{
    tcb_bind_notification, tcb_configure, tcb_read_registers, tcb_set_cpu, tcb_set_fault_handler,
    tcb_set_priority, tcb_write_registers,
};
use sap_abi::{error, label, reg, rights};

use super::{Message, Result};
use crate::arch::UserContext;
use crate::cap::Cap;
use crate::notification::{self, Notification};
use crate::slots;
use crate::thread::{self, Tcb};

/// Invoke the thread capability naming `target`, which may be the caller's
/// own thread. Its registers are only touched when it isn't (seL4 refuses
/// those operations on the calling thread too). Every operation reaches
/// `target` through its raw pointer, field by field, so acting on the
/// caller itself never overlaps `m`'s access to the caller's registers.
pub fn invoke(target: *mut Tcb, m: &mut Message) -> Result {
    let is_caller = core::ptr::eq(target, m.tcb);
    match m.label() {
        label::TCB_CONFIGURE => configure(target, m),

        label::TCB_WRITE_REGISTERS => {
            if is_caller {
                return Err(error::ILLEGAL_OPERATION);
            }
            write_registers(target, m)
        }

        label::TCB_READ_REGISTERS => {
            if is_caller {
                return Err(error::ILLEGAL_OPERATION);
            }
            read_registers(target, m)
        }

        label::TCB_RESUME => {
            // SAFETY: a thread capability names a live TCB.
            unsafe { thread::resume(target) };
            Ok(0)
        }

        label::TCB_SUSPEND => {
            // SAFETY: as above.
            unsafe { thread::suspend(target) };
            Ok(0)
        }

        label::TCB_BIND_NOTIFICATION => bind_notification(target, m),
        label::TCB_SET_FAULT_HANDLER => set_fault_handler(target, m),

        label::TCB_UNBIND_NOTIFICATION => {
            // SAFETY: as above.
            unsafe { notification::unbind(target) };
            Ok(0)
        }

        op @ (label::TCB_SET_PRIORITY | label::TCB_SET_MC_PRIORITY) => set_priority(op, target, m),

        label::TCB_SET_CPU => {
            // Its registers get this call's answer.
            if is_caller {
                return Err(error::ILLEGAL_OPERATION);
            }
            set_cpu(target, m)
        }

        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// TCB_CONFIGURE: give `target` copies of the root CNode and root page
/// table it runs with, and of the frame holding its IPC buffer (optional),
/// at the address the message gives (`sap_abi::args::tcb_configure`). The
/// old copies are deleted.
fn configure(target: *mut Tcb, m: &mut Message) -> Result {
    use tcb_configure::{CSPACE_CAP, IPC_BUFFER, IPC_BUFFER_CAP, VSPACE_CAP};

    let buffer_va = m.word(IPC_BUFFER)?;
    let cspace = m.extra_cap(CSPACE_CAP)?;
    let vspace = m.extra_cap(VSPACE_CAP)?;
    let buffer = m.optional_cap(IPC_BUFFER_CAP)?;

    if !cspace.1.is_space() || !crate::vspace::is_root(vspace.1) {
        return Err(error::INVALID_CAPABILITY);
    }
    if let Some((_, frame)) = buffer {
        crate::vspace::ipc_buffer_address(frame, buffer_va)?;
    }

    // Everything is checked; now replace the thread's copies.
    let sources = [
        (thread::CSPACE_ROOT_SLOT, Some(cspace)),
        (thread::VSPACE_ROOT_SLOT, Some(vspace)),
        (thread::IPC_BUFFER_SLOT, buffer),
    ];
    for (index, source) in sources {
        // SAFETY: a thread capability names a live TCB; this only takes
        // the address of one of its slots.
        let dest = unsafe { &raw mut (*target).slots[index] };
        // SAFETY: a slot of a live TCB is a live slot.
        unsafe { slots::delete(dest) }?;

        if let Some((src, cap)) = source {
            // SAFETY: `src` is a live slot holding `cap` (`extra_cap`).
            let copy = unsafe { slots::derive(src, cap) }?;
            // SAFETY: both are live slots; `dest` was just emptied.
            unsafe { slots::insert_derived(copy, src, dest) };
        }
    }

    let buffer_va = if buffer.is_some() { buffer_va } else { 0 };
    // SAFETY: the TCB is live; one field.
    unsafe { (*target).ipc_buffer = buffer_va };
    Ok(0)
}

/// TCB_WRITE_REGISTERS on another thread: set the registers the message
/// carries, in `reg` order, and resume the thread if asked
/// (`sap_abi::args::tcb_write_registers`).
fn write_registers(target: *mut Tcb, m: &mut Message) -> Result {
    use tcb_write_registers::{COUNT, FIRST_REGISTER, FLAGS, RESUME};

    let flags = m.word(FLAGS)?;
    let count = m.word(COUNT)?;
    if count > reg::COUNT {
        return Err(error::RANGE_ERROR);
    }
    let mut values = [0; reg::COUNT];
    for (i, v) in values.iter_mut().enumerate().take(count) {
        *v = m.word(FIRST_REGISTER + i)?;
    }

    let write = |context: *mut UserContext| {
        for (i, value) in values.iter().enumerate().take(count) {
            // SAFETY: the registers of a live TCB, which are this call's to use
            // (`with_registers`); one write.
            unsafe { (*context).set_user_reg(i, *value) };
        }
        // SAFETY: as above.
        unsafe { (*context).reset_status() };
    };
    // SAFETY: a live TCB other than the caller (checked in `invoke`), and the lock on
    // capabilities is held for an invocation of a thread.
    unsafe { thread::with_registers(target, write) };

    if flags & RESUME != 0 {
        // SAFETY: a thread capability names a live TCB.
        unsafe { thread::resume(target) };
    }
    Ok(0)
}

/// TCB_READ_REGISTERS on another thread: its first registers, as many as
/// asked, in `reg` order, as result words.
fn read_registers(target: *mut Tcb, m: &mut Message) -> Result {
    let count = m.word(tcb_read_registers::COUNT)?;
    if count > reg::COUNT {
        return Err(error::RANGE_ERROR);
    }

    let mut values = [0; reg::COUNT];
    let read = |context: *mut UserContext| {
        for (i, value) in values.iter_mut().enumerate().take(count) {
            // SAFETY: as in `write_registers`, for one read.
            *value = unsafe { (*context).user_reg(i) };
        }
    };
    // SAFETY: as in `write_registers`.
    unsafe { thread::with_registers(target, read) };

    for (i, value) in values.into_iter().enumerate().take(count) {
        m.set_result(i, value)?;
    }
    Ok(count)
}

/// TCB_BIND_NOTIFICATION: bind the notification the message names (with
/// READ) to `target`, if neither is bound already.
fn bind_notification(target: *mut Tcb, m: &mut Message) -> Result {
    let named = m.extra_cap(tcb_bind_notification::NOTIFICATION_CAP)?.1;
    let Cap::Notification { ptr, rights, .. } = named else {
        return Err(error::INVALID_CAPABILITY);
    };
    if rights as usize & rights::READ == 0 {
        return Err(error::INVALID_CAPABILITY);
    }

    let ntfn = ptr as *mut Notification;
    // SAFETY: the capabilities name a live notification and a live TCB.
    match unsafe { notification::bind(ntfn, target) } {
        true => Ok(0),
        false => Err(error::ILLEGAL_OPERATION),
    }
}

/// TCB_SET_FAULT_HANDLER: give `target` a copy of the endpoint capability
/// (with WRITE) the message names, for its faults, or none if it names
/// none. The old copy is deleted.
fn set_fault_handler(target: *mut Tcb, m: &mut Message) -> Result {
    let handler = m.optional_cap(tcb_set_fault_handler::ENDPOINT_CAP)?;
    let can_send = |r: u8| r as usize & rights::WRITE != 0;
    if let Some((_, cap)) = handler
        && !matches!(cap, Cap::Endpoint { rights, .. } if can_send(rights))
    {
        return Err(error::INVALID_CAPABILITY);
    }

    // SAFETY: a thread capability names a live TCB; this only takes the
    // address of its fault slot.
    let dest = unsafe { &raw mut (*target).slots[thread::FAULT_SLOT] };
    // SAFETY: a slot of a live TCB is a live slot.
    unsafe { slots::delete(dest) }?;

    if let Some((src, cap)) = handler {
        // SAFETY: `src` is a live slot holding `cap` (`extra_cap`).
        let copy = unsafe { slots::derive(src, cap) }?;
        // SAFETY: both are live slots; `dest` was just emptied.
        unsafe { slots::insert_derived(copy, src, dest) };
    }
    Ok(0)
}

/// TCB_SET_CPU: have `target`, another thread than the caller, run on the CPU with the
/// number given (`sap_abi::args::tcb_set_cpu`).
///
/// TODO: an authority over the time of that CPU, with scheduling contexts: now whoever has a
/// thread may put it anywhere (design/kernel.md in sap-docs, on scheduling).
fn set_cpu(target: *mut Tcb, m: &mut Message) -> Result {
    let number = m.word(tcb_set_cpu::CPU)?;
    let cpu = crate::cpu::numbered(number).ok_or(error::RANGE_ERROR)?;
    // SAFETY: a thread capability names a live TCB, not the caller's (checked in `invoke`),
    // and the lock on capabilities is held for an invocation of a thread.
    unsafe { crate::sched::set_cpu(target, cpu) };
    Ok(0)
}

/// TCB_SET_PRIORITY or TCB_SET_MC_PRIORITY (`op`): set `target`'s priority
/// or maximum controlled priority to the value given, which may not exceed
/// the maximum controlled priority of the authority thread the message
/// names (`sap_abi::args::tcb_set_priority`).
fn set_priority(op: usize, target: *mut Tcb, m: &mut Message) -> Result {
    let value = m.word(tcb_set_priority::VALUE)?;
    let Cap::Thread { ptr: authority } = m.extra_cap(tcb_set_priority::AUTHORITY_CAP)?.1 else {
        return Err(error::INVALID_CAPABILITY);
    };
    // SAFETY: a thread capability names a live TCB; one field.
    let mcp = unsafe { (*(authority as *const Tcb)).mcp };
    if value > mcp as usize {
        return Err(error::RANGE_ERROR);
    }

    if op == label::TCB_SET_PRIORITY {
        // SAFETY: a thread capability names a live TCB.
        unsafe { crate::sched::set_priority(target, value as u8) };
    } else {
        // SAFETY: as above; one field.
        unsafe { (*target).mcp = value as u8 };
    }
    Ok(0)
}
