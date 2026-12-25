//! Architecture layer: the program's first instruction.

#[cfg(target_arch = "arm")]
mod arm;
#[cfg(target_arch = "riscv64")]
mod riscv;
