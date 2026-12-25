//! 32-bit Arm: the ELF machine and the one relocation type sap programs have.

/// The ELF machine of programs this loader runs.
pub const MACHINE: u16 = elf::abi::EM_ARM;
/// A relative relocation: the load address plus the addend. Arm keeps addends in the
/// words that are relocated unless asked otherwise, as sap programs do (the linker's
/// `-z rela`).
pub const RELATIVE: u32 = elf::abi::R_ARM_RELATIVE;
