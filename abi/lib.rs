//! The binary interface between the kernel and user programs: how a
//! program asks the kernel for something, and the layouts both sides read.
//! The kernel and every user program depend on this crate, so the two
//! can't drift apart. Numbering and layouts follow seL4 where it has an
//! equivalent.
//!
//! How a request reaches the kernel:
//!
//! - A **system call** (`syscall`) traps into the kernel with its number
//!   and arguments in registers (`syscall::register`).
//! - Most system calls carry a **message**: a `MessageInfo` word (label,
//!   length, capability count) and message words, the first few in
//!   registers and the rest in the thread's `IpcBuffer` (`message`).
//! - `CALL` on a kernel object is an **invocation**: the message's label
//!   picks the operation (`label`), its words and extra capabilities carry
//!   the arguments (`args`), and the reply's label is an `error` code.
//!
//! What the kernel tells the root task at boot is in `root_task`; it is
//! platform-specific and read by the root task alone.
//!
//! TODO: generate this from a Cap'n Proto schema of the kernel's objects
//! (roadmap D5), so other languages get the same definitions.

#![no_std]

pub mod args;
pub mod attr;
pub mod error;
pub mod fault;
pub mod identify;
pub mod label;
pub mod message;
pub mod object;
pub mod reg;
pub mod rights;
pub mod root_task;
pub mod syscall;

/// A range of addresses in a program's address space, `start..end`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AddressRange {
    pub start: usize,
    pub end: usize,
}

/// A range of slots in a CNode, `start..end`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SlotRange {
    pub start: usize,
    pub end: usize,
}

impl SlotRange {
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }
}
