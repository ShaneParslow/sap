//! Notifications: signal, wait, poll.

use sap_abi::syscall::{self, register::notification};

use crate::arch::Registers;
use crate::sys::{Error, word_in};

/// A notification system call on the capability at `cptr`. Returns the
/// pending bits and, for POLL, whether a signal was pending.
fn call(number: usize, cptr: usize) -> Result<(u64, usize), Error> {
    let mut regs = Registers::default();
    regs[notification::CAPABILITY] = cptr;
    // SAFETY: notification calls touch no memory of this program.
    unsafe { crate::arch::syscall(number, &mut regs) };

    match regs[notification::ERROR] {
        0 => Ok((
            word_in(&regs, notification::BITS),
            regs[notification::PENDING],
        )),
        code => Err(Error(code)),
    }
}

/// Hand this capability's badge to a waiter, or leave it pending.
pub fn signal(cptr: usize) -> Result<(), Error> {
    call(syscall::SIGNAL, cptr).map(drop)
}

/// Block until a signal is pending, then take the pending bits (0 if every
/// signal came through an unbadged capability).
pub fn wait(cptr: usize) -> Result<u64, Error> {
    call(syscall::WAIT, cptr).map(|(bits, _)| bits)
}

/// Take the pending bits without blocking: None if no signal is pending.
pub fn poll(cptr: usize) -> Result<Option<u64>, Error> {
    call(syscall::POLL, cptr).map(|(bits, pending)| (pending != 0).then_some(bits))
}
