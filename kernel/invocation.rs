//! Invoking kernel objects: the `CALL` syscall on a capability to a kernel
//! object. The kernel finds the capability in the caller's capability
//! space, decodes the message as an operation on that object type (the
//! label picks the operation, message words and extra capabilities carry
//! the arguments), performs it, and replies with an error code as the
//! label and any results as message words.
//!
//! Operations follow seL4's invocations of the same name.

use sap_abi::{error, identify, label, reg, MessageInfo, MAX_EXTRA_CAPS, MESSAGE_REGISTERS};

use crate::arch::UserContext;
use crate::cap::Cap;
use crate::cspace::{self, LookupError, Slot};
use crate::thread::{self, Tcb};
use crate::untyped;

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

/// The message of an invocation: words in registers, then the IPC buffer.
pub struct Message<'a> {
    info: MessageInfo,
    context: &'a mut UserContext,
    /// The calling thread.
    pub tcb: *const Tcb,
}

impl Message<'_> {
    pub fn label(&self) -> usize {
        self.info.label()
    }

    /// Set result word `i`: in a register, or the caller's IPC buffer.
    pub fn set_result(&mut self, i: usize, value: usize) -> Result<()> {
        if i < MESSAGE_REGISTERS {
            self.context.set_result(2 + i, value);
            return Ok(());
        }
        // SAFETY: the calling thread's TCB is live.
        let buffer = unsafe { thread::ipc_buffer(self.tcb) }.ok_or(error::INVALID_ARGUMENT)?;
        buffer.msg[i] = value;
        Ok(())
    }

    /// Message word `i`, or TRUNCATED_MESSAGE if the message is shorter.
    pub fn word(&self, i: usize) -> Result {
        if i >= self.info.length() {
            return Err(error::TRUNCATED_MESSAGE);
        }
        if i < MESSAGE_REGISTERS {
            return Ok(self.context.arg(2 + i));
        }
        // SAFETY: the calling thread's TCB is live.
        let buffer = unsafe { thread::ipc_buffer(self.tcb) }.ok_or(error::TRUNCATED_MESSAGE)?;
        Ok(buffer.msg[i])
    }

    /// The slot and capability named by extra-capability address `i`.
    pub fn extra_cap(&self, i: usize) -> Result<(*mut Slot, Cap)> {
        if i >= self.info.extra_caps() || i >= MAX_EXTRA_CAPS {
            return Err(error::TRUNCATED_MESSAGE);
        }
        // SAFETY: the calling thread's TCB is live.
        let (buffer, root) = unsafe { (thread::ipc_buffer(self.tcb), thread::cspace(self.tcb)) };
        let buffer = buffer.ok_or(error::TRUNCATED_MESSAGE)?;
        Ok(cspace::lookup_cap(root, buffer.caps[i])?)
    }
}

/// Handle `CALL` from thread `tcb`, whose registers are `context`.
///
/// # Safety
/// `tcb` must be the live TCB that holds `context`.
pub unsafe fn call(tcb: *const Tcb, context: &mut UserContext) {
    let cptr = context.arg(0);
    let info = MessageInfo(context.arg(1));
    // SAFETY: per the caller's guarantee.
    let root = unsafe { thread::cspace(tcb) };
    let mut message = Message { info, context, tcb };
    let reply = match cspace::lookup_cap(root, cptr) {
        Ok((slot, cap)) => invoke(slot, cap, &mut message),
        Err(e) => Err(e.into()),
    };

    // Run the call again when the thread next runs, after the interrupt.
    if reply == Err(PREEMPTED) {
        message.context.restart_syscall();
        return;
    }

    let info = match reply {
        Ok(results) => MessageInfo::new(error::OK, 0, results),
        Err(code) => MessageInfo::new(code, 0, 0),
    };
    message.context.set_result(0, 0);
    message.context.set_result(1, info.0);
}

fn invoke(slot: *mut Slot, cap: Cap, message: &mut Message) -> Result {
    match cap {
        Cap::CNode { .. } => cnode(cap, message),
        Cap::Untyped { .. } => untyped(slot, message),
        Cap::Thread { ptr } => tcb(ptr as *mut Tcb, message),
        Cap::Arch(a) => crate::arch::invoke(slot, a, message),
        _ => Err(error::ILLEGAL_OPERATION),
    }
}

