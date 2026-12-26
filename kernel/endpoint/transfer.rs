//! Moving a message from one thread to another, once an endpoint or a
//! reply object has brought them together: message registers go register to
//! register, longer messages from IPC buffer to IPC buffer, and
//! capabilities from the sender's capability space into the receive window
//! the receiver named. Also how an IPC system call's results are set.

use core::ptr;

use sap_abi::error;
use sap_abi::message::{MAX_EXTRA_CAPS, MAX_MESSAGE_LENGTH, MESSAGE_REGISTERS, MessageInfo};
use sap_abi::syscall::recv_source;
use sap_abi::syscall::register::ipc::{BADGE, ERROR, INFO, SOURCE, message_register};

use crate::thread::{self, Tcb};
use crate::{cspace, slots};

/// Set the error code `tcb`'s IPC system call returns.
///
/// # Safety
/// `tcb` must point at a live TCB, and no reference to its registers may be
/// live.
pub unsafe fn set_error(tcb: *mut Tcb, code: usize) {
    // SAFETY: per the caller's guarantee; the reference the call makes to
    // the registers lasts this one write.
    unsafe { (*tcb).context.set_result(ERROR, code) };
}

/// Set the results of `tcb`'s receive, which succeeded: the sender's
/// `badge`, the message's `info`, and `source`, what it received
/// (`recv_source`). The message words are for the caller of this to set.
///
/// # Safety
/// As for `set_error`.
pub(super) unsafe fn received(tcb: *mut Tcb, badge: u64, info: MessageInfo, source: usize) {
    // SAFETY: per the caller's guarantee; each write makes its own
    // short-lived reference to the registers.
    unsafe {
        (*tcb).context.set_word(BADGE, badge);
        (*tcb).context.set_result(INFO, info.to_register());
        (*tcb).context.set_result(SOURCE, source);
        (*tcb).context.set_result(ERROR, error::OK);
    }
}

/// Copy `from`'s message to `to`, with `badge`, and complete `to`'s
/// receive. The first words go register to register, the rest from `from`'s
/// IPC buffer to `to`'s; a message longer than the registers is cut to them
/// if either thread lacks an IPC buffer. If `grant`, the capabilities the
/// message names go too (`transfer_caps`). A faulting `from` sends its
/// fault's message instead.
///
/// # Safety
/// `from` and `to` must be distinct live TCBs, with no reference to either's
/// registers live.
pub(super) unsafe fn transfer(from: *mut Tcb, to: *mut Tcb, badge: u64, grant: bool) {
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
            unsafe { (*to).context.set_word(message_register(i), *word) };
        }
        // SAFETY: as above.
        unsafe { received(to, badge, info, recv_source::MESSAGE) };
        return;
    }

    // SAFETY: `from` is live, its registers referred to by nothing else;
    // one read.
    let info = MessageInfo::from_register(unsafe { (*from).context.arg(INFO) });
    let mut length = info.length().min(MAX_MESSAGE_LENGTH);
    for i in 0..length.min(MESSAGE_REGISTERS) {
        // SAFETY: as above, one read of `from`'s and one write of `to`'s
        // registers; the two threads are distinct.
        unsafe {
            let word = (*from).context.word(message_register(i));
            (*to).context.set_word(message_register(i), word);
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
                    let src_words = (&raw const (*src).msg).cast::<u64>();
                    let dst_words = (&raw mut (*dst).msg).cast::<u64>();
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
/// `from` and `to` must be live TCBs, and this CPU have the lock on capabilities
/// (`slots::Writer`) if any are `requested`.
unsafe fn transfer_caps(from: *mut Tcb, to: *mut Tcb, requested: usize) -> usize {
    if requested == 0 {
        return 0;
    }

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

    // The window: a run of slots in a CNode of the receiver's.
    // SAFETY: as above; one field each.
    let to_root = unsafe { thread::cspace(to) };
    // SAFETY: a valid IPC buffer (above); one field each.
    let window = unsafe {
        [
            (*dst).receive_root,
            (*dst).receive_index,
            (*dst).receive_depth,
            (*dst).receive_count,
        ]
    };
    let [Ok(window_root), Ok(index), Ok(depth), Ok(room)] = window.map(usize::try_from) else {
        return 0;
    };
    let Ok((_, window_root)) = cspace::lookup_cap(to_root, window_root) else {
        return 0;
    };
    let Ok(first) = cspace::lookup_place(window_root, index, depth) else {
        return 0;
    };

    // SAFETY: as above.
    let from_root = unsafe { thread::cspace(from) };
    // SAFETY: as above.
    let moves = unsafe { (*src).caps_move };
    let mut sent = 0;
    while sent < requested.min(MAX_EXTRA_CAPS).min(room) {
        let Some(dest) = cspace::cnode_slot(first.cnode, first.index + sent) else {
            break;
        };
        // SAFETY: a slot of a live CNode.
        if unsafe { !slots::cap_in(dest).is_null() } {
            break;
        }

        // SAFETY: a valid IPC buffer; one field.
        let Ok(cptr) = usize::try_from(unsafe { (*src).caps[sent] }) else {
            break;
        };
        let Ok((slot, cap)) = cspace::lookup_cap(from_root, cptr) else {
            break;
        };
        if cap.is_finalising() {
            break;
        }

        if moves & (1 << sent) != 0 {
            // SAFETY: both are live slots (lookups), `slot` full and `dest`
            // empty, so they differ.
            unsafe { slots::move_cap(slot, dest) };
        } else {
            // SAFETY: `slot` is a live slot holding `cap` (lookup).
            let Ok(copy) = (unsafe { slots::derive(slot, cap) }) else {
                break;
            };
            // SAFETY: as for the move.
            unsafe { slots::insert_derived(copy, slot, dest) };
        }
        sent += 1;
    }
    sent
}
