//! Invoking kernel objects: the `CALL` syscall on a capability to a kernel
//! object. The kernel finds the capability in the caller's capability
//! space, decodes the message as an operation on that object type (the
//! label picks the operation, message words and extra capabilities carry
//! the arguments), performs it, and replies with an error code as the
//! label and any results as message words.
//!
//! Operations follow seL4's invocations of the same name.

use sap_abi::{MAX_EXTRA_CAPS, MESSAGE_REGISTERS, MessageInfo, error, identify, label, reg};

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
        let buffer = unsafe { thread::ipc_buffer(self.tcb) }.ok_or(error::TRUNCATED_MESSAGE)?;
        // SAFETY: as above.
        let root = unsafe { thread::cspace(self.tcb) };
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

    // Stopped at a preemption point: run the call again when the thread
    // next runs, and it goes on.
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
    if m.label() != label::UNTYPED_RETYPE {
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
    match m.label() {
        label::CNODE_REVOKE => {
            let slot = target(cnode, m, 0)?;
            // SAFETY: lookup returns live slots.
            unsafe { cspace::revoke(slot) }?;
            Ok(0)
        }

        label::CNODE_DELETE => {
            let slot = target(cnode, m, 0)?;
            // SAFETY: as above.
            unsafe { cspace::delete(slot) }?;
            Ok(0)
        }

        label::CNODE_IDENTIFY => {
            let slot = target(cnode, m, 0)?;
            identify_slot(slot, m)
        }

        op @ (label::CNODE_COPY | label::CNODE_MINT | label::CNODE_MOVE) => {
            let dest = target(cnode, m, 0)?;
            copy_or_move(op, dest, m)
        }

        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// The slot that message words `first` (its address) and `first + 1` (the
/// address's depth) name in the space rooted at `root`.
fn target(root: Cap, m: &Message, first: usize) -> Result<*mut Slot> {
    let address = m.word(first)?;
    let depth = m.word(first + 1)?;
    Ok(cspace::lookup_target(root, address, depth)?)
}

/// CNODE_IDENTIFY of the capability in `slot`: its object type; whether it
/// is the only capability to its object, is mapped, or is device memory;
/// and untyped memory's size and physical address.
fn identify_slot(slot: *mut Slot, m: &mut Message) -> Result {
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

    // Untyped memory: its size and place, and whether it is device memory.
    let (size_bits, paddr) = match cap {
        Cap::Untyped {
            size_bits,
            device,
            base,
            ..
        } => {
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

/// CNODE_COPY, CNODE_MINT or CNODE_MOVE (`op`) into the empty slot `dest`,
/// from the slot words 2 and 3 name in the space of extra capability 0.
/// Copies take the rights mask in word 4; MINT also word 5's data.
fn copy_or_move(op: usize, dest: *mut Slot, m: &mut Message) -> Result {
    let (_, src_root) = m.extra_cap(0)?;
    let src = target(src_root, m, 2)?;

    // SAFETY: lookup returns live slots.
    let src_cap = unsafe { (*src).cap };
    // SAFETY: as above.
    let dest_cap = unsafe { (*dest).cap };
    if !dest_cap.is_null() {
        return Err(error::DELETE_FIRST);
    }
    if src_cap.is_null() {
        return Err(error::FAILED_LOOKUP);
    }
    if src_cap.is_finalising() {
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

/// Thread invocations. `target` is the invoked TCB, which may be the
/// caller's own; its registers are only touched when it isn't (seL4 refuses
/// those operations on the calling thread too, and here the caller's
/// registers are borrowed by `m`).
fn tcb(target: *mut Tcb, m: &mut Message) -> Result {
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
            // SAFETY: target is live.
            unsafe { thread::resume(target) };
            Ok(0)
        }

        label::TCB_SUSPEND => {
            // SAFETY: target is live.
            unsafe { thread::suspend(target) };
            Ok(0)
        }

        label::TCB_BIND_NOTIFICATION => bind_notification(target, m),
        label::TCB_SET_FAULT_HANDLER => set_fault_handler(target, m),

        label::TCB_UNBIND_NOTIFICATION => {
            // SAFETY: target is live; a bound notification is live.
            unsafe {
                let bound = &mut (*target).bound_notification;
                let ntfn = core::mem::replace(bound, core::ptr::null_mut());
                if !ntfn.is_null() {
                    (*ntfn).bound = core::ptr::null_mut();
                }
            }
            Ok(0)
        }

        op @ (label::TCB_SET_PRIORITY | label::TCB_SET_MC_PRIORITY) => set_priority(op, target, m),

        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// The capability in extra capability slot `i`, if the message has one.
fn optional_cap(m: &Message, i: usize) -> Result<Option<(*mut Slot, Cap)>> {
    if m.info.extra_caps() > i {
        Ok(Some(m.extra_cap(i)?))
    } else {
        Ok(None)
    }
}

/// TCB_CONFIGURE: give `target` copies of the CNode (extra capability 0)
/// and VSpace root (1) it runs in, and of the frame holding its IPC buffer
/// (2, optional) at the address in word 0. The old copies are deleted.
fn configure(target: *mut Tcb, m: &mut Message) -> Result {
    let buffer_va = m.word(0)?;
    let cspace = m.extra_cap(0)?;
    let vspace = m.extra_cap(1)?;
    let buffer = optional_cap(m, 2)?;

    if !matches!(cspace.1, Cap::CNode { .. }) || !crate::arch::is_vspace_root(vspace.1) {
        return Err(error::INVALID_CAPABILITY);
    }
    if let Some((_, frame)) = buffer
        && crate::arch::frame_kernel_address(frame, buffer_va).is_none()
    {
        return Err(error::ALIGNMENT_ERROR);
    }

    // Everything is checked; now replace the thread's copies.
    let sources = [
        (thread::CSPACE_SLOT, Some(cspace)),
        (thread::VSPACE_SLOT, Some(vspace)),
        (thread::IPC_BUFFER_SLOT, buffer),
    ];
    for (index, source) in sources {
        // SAFETY: target is a live TCB; its slots are live slots.
        let dest = unsafe { &raw mut (*target).slots[index] };
        // SAFETY: as above.
        unsafe { cspace::delete(dest) }?;
        if let Some((src, cap)) = source {
            let copy = derive(src, cap)?;
            // SAFETY: both live; dest was just emptied.
            unsafe { cspace::insert_derived(copy, src, dest) };
        }
    }

    // SAFETY: target is live; one field.
    unsafe { (*target).ipc_buffer = if buffer.is_some() { buffer_va } else { 0 } };
    Ok(0)
}

/// TCB_WRITE_REGISTERS on another thread: word 1 registers, in `reg`
/// order, from word 2 on; resume it too if word 0's bit 0 is set.
fn write_registers(target: *mut Tcb, m: &mut Message) -> Result {
    let flags = m.word(0)?;
    let count = m.word(1)?;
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

/// TCB_READ_REGISTERS on another thread: the first word 0 registers, in
/// `reg` order, as results.
fn read_registers(target: *mut Tcb, m: &mut Message) -> Result {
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

/// TCB_BIND_NOTIFICATION: bind the notification in extra capability 0
/// (with READ) to `target`, if neither is bound already.
fn bind_notification(target: *mut Tcb, m: &mut Message) -> Result {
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

/// TCB_SET_FAULT_HANDLER: give `target` a copy of the endpoint capability
/// (with WRITE) in extra capability 0 for its faults, or none without one.
/// The old copy is deleted.
fn set_fault_handler(target: *mut Tcb, m: &mut Message) -> Result {
    let handler = optional_cap(m, 0)?;
    let can_send = |rights: u8| rights as usize & sap_abi::rights::WRITE != 0;
    if let Some((_, cap)) = handler
        && !matches!(cap, Cap::Endpoint { rights, .. } if can_send(rights))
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

/// TCB_SET_PRIORITY or TCB_SET_MC_PRIORITY (`op`): set `target`'s priority
/// or maximum controlled priority to word 0, which may not exceed the
/// maximum controlled priority of the thread in extra capability 0.
fn set_priority(op: usize, target: *mut Tcb, m: &mut Message) -> Result {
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
        // An object being finalised: only delete and revoke may touch it.
        Cap::Zombie { .. } | Cap::Closing { .. } => Err(error::ILLEGAL_OPERATION),

        // SAFETY: slot is live.
        Cap::Untyped { .. } if unsafe { cspace::has_children(slot) } => Err(error::REVOKE_FIRST),

        Cap::Arch(ArchCap::PageTable { mapping, .. }) if mapping == PtMapping::Unmapped => {
            Err(error::ILLEGAL_OPERATION)
        }

        Cap::Arch(ArchCap::Frame {
            pa,
            size_bits,
            rights,
            ..
        }) => {
            let unmapped = crate::arch::unmapped_frame(pa, size_bits, rights);
            Ok(Cap::Arch(unmapped))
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
            Ok(Cap::CNode {
                ptr,
                radix,
                guard_bits,
                guard: data >> 6,
            })
        }

        Cap::Notification { badge: 0, .. } | Cap::Endpoint { badge: 0, .. } => {
            Ok(with_badge(cap, data))
        }

        // A badge can't be changed once set.
        Cap::Notification { .. } | Cap::Endpoint { .. } => Err(error::ILLEGAL_OPERATION),

        other => Ok(other),
    }
}

/// A notification or endpoint capability `cap` with `badge` instead of its
/// own.
fn with_badge(cap: Cap, badge: usize) -> Cap {
    match cap {
        Cap::Notification { rights, ptr, .. } => Cap::Notification { rights, ptr, badge },
        Cap::Endpoint { rights, ptr, .. } => Cap::Endpoint { rights, ptr, badge },
        other => other,
    }
}
