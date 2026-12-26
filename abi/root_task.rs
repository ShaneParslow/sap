//! What the kernel hands the root task, the first user program: the slots
//! it fills in the root task's CNode and the boot information page. This
//! part is platform-specific: only the root task reads it, and turns it
//! into capabilities for everything else.

use crate::{AddressRange, SlotRange};

/// Slots of the root task's CNode (the root of its capability space) that
/// the kernel fills at boot, so the root task can name its own objects.
/// Separate from a thread's own slots inside its TCB, which hold the
/// capabilities the kernel needs to run it and which no thread can address.
pub mod slot {
    pub const NULL: usize = 0;
    /// The root task's thread.
    pub const TCB: usize = 1;
    /// The root task's CNode itself, so it can invoke it.
    pub const CNODE: usize = 2;
    /// The root of its address space.
    pub const VSPACE: usize = 3;
    pub const BOOT_INFO: usize = 4;
    /// The ASID pool: assigns identifiers to new address spaces.
    pub const ASID_POOL: usize = 5;
    /// The frame of its IPC buffer.
    pub const IPC_BUFFER: usize = 6;
    /// The interrupt control capability: makes the handlers of the machine's
    /// interrupt lines.
    pub const INTERRUPT_CONTROL: usize = 7;
    /// The first slot of the ranges listed in `BootInfo`.
    pub const FIRST_FREE: usize = 8;
}

/// One untyped memory region the root task receives, in `BootInfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UntypedDesc {
    pub paddr: usize,
    pub size_bits: u8,
    /// Nonzero if it is device memory: registers, not RAM. Only smaller
    /// device memory and frames can be made from it, and it is never zeroed.
    pub is_device: u8,
    pub _pad: [u8; 6],
}

/// The most untyped regions `BootInfo` lists: as many as fill its page.
pub const MAX_BOOT_UNTYPED: usize = 230;

/// What the kernel tells the root task at startup, in a read-only page
/// whose address arrives in the root task's first argument register.
#[repr(C)]
pub struct BootInfo {
    /// How many CPUs there are. They are numbered from 0 on; the root task runs on 0
    /// (`crate::label::TCB_SET_CPU`).
    pub cpus: usize,
    /// Ticks per second of the time counter, which user mode reads with
    /// `rdtime` on RISC-V.
    pub timer_hz: u64,
    /// Nonzero if user mode may use CHERI capabilities, whose registers the
    /// kernel saves whole.
    pub cheri: usize,
    /// Address of the root task's IPC buffer.
    pub ipc_buffer: usize,
    /// Addresses in whole pages, with nothing mapped at them, for the root task to use.
    pub addresses: AddressRange,
    /// Every address a program may use is below this.
    pub user_end: usize,
    /// log2 of the number of slots in the root task's CNode.
    pub cnode_radix: usize,
    /// Slots the root task may use.
    pub empty: SlotRange,
    /// Frames holding the root task's image, stack and boot pages.
    pub image_frames: SlotRange,
    /// Page tables of the root task's address space.
    pub image_paging: SlotRange,
    /// The firmware's description of the machine, a flattened device tree:
    /// the read-only frames holding it, in order, where it starts in the
    /// first, and its length in bytes. Empty if there is none.
    pub device_tree: SlotRange,
    pub device_tree_offset: usize,
    pub device_tree_size: usize,
    /// Untyped memory, described in order in `untyped_list`: all RAM the
    /// kernel doesn't use, then device memory (`UntypedDesc::is_device`),
    /// which is every other physical address but those of the devices the
    /// kernel uses. There may be nothing at an address of device memory.
    pub untyped: SlotRange,
    pub untyped_list: [UntypedDesc; MAX_BOOT_UNTYPED],
}

/// The size of the page holding `BootInfo`.
const BOOT_INFO_PAGE: usize = 4096;
const _: () = assert!(core::mem::size_of::<BootInfo>() <= BOOT_INFO_PAGE);
