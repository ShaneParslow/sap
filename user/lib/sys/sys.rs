//! System calls and the IPC buffer.

use sap_abi::message::{IpcBuffer, MAX_EXTRA_CAPS, MESSAGE_REGISTERS, MessageInfo};
use sap_abi::syscall;
use sap_abi::syscall::register::{WORD_REGISTERS, ipc, simple};

/// The system call itself, for what has no function here: `Registers` holds the
/// arguments, by their places in `sap_abi::syscall::register`, and then the results.
pub use crate::arch::{Registers, syscall as raw_syscall};

/// This thread's IPC buffer.
///
/// Each thread keeps its IPC buffer's address in the thread-pointer
/// register `tp`, which nothing else uses yet (there is no thread-local
/// storage). Whoever starts a thread sets it with the other start
/// registers; the kernel does so for the root task.
///
/// TODO: move to a real thread-local once the sap Rust target has TLS.
pub fn ipc_buffer() -> &'static mut IpcBuffer {
    let address = crate::arch::thread_pointer();
    assert!(address != 0, "no IPC buffer");
    // SAFETY: the kernel mapped an IPC buffer here for this thread, and only
    // this thread uses it.
    unsafe { &mut *crate::address::mapped::<IpcBuffer>(address) }
}

/// A system call with one argument, returning one word.
pub fn syscall1(number: usize, arg: usize) -> usize {
    let mut regs = Registers::default();
    regs[simple::ARGUMENT] = arg;
    // SAFETY: the calls made this way (YIELD, DRAIN_WRITES, the debug calls) touch no
    // memory of this program.
    unsafe { crate::arch::syscall(number, &mut regs) };
    regs[simple::RESULT]
}

pub fn yield_now() {
    syscall1(syscall::YIELD, 0);
}

/// The time counter, in ticks of `BootInfo::timer_hz`. No system call.
pub fn time() -> u64 {
    crate::arch::time()
}

/// Order what this thread did before and does after, as a device sees it: writes
/// to memory it shares with the device, and accesses to the device's registers.
pub fn device_fence() {
    crate::arch::device_fence();
}

/// `device_fence`, and wait until what was written is in memory: for devices on a machine
/// that keeps writes in a buffer where the CPU's instructions don't reach.
pub fn drain_writes() {
    device_fence();
    syscall1(syscall::DRAIN_WRITES, 0);
}

/// The 64-bit word in a system call's registers from `first` on: a message word, or a
/// badge.
pub(crate) fn word_in(regs: &Registers, first: usize) -> u64 {
    let parts = regs[first..first + WORD_REGISTERS].iter().rev();
    parts.fold(0, |word, &part| {
        word.unbounded_shl(usize::BITS) | part as u64
    })
}

/// Put `word` in a system call's registers from `first` on.
pub fn put_word(regs: &mut Registers, first: usize, word: u64) {
    let parts = regs[first..first + WORD_REGISTERS].iter_mut();
    for (i, part) in parts.enumerate() {
        *part = word.unbounded_shr(usize::BITS * i as u32) as usize;
    }
}

/// Invoke capability `cptr` with `label`, message words `words` and extra
/// capabilities `caps`. Returns the reply's message info and its first
/// result words.
pub fn call(
    cptr: usize,
    label: usize,
    words: &[u64],
    caps: &[usize],
) -> (MessageInfo, [u64; MESSAGE_REGISTERS]) {
    assert!(caps.len() <= MAX_EXTRA_CAPS);

    // Only touch the IPC buffer when the message needs it, so threads
    // without one can still make short invocations.
    if words.len() > MESSAGE_REGISTERS || !caps.is_empty() {
        let buffer = ipc_buffer();
        for (i, &w) in words.iter().enumerate().skip(MESSAGE_REGISTERS) {
            buffer.msg[i] = w;
        }
        for (place, &cap) in buffer.caps.iter_mut().zip(caps) {
            *place = cap as u64;
        }
    }

    let mut regs = Registers::default();
    regs[ipc::CAPABILITY] = cptr;
    regs[ipc::INFO] = MessageInfo::new(label, caps.len(), words.len()).to_register();
    for (i, &word) in words.iter().enumerate().take(MESSAGE_REGISTERS) {
        put_word(&mut regs, ipc::message_register(i), word);
    }

    // SAFETY: an invocation writes only result registers and the IPC
    // buffer, which the caller reads after this returns.
    unsafe { crate::arch::syscall(syscall::CALL, &mut regs) };

    let results = core::array::from_fn(|i| word_in(&regs, ipc::message_register(i)));
    (MessageInfo::from_register(regs[ipc::INFO]), results)
}

/// An invocation's error code (`sap_abi::error`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Error(pub usize);

/// `call`, turning a nonzero label into an error.
pub fn invoke(
    cptr: usize,
    label: usize,
    words: &[u64],
    caps: &[usize],
) -> Result<[u64; MESSAGE_REGISTERS], Error> {
    let (info, results) = call(cptr, label, words, caps);
    match info.label() {
        0 => Ok(results),
        code => Err(Error(code)),
    }
}
