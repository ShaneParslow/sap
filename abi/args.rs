//! Where each invocation's arguments go: message word indices, and extra
//! capability indices (named `..._CAP`). One module per label in `label`;
//! the kernel decodes with these and `sap-sys` encodes with them.

/// CNODE_REVOKE, CNODE_DELETE, CNODE_IDENTIFY and CNODE_READ_BADGE: a slot
/// in the invoked CNode.
pub mod cnode_slot {
    /// The slot's capability address, resolved from the invoked CNode.
    pub const INDEX: usize = 0;
    /// How many bits of the address to resolve; the full word width names
    /// a slot of a single-level space by its number.
    pub const DEPTH: usize = 1;
    pub const LENGTH: usize = 2;
}

/// CNODE_READ_BADGE: which endpoint, besides the slot (`cnode_slot`), and
/// the result words.
pub mod cnode_read_badge {
    /// An extra capability: the endpoint asked about, with the READ right.
    pub const ENDPOINT_CAP: usize = 0;

    /// Result: the rights (`rights`) of the capability in the slot, WRITE among
    /// them, if it is to that endpoint and may send to it, else 0.
    pub const RIGHTS: usize = 0;
    /// Result: its badge, or 0 if `RIGHTS` is 0.
    pub const BADGE: usize = 1;
    pub const RESULT_LENGTH: usize = 2;
}

/// CNODE_COPY, CNODE_MINT and CNODE_MOVE: a destination slot in the invoked
/// CNode and a source slot in the space of `SOURCE_ROOT_CAP`.
pub mod cnode_copy {
    pub const DEST_INDEX: usize = 0;
    pub const DEST_DEPTH: usize = 1;
    pub const SOURCE_INDEX: usize = 2;
    pub const SOURCE_DEPTH: usize = 3;
    /// COPY and MINT: the most rights the copy gets (`crate::rights`).
    pub const RIGHTS: usize = 4;
    /// MINT: for an unbadged endpoint or notification capability, the
    /// badge; for a CNode capability, its new guard (bits 0..6 = guard
    /// size, the rest = guard value).
    pub const DATA: usize = 5;

    pub const MOVE_LENGTH: usize = 4;
    pub const COPY_LENGTH: usize = 5;
    pub const MINT_LENGTH: usize = 6;

    /// The root CNode the source address is resolved from.
    pub const SOURCE_ROOT_CAP: usize = 0;

    /// The bits of `DATA` that give a CNode's guard size.
    pub const GUARD_SIZE_BITS: usize = 6;
}

/// UNTYPED_RETYPE: create `COUNT` objects, with capabilities in the slot named
/// by `DEST_INDEX` and `DEST_DEPTH` in the space of `ROOT_CAP` and in those
/// after it, all of the same CNode.
pub mod untyped_retype {
    /// The object type (`crate::object`).
    pub const OBJECT_TYPE: usize = 0;
    /// For untyped memory: log2 of its size in bytes. For a CNode: log2 of
    /// its slot count. Ignored for other types.
    pub const SIZE_BITS: usize = 1;
    pub const DEST_INDEX: usize = 2;
    pub const DEST_DEPTH: usize = 3;
    pub const COUNT: usize = 4;
    pub const LENGTH: usize = 5;

    pub const ROOT_CAP: usize = 0;
}

/// PAGE_TABLE_MAP: install the invoked page table in an address space.
pub mod page_table_map {
    pub const VADDR: usize = 0;
    /// Unused.
    pub const ATTRIBUTES: usize = 1;
    pub const LENGTH: usize = 2;

    /// The address space: a root page table with an ASID.
    pub const VSPACE_CAP: usize = 0;
}

/// FRAME_MAP: map the invoked frame in an address space.
pub mod frame_map {
    /// Aligned to the frame's size.
    pub const VADDR: usize = 0;
    /// `crate::rights`, masked by the capability's.
    pub const RIGHTS: usize = 1;
    /// `crate::attr` flags.
    pub const ATTRIBUTES: usize = 2;
    pub const LENGTH: usize = 3;

