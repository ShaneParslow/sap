//! Invoking kernel objects: the `CALL` syscall on a capability to a kernel
//! object. The kernel finds the capability in the caller's capability
//! space, decodes the message as an operation on that object type (the
//! label picks the operation, message words and extra capabilities carry
//! the arguments), performs it, and replies with an error code as the
//! label and any results as message words.
//!
//! Operations follow seL4's invocations of the same name.

use sap_abi::{
    IpcBuffer, MAX_EXTRA_CAPS, MESSAGE_REGISTERS, MessageInfo, error, identify, label, reg,
};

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

    /// Set result word `i`: in a register, or the caller's IPC buffer.
    pub fn set_result(&mut self, i: usize, value: usize) -> Result<()> {
        if i < MESSAGE_REGISTERS {
            // SAFETY: the caller's TCB is live (`call`); the reference the
            // call makes to its registers lasts this one write.
            unsafe { (*self.context).set_result(2 + i, value) };
            return Ok(());
        }

        let buffer = self.ipc_buffer().ok_or(error::INVALID_ARGUMENT)?;
        // SAFETY: the buffer is a kernel-mapped frame the caller holds;
        // nothing else refers to it during the invocation.
        unsafe { (*buffer).msg[i] = value };
        Ok(())
    }

    /// Message word `i`, or TRUNCATED_MESSAGE if the message is shorter.
    pub fn word(&self, i: usize) -> Result {
        if i >= self.info.length() {
            return Err(error::TRUNCATED_MESSAGE);
        }
        if i < MESSAGE_REGISTERS {
            // SAFETY: as in `set_result`, for one read.
            return Ok(unsafe { (*self.context).arg(2 + i) });
        }

        let buffer = self.ipc_buffer().ok_or(error::TRUNCATED_MESSAGE)?;
        // SAFETY: as in `set_result`, for one read.
        Ok(unsafe { (*buffer).msg[i] })
    }

    /// The slot and capability named by extra-capability address `i`.
    pub fn extra_cap(&self, i: usize) -> Result<(*mut Slot, Cap)> {
        if i >= self.info.extra_caps() || i >= MAX_EXTRA_CAPS {
            return Err(error::TRUNCATED_MESSAGE);
        }

        let buffer = self.ipc_buffer().ok_or(error::TRUNCATED_MESSAGE)?;
        // SAFETY: as in `set_result`, for one read.
        let cptr = unsafe { (*buffer).caps[i] };
        // SAFETY: the caller's TCB is live (`call`); one field.
        let root = unsafe { thread::cspace(self.tcb) };
        Ok(cspace::lookup_cap(root, cptr)?)
    }

    /// The caller's IPC buffer, if it has a valid one.
    fn ipc_buffer(&self) -> Option<*mut IpcBuffer> {
        // SAFETY: the caller's TCB is live (`call`).
        unsafe { thread::ipc_buffer_ptr(self.tcb) }
    }

    /// Answer the invocation: an error code as the label and the number of
    /// result words, in the first two result registers.
    fn answer(&mut self, info: MessageInfo) {
        // SAFETY: as in `set_result`, for each write.
        unsafe {
            (*self.context).set_result(0, 0);
            (*self.context).set_result(1, info.0);
        }
    }

    /// Run the call again when the thread next runs.
    fn restart(&mut self) {
        // SAFETY: as in `set_result`.
        unsafe { (*self.context).restart_syscall() };
    }
}

