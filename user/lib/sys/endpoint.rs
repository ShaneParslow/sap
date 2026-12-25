//! Endpoint IPC: send, receive, call and reply.

use sap_abi::message::{MAX_EXTRA_CAPS, MESSAGE_REGISTERS, MessageInfo};
use sap_abi::syscall::{self, register::ipc};

use crate::arch::Registers;
use crate::cnode::SlotRef;
use crate::sys::{Error, ipc_buffer, put_word, word_in};

/// What a receive returned.
#[derive(Clone, Copy, Debug)]
pub struct Received {
    /// The sender's badge, or the notification bits if `source` says so.
    pub badge: u64,
    /// The sender's label and the number of words delivered.
    pub info: MessageInfo,
    /// What woke the receiver (`sap_abi::syscall::recv_source`).
    pub source: usize,
}

/// One IPC system call on endpoint `ep`, with message info `info` (the
/// words are already in the IPC buffer; the first ones are loaded into
/// registers here) and reply object `reply`. Received words land in `out`.
fn raw(
    number: usize,
    ep: usize,
    info: MessageInfo,
    reply: usize,
    out: &mut [u64],
) -> Result<Received, Error> {
    let buffer = ipc_buffer();
    let mut regs = Registers::default();
    regs[ipc::CAPABILITY] = ep;
    regs[ipc::INFO] = info.to_register();
    regs[ipc::REPLY] = reply;
    for (i, &word) in buffer.msg.iter().enumerate().take(MESSAGE_REGISTERS) {
        put_word(&mut regs, ipc::message_register(i), word);
    }

    // SAFETY: IPC writes only result registers, the IPC buffer (read
    // below) and, for received capabilities, slots, not memory.
    let code = unsafe { crate::arch::syscall(number, &mut regs) };
    if code != 0 {
        return Err(Error(code));
    }

    let info = MessageInfo::from_register(regs[ipc::INFO]);
    let n = info.length().min(out.len());
    for (i, w) in out.iter_mut().enumerate().take(n) {
        *w = if i < MESSAGE_REGISTERS {
            word_in(&regs, ipc::message_register(i))
        } else {
            buffer.msg[i]
        };
    }

    Ok(Received {
        badge: word_in(&regs, ipc::BADGE),
        info,
        source: regs[ipc::SOURCE],
    })
}

/// A capability to send: its address in the sender's space, and whether
/// it is moved (the sender's slot ends empty) or copied.
#[derive(Clone, Copy, Debug)]
pub struct Give {
    pub cptr: usize,
    pub moved: bool,
}

impl Give {
    pub const fn copy(cptr: usize) -> Self {
        Self { cptr, moved: false }
    }

    pub const fn moved(cptr: usize) -> Self {
        Self { cptr, moved: true }
    }
}

/// Put `words` and `caps` where the kernel expects them: words in the IPC
/// buffer's message array (the first ones are loaded into registers by
/// `raw`), capabilities and their move flags in its capability array.
/// Returns the message info.
fn load(label: usize, words: &[u64], caps: &[Give]) -> MessageInfo {
    assert!(
        caps.len() <= MAX_EXTRA_CAPS,
        "too many capabilities in one message"
    );

    let buffer = ipc_buffer();
    buffer.msg[..words.len()].copy_from_slice(words);
    buffer.caps_move = 0;
    for (i, give) in caps.iter().enumerate() {
        buffer.caps[i] = give.cptr as u64;
        buffer.caps_move |= u64::from(give.moved) << i;
    }
    MessageInfo::new(label, caps.len(), words.len())
}

/// Where capabilities received by this thread go: `count` slots from `first`
/// on, in the same CNode. Transfer stops at the first full slot.
pub fn set_receive_window(first: SlotRef, count: usize) {
    let buffer = ipc_buffer();
    buffer.receive_root = first.root as u64;
    buffer.receive_index = first.index as u64;
    buffer.receive_depth = first.depth as u64;
    buffer.receive_count = count as u64;
}

/// Where they go now, as `set_receive_window` takes it: for a function that
/// uses a window of its own and then puts the caller's back.
pub fn receive_window() -> (SlotRef, usize) {
    let buffer = ipc_buffer();
    let first = SlotRef {
        root: buffer.receive_root as usize,
        index: buffer.receive_index as usize,
        depth: buffer.receive_depth as usize,
    };
    (first, buffer.receive_count as usize)
}

/// Send, blocking until a receiver takes the message.
pub fn send(ep: usize, label: usize, words: &[u64], caps: &[Give]) -> Result<(), Error> {
    let info = load(label, words, caps);
    raw(syscall::SEND, ep, info, 0, &mut []).map(drop)
}

/// Send if a receiver is waiting; otherwise the message is dropped.
pub fn nb_send(ep: usize, label: usize, words: &[u64], caps: &[Give]) -> Result<(), Error> {
    let info = load(label, words, caps);
    raw(syscall::NB_SEND, ep, info, 0, &mut []).map(drop)
}

/// Send and wait for the reply, whose words land in `out` (and whose
/// capabilities, if any, in the receive window).
pub fn call(
    ep: usize,
    label: usize,
    words: &[u64],
    caps: &[Give],
    out: &mut [u64],
) -> Result<Received, Error> {
    let info = load(label, words, caps);
    raw(syscall::CALL, ep, info, 0, out)
}

/// As `call`, sending the first `length` words of `words`, over which the
/// reply's words land.
pub fn call_in_place(
    ep: usize,
    label: usize,
    words: &mut [u64],
    length: usize,
    caps: &[Give],
) -> Result<Received, Error> {
    let info = load(label, &words[..length], caps);
    raw(syscall::CALL, ep, info, 0, words)
}

/// Wait for a message, lending `reply` (0 for none) to answer a call.
pub fn recv(ep: usize, reply: usize, out: &mut [u64]) -> Result<Received, Error> {
    raw(syscall::RECV, ep, MessageInfo(0), reply, out)
}

/// Receive if a message is waiting; otherwise return with
/// `recv_source::NOTHING`.
pub fn nb_recv(ep: usize, reply: usize, out: &mut [u64]) -> Result<Received, Error> {
    raw(syscall::NB_RECV, ep, MessageInfo(0), reply, out)
}

/// Answer the caller waiting on `reply`, if any.
pub fn reply(reply: usize, label: usize, words: &[u64], caps: &[Give]) -> Result<(), Error> {
    let info = load(label, words, caps);
    raw(syscall::REPLY, 0, info, reply, &mut []).map(drop)
}

/// Reply through `reply`, then wait on `ep` with the same reply object.
pub fn reply_recv(
    ep: usize,
    reply: usize,
    label: usize,
    words: &[u64],
    caps: &[Give],
    out: &mut [u64],
) -> Result<Received, Error> {
    let info = load(label, words, caps);
    raw(syscall::REPLY_RECV, ep, info, reply, out)
}