    /// The address space: a root page table with an ASID.
    pub const VSPACE_CAP: usize = 0;
}

/// FRAME_GET_ADDRESS's result words.
pub mod frame_get_address {
    /// The frame's physical address.
    pub const ADDRESS: usize = 0;
    pub const LENGTH: usize = 1;
}

/// ASID_POOL_ASSIGN.
pub mod asid_pool_assign {
    /// An unmapped page table, to become an address space's root.
    pub const PAGE_TABLE_CAP: usize = 0;
}

/// TCB_CONFIGURE.
pub mod tcb_configure {
    /// The IPC buffer's address in the thread's address space; ignored
    /// without `IPC_BUFFER_CAP`.
    pub const IPC_BUFFER: usize = 0;
    pub const LENGTH: usize = 1;

    /// The root CNode of the thread's capability space.
    pub const CSPACE_CAP: usize = 0;
    /// The root page table of its address space.
    pub const VSPACE_CAP: usize = 1;
    /// The frame holding its IPC buffer (optional).
    pub const IPC_BUFFER_CAP: usize = 2;
}

/// TCB_WRITE_REGISTERS. Not allowed on the calling thread.
pub mod tcb_write_registers {
    /// `RESUME` or 0.
    pub const FLAGS: usize = 0;
    /// How many registers follow, in `crate::reg` order.
    pub const COUNT: usize = 1;
    pub const FIRST_REGISTER: usize = 2;

    /// Resume the thread afterwards.
    pub const RESUME: usize = 1 << 0;
}

/// TCB_READ_REGISTERS. Not allowed on the calling thread.
pub mod tcb_read_registers {
    /// How many registers to read, in `crate::reg` order; they come back as
    /// result words from 0.
    pub const COUNT: usize = 0;
    pub const LENGTH: usize = 1;
}

/// TCB_SET_PRIORITY and TCB_SET_MC_PRIORITY.
pub mod tcb_set_priority {
    /// The new priority, or maximum controlled priority.
    pub const VALUE: usize = 0;
    pub const LENGTH: usize = 1;

    /// A thread whose maximum controlled priority is at least `VALUE`.
    pub const AUTHORITY_CAP: usize = 0;
}

/// TCB_SET_CPU.
pub mod tcb_set_cpu {
    /// The number of the CPU, from 0 on: less than `crate::root_task::BootInfo::cpus`.
    pub const CPU: usize = 0;
    pub const LENGTH: usize = 1;
}

/// TCB_BIND_NOTIFICATION.
pub mod tcb_bind_notification {
    /// A notification capability with the read right.
    pub const NOTIFICATION_CAP: usize = 0;
}

/// TCB_SET_FAULT_HANDLER.
pub mod tcb_set_fault_handler {
    /// An endpoint capability with the write right; absent to clear.
    pub const ENDPOINT_CAP: usize = 0;
}

/// INTERRUPT_MAKE_HANDLER: put the handler for `LINE` in the slot named by
/// `DEST_INDEX` and `DEST_DEPTH` in the space of `ROOT_CAP`.
pub mod interrupt_make_handler {
    /// The line's number, as the machine's interrupt controller counts.
    pub const LINE: usize = 0;
    pub const DEST_INDEX: usize = 1;
    pub const DEST_DEPTH: usize = 2;
    pub const LENGTH: usize = 3;

    pub const ROOT_CAP: usize = 0;
}

/// INTERRUPT_SET_NOTIFICATION.
pub mod interrupt_set_notification {
    /// The notification, with the WRITE right.
    pub const NOTIFICATION_CAP: usize = 0;
}

/// TIMER_SET_NOTIFICATION.
pub mod timer_set_notification {
    /// The notification, with the WRITE right.
    pub const NOTIFICATION_CAP: usize = 0;
}

/// TIMER_ARM.
pub mod timer_arm {
    /// When to signal: a time as user mode reads it (`rdtime` on RISC-V), in
    /// units of `root_task::BootInfo::timer_hz`.
    pub const DEADLINE: usize = 0;
    pub const LENGTH: usize = 1;
}
