//! The order of a thread's registers in `TCB_READ_REGISTERS` and
//! `TCB_WRITE_REGISTERS` messages. On every machine there are `PC`, `SP`, `TP` (the
//! thread pointer), `A0` with the registers of a function's further arguments after it,
//! and `COUNT`, how many there are.

#[cfg(target_arch = "arm")]
pub use arm::*;
#[cfg(not(target_arch = "arm"))]
pub use riscv::*;

/// RISC-V.
#[cfg(not(target_arch = "arm"))]
mod riscv {
    pub const PC: usize = 0;
    pub const RA: usize = 1;
    pub const SP: usize = 2;
    pub const GP: usize = 3;
    pub const TP: usize = 4;
    /// `a0`..`a7` follow.
    pub const A0: usize = 5;
    pub const COUNT: usize = 13;
}

/// 32-bit Arm.
#[cfg(target_arch = "arm")]
mod arm {
    pub const PC: usize = 0;
    pub const LR: usize = 1;
    pub const SP: usize = 2;
    /// `TPIDRURW`.
    pub const TP: usize = 3;
    /// `r0`..`r12` follow.
    pub const A0: usize = 4;
    pub const COUNT: usize = 17;
}
