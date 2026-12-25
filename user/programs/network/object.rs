//! What a capability to this program is to, by its badge.

use sap_process::parent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object {
    /// The export, which is every client's.
    Network,
    /// The connection with this number (`tcp`), and the listener.
    Connection(u64),
    Listener(u64),
}

/// The bit of a badge that says which of the two it is.
const IS_LISTENER: u64 = 1;

impl Object {
    /// The object a capability with `badge` is to. None for one to a channel, which is to
    /// nothing.
    pub fn from_badge(badge: u64) -> Option<Self> {
        if parent::export_called(badge).is_some() {
            return Some(Object::Network);
        }
        if badge >= parent::ROUTE_BADGES {
            return None;
        }
        let number = badge >> 1;
        Some(match badge & IS_LISTENER {
            0 => Object::Connection(number),
            _ => Object::Listener(number),
        })
    }

    /// The badge of capabilities to it, never 0, as no number is. The export's are the
    /// supervisor's to make.
    pub fn badge(self) -> u64 {
        match self {
            Object::Network => unreachable!("not made here"),
            Object::Connection(number) => number << 1,
            Object::Listener(number) => number << 1 | IS_LISTENER,
        }
    }
}