/// Handle `CALL` on a kernel object from the running thread `tcb`.
///
/// # Safety
/// `tcb` must be the live, running current thread, and no reference to its
/// registers may be live: the invocation reaches them through `tcb`.
pub unsafe fn call(tcb: *mut Tcb) {
    // SAFETY: the TCB is live (caller's guarantee); this only takes the
    // address of its registers.
    let context = unsafe { &raw mut (*tcb).context };
    // SAFETY: as above, for one read each.
    let cptr = unsafe { (*context).arg(0) };
    // SAFETY: as above.
    let info = MessageInfo(unsafe { (*context).arg(1) });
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

/// Invoke `cap`, found in `slot`.
///
/// # Safety
/// `slot` must be the live slot holding `cap`.
unsafe fn invoke(slot: *mut Slot, cap: Cap, message: &mut Message) -> Result {
    match cap {
        Cap::CNode { .. } => cnode(cap, message),
        // SAFETY: `slot` holds this untyped capability (the contract).
        Cap::Untyped { .. } => unsafe { untyped(slot, message) },
        Cap::Thread { ptr } => tcb(ptr as *mut Tcb, message),
        // SAFETY: as above, for this architecture capability.
        Cap::Arch(a) => unsafe { crate::arch::invoke(slot, a, message) },
        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// UNTYPED_RETYPE on the untyped capability in `slot`.
///
/// # Safety
/// `slot` must be the live slot holding the invoked untyped capability.
unsafe fn untyped(slot: *mut Slot, m: &mut Message) -> Result {
    if m.label() != label::UNTYPED_RETYPE {
        return Err(error::ILLEGAL_OPERATION);
    }
    let (_, root) = m.extra_cap(0)?;

    // As in seL4, depth 0 names the root CNode itself.
    let dest = match m.word(3)? {
        0 => root,
        depth => {
            let node = cspace::lookup_target(root, m.word(2)?, depth)?;
            // SAFETY: a lookup returns a slot of a live CNode.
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
    // SAFETY: `slot` is the live slot holding untyped memory (this
    // function's contract); `request.dest` came from a lookup in the
    // caller's own space, so it names a live CNode.
    unsafe { untyped::retype(slot, &request) }?;
    Ok(0)
}

fn cnode(cnode: Cap, m: &mut Message) -> Result {
    match m.label() {
        label::CNODE_REVOKE => {
            let slot = target(cnode, m, 0)?;
            // SAFETY: a lookup returns a slot of a live CNode.
            unsafe { cspace::revoke(slot) }?;
            Ok(0)
        }

        label::CNODE_DELETE => {
            let slot = target(cnode, m, 0)?;
            // SAFETY: a lookup returns a slot of a live CNode.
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
    // SAFETY: a lookup returns a slot of a live CNode.
    let cap = unsafe { (*slot).cap };
    let object_type = cap.object_type().ok_or(error::FAILED_LOOKUP)?;

    let mut flags = 0;
    // SAFETY: as above, the slot is live.
    let exclusive = !matches!(cap, Cap::Untyped { .. }) && unsafe { cspace::is_final(slot) };
    if exclusive {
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

    // SAFETY: lookups return slots of live CNodes.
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
        // SAFETY: both are live slots (lookups), `dest` empty (checked).
        unsafe { cspace::move_cap(src, dest) };
        return Ok(0);
    }

    // SAFETY: `src` is a live slot holding `src_cap`.
    let derived = unsafe { derive(src, src_cap) }?;
    let mut new = derived.masked(m.word(4)?);
    if op == label::CNODE_MINT {
        new = mint(new, m.word(5)?)?;
    }
    // SAFETY: both are live slots, `src` full and `dest` empty (checked).
    unsafe { cspace::insert_derived(new, src, dest) };
    Ok(0)
}

/// Thread invocations. `target` is the invoked TCB, which may be the
/// caller's own; its registers are only touched when it isn't (seL4 refuses
/// those operations on the calling thread too). Every operation here reaches
/// `target` through its raw pointer, field by field, so acting on the
/// caller itself never overlaps `m`'s access to the caller's registers.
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
            unbind_notification(target);
            Ok(0)
        }

        op @ (label::TCB_SET_PRIORITY | label::TCB_SET_MC_PRIORITY) => set_priority(op, target, m),

        _ => Err(error::ILLEGAL_OPERATION),
    }
}

/// TCB_UNBIND_NOTIFICATION: `target` and its bound notification, if any,
/// let go of each other.
fn unbind_notification(target: *mut Tcb) {
    // SAFETY: a thread capability names a live TCB; one field.
    let ntfn = unsafe { (*target).bound_notification };
    if ntfn.is_null() {
        return;
    }

    // SAFETY: as above.
    unsafe { (*target).bound_notification = core::ptr::null_mut() };
    // SAFETY: a bound notification is live: deleting it unbinds it first
    // (`notification::finalise`).
    unsafe { (*ntfn).bound = core::ptr::null_mut() };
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
        // SAFETY: a thread capability names a live TCB; this only takes
        // the address of one of its slots.
        let dest = unsafe { &raw mut (*target).slots[index] };
        // SAFETY: a slot of a live TCB is a live slot.
        unsafe { cspace::delete(dest) }?;

        if let Some((src, cap)) = source {
            // SAFETY: `src` is a live slot holding `cap` (`extra_cap`).
            let copy = unsafe { derive(src, cap) }?;
            // SAFETY: both are live slots; `dest` was just emptied.
            unsafe { cspace::insert_derived(copy, src, dest) };
        }
    }

    let buffer_va = if buffer.is_some() { buffer_va } else { 0 };
    // SAFETY: the TCB is live; one field.
    unsafe { (*target).ipc_buffer = buffer_va };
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

    // The target is a live TCB other than the caller (checked in `tcb`),
    // so its registers are nobody else's to touch during this call.
    let registers = values.iter().enumerate().take(count);
    for (i, value) in registers {
        // SAFETY: as above, for one write.
        unsafe { (*target).context.set_user_reg(i, *value) };
    }
    // SAFETY: as above.
    unsafe { (*target).context.reset_status() };

    if flags & 1 != 0 {
        // SAFETY: a thread capability names a live TCB.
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
        // SAFETY: a live TCB other than the caller (checked in `tcb`); one
        // read of its registers.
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
    // SAFETY: a thread capability names a live TCB; one field.
    let thread_bound = unsafe { !(*target).bound_notification.is_null() };
    // SAFETY: a notification capability names a live notification; one
    // field.
    let notification_bound = unsafe { !(*ntfn).bound.is_null() };
    if thread_bound || notification_bound {
        return Err(error::ILLEGAL_OPERATION);
    }

    // SAFETY: as above, one field each.
    unsafe { (*target).bound_notification = ntfn };
    // SAFETY: as above.
    unsafe { (*ntfn).bound = target };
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

    // SAFETY: a thread capability names a live TCB; this only takes the
    // address of its fault slot.
    let dest = unsafe { &raw mut (*target).slots[thread::FAULT_SLOT] };
    // SAFETY: a slot of a live TCB is a live slot.
    unsafe { cspace::delete(dest) }?;

    if let Some((src, cap)) = handler {
        // SAFETY: `src` is a live slot holding `cap` (`extra_cap`).
        let copy = unsafe { derive(src, cap) }?;
        // SAFETY: both are live slots; `dest` was just emptied.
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
        // SAFETY: a thread capability names a live TCB.
        unsafe { crate::sched::set_priority(target, value as u8) };
    } else {
        // SAFETY: as above; one field.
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
///
/// # Safety
/// `slot` must be a live slot holding `cap`.
pub(crate) unsafe fn derive(slot: *mut Slot, cap: Cap) -> Result<Cap> {
    use crate::arch::{ArchCap, PtMapping};

    // SAFETY: `slot` is live (caller's guarantee).
    let has_children = || unsafe { cspace::has_children(slot) };
    match cap {
        // An object being finalised: only delete and revoke may touch it.
        Cap::Zombie { .. } | Cap::Closing { .. } => Err(error::ILLEGAL_OPERATION),

        Cap::Untyped { .. } if has_children() => Err(error::REVOKE_FIRST),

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
