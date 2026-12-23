//! What a capability to the store is to: a number the store gave the object,
//! and which of its interfaces the capability has. That is the capability's
//! badge, and also how a capability is kept in a value (`value`).

use sap_process::parent;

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

    /// Never 0: no object has the number 0.
    pub fn badge(self) -> usize {
        let (number, kind) = match self {
            Object::Ref(number) => (number, 0),
            Object::ReadOnlyRef(number) => (number, 1),
            Object::Account(number) => (number, 2),
            Object::Control(number) => (number, 3),
        };
        (number << KIND_BITS) as usize | kind
    }
}