fn untyped(slot: *mut Slot, m: &mut Message) -> Result {
    if m.info.label() != label::UNTYPED_RETYPE {
        return Err(error::ILLEGAL_OPERATION);
    }
    let (_, root) = m.extra_cap(0)?;
    // As in seL4, depth 0 names the root CNode itself.
    let dest = match m.word(3)? {
        0 => root,
        depth => {
            let node = cspace::lookup_target(root, m.word(2)?, depth)?;
            // SAFETY: lookup returns live slots.
            unsafe { (*node).cap }
        }
    };
    let request = untyped::Request {
        object_type: m.word(0)?,
        size_bits: m.word(1)?,
        dest,
        offset: m.word(4)?,
        count: m.word(5)?,
    };
    // SAFETY: slot is live and holds the invoked untyped capability.
    unsafe { untyped::retype(slot, &request) }?;
    Ok(0)
}

fn cnode(cnode: Cap, m: &mut Message) -> Result {
    let target = |index: usize, depth: usize| -> Result<*mut Slot> {
        Ok(cspace::lookup_target(cnode, m.word(index)?, m.word(depth)?)?)
    };
    match m.info.label() {
        label::CNODE_REVOKE => {
            let slot = target(0, 1)?;
            // SAFETY: lookup returns live slots.
            unsafe { cspace::revoke(slot) }?;
            Ok(0)
        }
        label::CNODE_DELETE => {
            let slot = target(0, 1)?;
            // SAFETY: as above.
            unsafe { cspace::delete(slot) }?;
            Ok(0)
        }
        label::CNODE_IDENTIFY => {
            let slot = target(0, 1)?;
            // SAFETY: lookup returns live slots.
            let cap = unsafe { (*slot).cap };
            let object_type = cap.object_type().ok_or(error::FAILED_LOOKUP)?;
            let mut flags = 0;
            // SAFETY: as above.
            if !matches!(cap, Cap::Untyped { .. }) && unsafe { cspace::is_final(slot) } {
                flags |= identify::EXCLUSIVE;
            }
            if matches!(cap, Cap::Arch(a) if a.is_mapped()) {
                flags |= identify::MAPPED;
            }
            let (size_bits, paddr) = match cap {
                Cap::Untyped { size_bits, device, base, .. } => {
                    if device {
                        flags |= identify::DEVICE;
                    }
                    (size_bits as usize, base)
                }
                _ => (0, 0),
            };
            m.set_result(identify::OBJECT_TYPE, object_type)?;
            m.set_result(identify::FLAGS, flags)?;
            m.set_result(identify::SIZE_BITS, size_bits)?;
            m.set_result(identify::PADDR, paddr)?;
            Ok(identify::LENGTH)
        }
        op @ (label::CNODE_COPY | label::CNODE_MINT | label::CNODE_MOVE) => {
            let dest = target(0, 1)?;
            let (_, src_root) = m.extra_cap(0)?;
            let src = cspace::lookup_target(src_root, m.word(2)?, m.word(3)?)?;
            // SAFETY: lookup returns live slots.
            let (src_cap, dest_cap) = unsafe { ((*src).cap, (*dest).cap) };
            if !dest_cap.is_null() {
                return Err(error::DELETE_FIRST);
            }
            if src_cap.is_null() {
                return Err(error::FAILED_LOOKUP);
            }
            if matches!(src_cap, Cap::Zombie { .. }) {
                return Err(error::ILLEGAL_OPERATION);
            }
            if op == label::CNODE_MOVE {
                // SAFETY: both live; dest is empty.
                unsafe { cspace::move_cap(src, dest) };
                return Ok(0);
            }
            let mut new = derive(src, src_cap)?.masked(m.word(4)?);
            if op == label::CNODE_MINT {
                new = mint(new, m.word(5)?)?;
            }
            // SAFETY: both live; dest is empty.
            unsafe { cspace::insert_derived(new, src, dest) };
            Ok(0)
        }
        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// Thread invocations. `target` is the invoked TCB, which may be the
/// caller's own; its registers are only touched when it isn't (seL4 refuses
/// those operations on the calling thread too, and here the caller's
/// registers are borrowed by `m`).
fn tcb(target: *mut Tcb, m: &mut Message) -> Result {
    let is_caller = core::ptr::eq(target, m.tcb);
    match m.label() {
        label::TCB_CONFIGURE => {
            let buffer_va = m.word(0)?;
            let (cspace_slot, cspace) = m.extra_cap(0)?;
            let (vspace_slot, vspace) = m.extra_cap(1)?;
            let buffer = if m.info.extra_caps() > 2 { Some(m.extra_cap(2)?) } else { None };
            if !matches!(cspace, Cap::CNode { .. }) || !crate::arch::is_vspace_root(vspace) {
                return Err(error::INVALID_CAPABILITY);
            }
            if let Some((_, frame)) = buffer
                && crate::arch::frame_kernel_address(frame, buffer_va).is_none()
            {
                return Err(error::ALIGNMENT_ERROR);
            }
            // Everything is checked; now replace the thread's copies.
            let mut sources = [(thread::CSPACE_SLOT, Some((cspace_slot, cspace))), (thread::VSPACE_SLOT, Some((vspace_slot, vspace))), (thread::IPC_BUFFER_SLOT, buffer)];
            for (index, source) in &mut sources {
                // SAFETY: target is a live TCB; its slots are live slots.
                let dest = unsafe { &raw mut (*target).slots[*index] };
                // SAFETY: as above.
                unsafe { cspace::delete(dest) }?;
                if let Some((src, cap)) = *source {
                    let copy = derive(src, cap)?;
                    // SAFETY: both live; dest was just emptied.
                    unsafe { cspace::insert_derived(copy, src, dest) };
                }
            }
            // SAFETY: target is live; one field.
            unsafe { (*target).ipc_buffer = if buffer.is_some() { buffer_va } else { 0 } };
            Ok(0)
        }
        label::TCB_WRITE_REGISTERS => {
            if is_caller {
                return Err(error::ILLEGAL_OPERATION);
            }
            let (flags, count) = (m.word(0)?, m.word(1)?);
            if count > reg::COUNT {
                return Err(error::RANGE_ERROR);
            }
            let mut values = [0; reg::COUNT];
            for (i, v) in values.iter_mut().enumerate().take(count) {
                *v = m.word(2 + i)?;
            }
            // SAFETY: target is a live TCB other than the caller.
            let context = unsafe { &mut (*target).context };
            for (i, v) in values.iter().enumerate().take(count) {
                context.set_user_reg(i, *v);
            }
            context.reset_status();
            if flags & 1 != 0 {
                // SAFETY: target is live.
                unsafe { thread::resume(target) };
            }
            Ok(0)
        }
        label::TCB_READ_REGISTERS => {
            if is_caller {
                return Err(error::ILLEGAL_OPERATION);
            }
            let count = m.word(0)?;
            if count > reg::COUNT {
                return Err(error::RANGE_ERROR);
            }
            for i in 0..count {
                // SAFETY: target is a live TCB other than the caller.
                let value = unsafe { (*target).context.user_reg(i) };
                m.set_result(i, value)?;
            }
            Ok(count)
        }
        label::TCB_RESUME => {
            // SAFETY: target is live.
            unsafe { thread::resume(target) };
            Ok(0)
        }
        label::TCB_SUSPEND => {
            // SAFETY: target is live.
            unsafe { thread::suspend(target) };
            Ok(0)
        }
        label::TCB_BIND_NOTIFICATION => {
            let Cap::Notification { ptr, rights, .. } = m.extra_cap(0)?.1 else {
                return Err(error::INVALID_CAPABILITY);
            };
            if rights as usize & sap_abi::rights::READ == 0 {
                return Err(error::INVALID_CAPABILITY);
            }
            let ntfn = ptr as *mut crate::notification::Notification;
            // SAFETY: target and the notification are live; one field each.
            unsafe {
                if !(*target).bound_notification.is_null() || !(*ntfn).bound.is_null() {
                    return Err(error::ILLEGAL_OPERATION);
                }
                (*target).bound_notification = ntfn;
                (*ntfn).bound = target;
            }
            Ok(0)
        }
        label::TCB_SET_FAULT_HANDLER => {
            let handler = if m.info.extra_caps() > 0 { Some(m.extra_cap(0)?) } else { None };
            if let Some((_, cap)) = handler
                && !matches!(cap, Cap::Endpoint { rights, .. } if rights as usize & sap_abi::rights::WRITE != 0)
            {
                return Err(error::INVALID_CAPABILITY);
            }
            // SAFETY: target is a live TCB; its slots are live.
            let dest = unsafe { &raw mut (*target).slots[thread::FAULT_SLOT] };
            // SAFETY: as above.
            unsafe { cspace::delete(dest) }?;
            if let Some((src, cap)) = handler {
                let copy = derive(src, cap)?;
                // SAFETY: both live; dest was just emptied.
                unsafe { cspace::insert_derived(copy, src, dest) };
            }
            Ok(0)
        }
        label::TCB_UNBIND_NOTIFICATION => {
            // SAFETY: target is live; a bound notification is live.
            unsafe {
                let ntfn = core::mem::replace(&mut (*target).bound_notification, core::ptr::null_mut());
                if !ntfn.is_null() {
                    (*ntfn).bound = core::ptr::null_mut();
                }
            }
            Ok(0)
        }
        op @ (label::TCB_SET_PRIORITY | label::TCB_SET_MC_PRIORITY) => {
            let value = m.word(0)?;
            let Cap::Thread { ptr: authority } = m.extra_cap(0)?.1 else {
                return Err(error::INVALID_CAPABILITY);
            };
            // SAFETY: a thread capability names a live TCB; one field.
            let mcp = unsafe { (*(authority as *const Tcb)).mcp };
            if value > mcp as usize {
                return Err(error::RANGE_ERROR);
            }
            if op == label::TCB_SET_PRIORITY {
                // SAFETY: target is live.
                unsafe { crate::sched::set_priority(target, value as u8) };
            } else {
                // SAFETY: target is live; one field.
                unsafe { (*target).mcp = value as u8 };
            }
            Ok(0)
        }
        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// The capability a copy of `cap` (in `slot`) gets, following seL4's
/// `deriveCap`: an untyped capability can only be copied while nothing has
/// been retyped from it, a copied frame capability starts unmapped, and an
/// unmapped page table can't be copied. Copies of a page table share its
/// mapping, so if one were mapped (or made a root) while another still said
/// unmapped, deleting them would leave the table mapped, or its ASID taken,
/// after it is gone.
pub(crate) fn derive(slot: *mut Slot, cap: Cap) -> Result<Cap> {
    use crate::arch::{ArchCap, PtMapping};

    match cap {
        // A container being emptied: only delete and revoke may touch it.
        Cap::Zombie { .. } => Err(error::ILLEGAL_OPERATION),
        // SAFETY: slot is live.
        Cap::Untyped { .. } if unsafe { cspace::has_children(slot) } => Err(error::REVOKE_FIRST),
        Cap::Arch(ArchCap::PageTable { mapping, .. }) if mapping == PtMapping::Unmapped => {
            Err(error::ILLEGAL_OPERATION)
        }
        Cap::Arch(crate::arch::ArchCap::Frame { pa, size_bits, rights, .. }) => {
            Ok(Cap::Arch(crate::arch::unmapped_frame(pa, size_bits, rights)))
        }
        other => Ok(other),
    }
}

/// Apply MINT's data word: a new guard for a CNode capability (bits 0..6 =
/// guard size, the rest = guard value), or a badge for an unbadged
/// notification or endpoint capability.
fn mint(cap: Cap, data: usize) -> Result<Cap> {
    match cap {
        Cap::CNode { ptr, radix, .. } => {
            let guard_bits = (data & 0x3f) as u8;
            if radix as usize + guard_bits as usize > usize::BITS as usize {
                return Err(error::RANGE_ERROR);
            }
            Ok(Cap::CNode { ptr, radix, guard_bits, guard: data >> 6 })
        }
        Cap::Notification { rights, ptr, badge: 0 } => Ok(Cap::Notification { rights, ptr, badge: data }),
        Cap::Endpoint { rights, ptr, badge: 0 } => Ok(Cap::Endpoint { rights, ptr, badge: data }),
        // A badge can't be changed once set.
        Cap::Notification { .. } | Cap::Endpoint { .. } => Err(error::ILLEGAL_OPERATION),
        other => Ok(other),
    }
}
