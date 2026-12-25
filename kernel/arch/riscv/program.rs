//! What the root task's image consists of on RISC-V (`crate::root_task`).

/// The ELF machine.
pub const MACHINE: u16 = elf::abi::EM_RISCV;
/// A relative relocation: the load address plus the addend.
pub const RELATIVE: u32 = elf::abi::R_RISCV_RELATIVE;
