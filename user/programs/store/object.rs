//! What a capability to the store is to: a number the store gave the object,
//! and which of its interfaces the capability has. That is the capability's
//! badge, and also how a capability is kept in a value (`value`).

use sap_process::parent;

/// In the number of every object that is temporary: a temporary account, or a ref of
/// one's. All others are lasting, and the count both get their numbers from is always
/// lower.
pub const TEMPORARY: u64 = 1 << 57;

/// In the number of every blob, and of each of its pieces.
pub const BLOB: u64 = 1 << 58;

/// An object, as one of its interfaces. The numbers of refs, accounts and blobs are
/// taken from one count and never used again, so a capability to an object that
/// is gone is never to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object {
    Ref(u64),
    /// A ref that can't be written.
    ReadOnlyRef(u64),
    Account(u64),
    /// An account's `StorageControl`.
    Control(u64),
    Blob(u64),
    /// A blob's `BlobWriter`.
    BlobWriter(u64),
}

/// The low bits of a badge, for the interface.
const KIND_BITS: u32 = 2;

impl Object {
    /// The object a capability with `badge` is to. None if the store doesn't
    /// give such a badge.
    pub fn from_badge(badge: u64) -> Option<Self> {
        if badge >= parent::ROUTE_BADGES {
            return None;
        }
        let number = badge >> KIND_BITS;
        let is_blob = number & BLOB != 0;
        Some(match (is_blob, badge & ((1 << KIND_BITS) - 1)) {
            (false, 0) => Object::Ref(number),
            (false, 1) => Object::ReadOnlyRef(number),
            (false, 2) => Object::Account(number),
            (false, _) => Object::Control(number),
            (true, 0) => Object::Blob(number),
            (true, 1) => Object::BlobWriter(number),
            (true, _) => return None,
        })
    }

    /// Its number, and the low bits of its badge.
    fn parts(self) -> (u64, u64) {
        match self {
            Object::Ref(number) => (number, 0),
            Object::ReadOnlyRef(number) => (number, 1),
            Object::Account(number) => (number, 2),
            Object::Control(number) => (number, 3),
            Object::Blob(number) => (number, 0),
            Object::BlobWriter(number) => (number, 1),
        }
    }

    /// Never 0: no object has the number 0.
    pub fn badge(self) -> u64 {
        let (number, kind) = self.parts();
        number << KIND_BITS | kind
    }

    pub fn is_temporary(self) -> bool {
        is_temporary(self.parts().0)
    }
}

/// Whether the object `number` is temporary.
pub fn is_temporary(number: u64) -> bool {
    number & TEMPORARY != 0
}
