//! What the root task's image consists of on 32-bit Arm (`crate::root_task`).

/// The ELF machine.
pub const MACHINE: u16 = elf::abi::EM_ARM;
/// A relative relocation: the load address plus the addend.
pub const RELATIVE: u32 = elf::abi::R_ARM_RELATIVE;
