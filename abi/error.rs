//! Error codes: the label of a kernel invocation's reply, and the value of
//! the error register an IPC or notification call returns.

pub const OK: usize = 0;
pub const INVALID_ARGUMENT: usize = 1;
/// A capability is the wrong type or lacks a right.
pub const INVALID_CAPABILITY: usize = 2;
/// The invocation label isn't valid for this object.
pub const ILLEGAL_OPERATION: usize = 3;
pub const RANGE_ERROR: usize = 4;
pub const ALIGNMENT_ERROR: usize = 5;
/// A capability address didn't resolve to a slot.
pub const FAILED_LOOKUP: usize = 6;
/// The message was shorter than the invocation needs.
pub const TRUNCATED_MESSAGE: usize = 7;
/// The destination slot isn't empty.
pub const DELETE_FIRST: usize = 8;
/// The capability has children that must be revoked first.
pub const REVOKE_FIRST: usize = 9;
pub const NOT_ENOUGH_MEMORY: usize = 10;
/// A CALL was delivered, but the receiver can't reply: it gave no reply
/// object, or the reply object was deleted before it replied.
pub const NO_REPLY: usize = 11;
