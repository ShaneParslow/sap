//! Kernel object types: what `UNTYPED_RETYPE` makes and `CNODE_IDENTIFY`
//! reports. Their sizes are the kernel's own business: a retype names the
//! type, and the kernel takes as much of the untyped memory as it needs.

pub const UNTYPED: usize = 0;
pub const TCB: usize = 1;
pub const ENDPOINT: usize = 2;
pub const NOTIFICATION: usize = 3;
pub const CNODE: usize = 4;
pub const REPLY: usize = 9;
/// The right to make handlers for the machine's interrupt lines, and the use
/// of one line: never made by retype, only reported by `CNODE_IDENTIFY`.
pub const INTERRUPT_CONTROL: usize = 11;
pub const INTERRUPT_HANDLER: usize = 12;
/// Signals a notification at a set time.
pub const TIMER: usize = 13;

// What address spaces are made of, the same on every machine so far.
pub const PAGE_TABLE: usize = 5;
pub const FRAME_4K: usize = 6;
pub const FRAME_2M: usize = 7;
pub const FRAME_1G: usize = 8;
/// The ASID pool: never made by retype, only reported by `CNODE_IDENTIFY`.
pub const ASID_POOL: usize = 10;

/// Most objects one retype creates.
pub const MAX_RETYPE_COUNT: usize = 256;
