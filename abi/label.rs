//! Invocation labels: the operation a `CALL` on a kernel object asks for.
//! Each label's message words and extra capabilities are laid out in the
//! `args` module of the same name; the reply's label is an `error` code.

// CNodes. Each names a slot in the invoked CNode by an address and a depth
// (`args::cnode_slot`).

/// Delete every capability derived from the one in the slot.
pub const CNODE_REVOKE: usize = 1;
/// Delete the capability in the slot.
pub const CNODE_DELETE: usize = 2;
/// Derive a copy of a capability, with at most the given rights, into the
/// slot (`args::cnode_copy`).
pub const CNODE_COPY: usize = 3;
/// Like COPY, also setting the copy's badge, or a CNode's guard
/// (`args::cnode_copy::DATA`).
pub const CNODE_MINT: usize = 4;
/// Move a capability into the slot; the source ends empty
/// (`args::cnode_copy`, without rights).
pub const CNODE_MOVE: usize = 5;
/// Describe the capability in the slot without invoking it: invoking a
/// capability of unknown type can do anything its type does (on an
/// endpoint, it is an IPC call). Results in `crate::identify`;
/// FAILED_LOOKUP if the slot is empty.
pub const CNODE_IDENTIFY: usize = 23;
/// Ask whether the capability in the slot sends to the endpoint named as
/// extra capability (`args::cnode_read_badge`), and with which badge and
/// rights. Only told to whoever may receive on that endpoint: how a server recognises
/// its own objects among the capabilities it is given. FAILED_LOOKUP if the
/// slot is empty.
pub const CNODE_READ_BADGE: usize = 24;

// Untyped memory.

/// Create objects from untyped memory, with capabilities to them in a
/// range of empty slots (`args::untyped_retype`).
pub const UNTYPED_RETYPE: usize = 6;

// Address spaces, as in seL4 on RISC-V, on every machine so far.

/// Install the page table at the first level below the root that has no
/// table for the address (`args::page_table_map`).
pub const PAGE_TABLE_MAP: usize = 7;
/// Remove the page table from its address space and clear it.
pub const PAGE_TABLE_UNMAP: usize = 8;
/// Map the frame (`args::frame_map`). The page tables above the address
/// must already be mapped (FAILED_LOOKUP otherwise).
pub const FRAME_MAP: usize = 9;
pub const FRAME_UNMAP: usize = 10;
/// The frame's physical address, for device drivers
/// (`args::frame_get_address`).
pub const FRAME_GET_ADDRESS: usize = 11;
/// Make an unmapped page table the root of a new address space with a free
/// ASID (`args::asid_pool_assign`).
pub const ASID_POOL_ASSIGN: usize = 12;

// Threads.

/// Set the capability space, address space and IPC buffer the thread runs
/// with (`args::tcb_configure`). The thread keeps copies of the
/// capabilities.
pub const TCB_CONFIGURE: usize = 13;
/// Set registers of another thread (`args::tcb_write_registers`).
pub const TCB_WRITE_REGISTERS: usize = 14;
/// Read registers of another thread, as result words in `crate::reg` order
/// (`args::tcb_read_registers`).
pub const TCB_READ_REGISTERS: usize = 15;
pub const TCB_RESUME: usize = 16;
pub const TCB_SUSPEND: usize = 17;
/// Set the thread's priority, within an authority thread's maximum
/// controlled priority (`args::tcb_set_priority`).
pub const TCB_SET_PRIORITY: usize = 18;
/// Set the thread's maximum controlled priority, the same way.
pub const TCB_SET_MC_PRIORITY: usize = 19;
/// Bind a notification to the thread: signals on it also wake the thread
/// from RECV on any endpoint (`args::tcb_bind_notification`).
pub const TCB_BIND_NOTIFICATION: usize = 20;
pub const TCB_UNBIND_NOTIFICATION: usize = 21;
/// Set the endpoint the thread's faults are delivered to (`crate::fault`),
/// or clear it (`args::tcb_set_fault_handler`).
pub const TCB_SET_FAULT_HANDLER: usize = 22;
/// Have the thread, not the caller itself, run on another CPU from now on
/// (`args::tcb_set_cpu`). At first it runs on the one that the thread runs on
/// which made it. The kernel never moves a thread by itself.
pub const TCB_SET_CPU: usize = 31;

// Interrupts from devices.

/// On the interrupt control capability: put the handler capability for an
/// interrupt line in an empty slot (`args::interrupt_make_handler`). A line
/// has at most one handler, besides copies of it (REVOKE_FIRST).
pub const INTERRUPT_MAKE_HANDLER: usize = 25;
/// On a handler: the notification the line's interrupts signal from now on,
/// with its capability's badge (`args::interrupt_set_notification`).
pub const INTERRUPT_SET_NOTIFICATION: usize = 26;
/// On a handler: ready for the line's next interrupt. The first
/// acknowledgement turns the line on; after an interrupt, the line raises no
/// other until this is called, once the device has been dealt with. What the
/// device does between the two may not interrupt again (QEMU's controller
/// forgets it), so a driver looks at the device once more afterwards. Does
/// nothing to a line without a notification.
pub const INTERRUPT_ACKNOWLEDGE: usize = 27;

// Timers.

/// The notification the timer signals from now on, with its capability's
/// badge (`args::timer_set_notification`). Disarms the timer.
pub const TIMER_SET_NOTIFICATION: usize = 28;
/// Signal once, at a deadline (`args::timer_arm`), instead of at the one the
/// timer had if it was armed; at once if the deadline has passed. A timer
/// without a notification, or whose notification is gone, can't be armed
/// (INVALID_CAPABILITY).
pub const TIMER_ARM: usize = 29;
/// Don't signal until armed again. The timer may have signalled already.
pub const TIMER_DISARM: usize = 30;
