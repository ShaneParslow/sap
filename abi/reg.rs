//! The order of a thread's registers in `TCB_READ_REGISTERS` and
//! `TCB_WRITE_REGISTERS` messages (RISC-V).

pub const PC: usize = 0;
pub const RA: usize = 1;
pub const SP: usize = 2;
pub const GP: usize = 3;
pub const TP: usize = 4;
/// `a0`..`a7` follow.
pub const A0: usize = 5;
pub const COUNT: usize = 13;
