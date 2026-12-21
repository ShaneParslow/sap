//! Fault messages. A thread that faults makes an implicit CALL to its
//! fault-handler endpoint, with the fault kind as the label and the message
//! words below. A reply labelled 0 resumes the thread at the faulting
//! instruction (after the handler fixed the cause, say by mapping a page);
//! any other label leaves it suspended. The reply's words don't touch the
//! thread's registers.

/// A page fault or access fault on an instruction fetch, load or store.
pub const VM: usize = 1;
/// Any other exception: illegal instruction, misaligned access,
/// breakpoint.
pub const USER_EXCEPTION: usize = 2;

/// Message word indices.
pub const PC: usize = 0;
pub const ADDRESS: usize = 1;
/// The architecture's exception code (`scause` on RISC-V).
pub const CAUSE: usize = 2;
pub const LENGTH: usize = 3;
