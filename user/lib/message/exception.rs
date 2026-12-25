//! Why a server didn't do what a call asked (`Exception` in
//! `interfaces/system/rpc.capnp`).

use core::fmt;

use crate::rpc_capnp::exception::{self, Type};
use crate::value;

/// The longest reason kept, in bytes; what is longer is cut off.
const REASON: usize = 80;

/// What a caller may do about an exception.
///
/// TODO: say whether a call that failed with `Disconnected` may have run. It is the same now
/// for one that was never sent and one whose answer was lost, so a caller has to take it that
/// it may have. Needed before programs depend on objects of other machines (sap-docs,
/// `design/interfaces.md` §Failure semantics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The call is wrong, or something went wrong: asking again won't help.
    Failed,
    /// Out of some resource: asking again later may help.
    Overloaded,
    /// The server lost something it needs, for example another server: a new
    /// connection may help.
    Disconnected,
    /// The object doesn't have the method.
    Unimplemented,
}

/// A kind, and the reason in words, for people.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Exception {
    pub kind: Kind,
    reason: [u8; REASON],
    len: usize,
}

impl Exception {
    pub fn new(kind: Kind, reason: &str) -> Self {
        let len = reason.floor_char_boundary(REASON);
        let mut bytes = [0; REASON];
        bytes[..len].copy_from_slice(&reason.as_bytes()[..len]);
        Exception {
            kind,
            reason: bytes,
            len,
        }
    }

    pub fn failed(reason: &str) -> Self {
        Self::new(Kind::Failed, reason)
    }

    pub fn unimplemented() -> Self {
        Self::new(Kind::Unimplemented, "no such method")
    }

    pub fn reason(&self) -> &str {
        // Cut at a character's end by `new`.
        core::str::from_utf8(&self.reason[..self.len]).unwrap_or("")
    }

    /// The exception a message holds.
    pub fn read(exception: exception::Reader) -> Self {
        let kind = match exception.get_type() {
            Ok(Type::Overloaded) => Kind::Overloaded,
            Ok(Type::Disconnected) => Kind::Disconnected,
            Ok(Type::Unimplemented) => Kind::Unimplemented,
            // As a kind from a later version should be taken.
            Ok(Type::Failed) | Err(_) => Kind::Failed,
        };
        let reason = exception.get_reason().ok().and_then(|r| r.to_str().ok());
        Self::new(kind, reason.unwrap_or(""))
    }

    /// Write it into a message.
    pub fn write(&self, mut exception: exception::Builder) {
        exception.set_reason(self.reason());
        exception.set_type(match self.kind {
            Kind::Failed => Type::Failed,
            Kind::Overloaded => Type::Overloaded,
            Kind::Disconnected => Type::Disconnected,
            Kind::Unimplemented => Type::Unimplemented,
        });
    }
}

impl fmt::Debug for Exception {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}({:?})", self.kind, self.reason())
    }
}

impl From<value::Error> for Exception {
    fn from(error: value::Error) -> Self {
        Self::failed(error.reason())
    }
}

/// So that a server can use `?` on what it reads from a call's params.
impl From<capnp::Error> for Exception {
    fn from(_: capnp::Error) -> Self {
        Self::failed("malformed params")
    }
}

impl From<core::str::Utf8Error> for Exception {
    fn from(_: core::str::Utf8Error) -> Self {
        Self::failed("text that isn't UTF-8")
    }
}
