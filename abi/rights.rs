//! Capability rights, as in seL4: what a capability allows on its object.
//!
//! For notifications: WRITE = may signal, READ = may wait or poll.
//! For endpoints: WRITE = may send or call, READ = may receive, GRANT = may
//! send capabilities, GRANT_REPLY = replies to this caller's calls may carry
//! capabilities. For frames: READ and WRITE as mapped.

pub const WRITE: usize = 1 << 0;
pub const READ: usize = 1 << 1;
pub const GRANT: usize = 1 << 2;
pub const GRANT_REPLY: usize = 1 << 3;
pub const ALL: usize = WRITE | READ | GRANT | GRANT_REPLY;
