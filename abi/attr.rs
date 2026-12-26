//! Attributes of a frame mapping (`FRAME_MAP`'s `args::frame_map::ATTRIBUTES`).

/// Map without execute permission.
pub const EXECUTE_NEVER: usize = 1 << 0;
/// The page may hold CHERI capabilities: tagged capabilities can be stored
/// to it and keep their tags when loaded. For a process's private pages,
/// not frames shared with another address space. Ignored by a kernel
/// without CHERI.
pub const CAPABILITIES: usize = 1 << 1;
/// Reads and writes of the page go to memory itself and not to the caches: for memory
/// that a device uses too, which may not see what is in those. Slower, so for nothing
/// else. What was written to the frame before is in memory once it is mapped.
///
/// Only for frames of 4 KiB, and not together with other mappings of the frame that are
/// without this: what is read then may be old. Registers of devices are always mapped so.
///
/// TODO: this does nothing on RISC-V, where QEMU's devices see the caches. The D1's don't:
/// before one of its drivers uses this (`kernel/arch/riscv/paging/entry.rs`).
pub const UNCACHED: usize = 1 << 2;
