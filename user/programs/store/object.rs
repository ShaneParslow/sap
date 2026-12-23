//! What a capability to the store is to: a number the store gave the object,
//! and which of its interfaces the capability has. That is the capability's
//! badge, and also how a capability is kept in a value (`value`).

use sap_process::parent;

/// In the number of every object that is temporary: a temporary account, or a ref of
/// one's. All others are lasting, and the count both get their numbers from is always
/// lower.
pub const TEMPORARY: u64 = 1 << 57;

/// An object, as one of its interfaces. The numbers of refs and of accounts are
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
}

/// The low bits of a badge, for the interface.
const KIND_BITS: u32 = 2;

impl Object {
    /// The object a capability with `badge` is to. None if the store doesn't
    /// give such a badge.
    pub fn from_badge(badge: usize) -> Option<Self> {
        if badge >= parent::ROUTE_BADGES {
            return None;
        }
        let number = badge as u64 >> KIND_BITS;
        Some(match badge & ((1 << KIND_BITS) - 1) {
            0 => Object::Ref(number),
            1 => Object::ReadOnlyRef(number),
            2 => Object::Account(number),
            _ => Object::Control(number),
        })
    }

    /// Its number, and the low bits of its badge.
    fn parts(self) -> (u64, usize) {
        match self {
            Object::Ref(number) => (number, 0),
            Object::ReadOnlyRef(number) => (number, 1),
            Object::Account(number) => (number, 2),
            Object::Control(number) => (number, 3),
        }
    }

    /// Never 0: no object has the number 0.
    pub fn badge(self) -> usize {
        let (number, kind) = self.parts();
        (number << KIND_BITS) as usize | kind
    }

    pub fn is_temporary(self) -> bool {
        is_temporary(self.parts().0)
    }
}

/// Whether the object `number` is temporary.
pub fn is_temporary(number: u64) -> bool {
    number & TEMPORARY != 0
}
