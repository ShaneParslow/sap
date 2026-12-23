//! `OwnedSlot`: a capability kept in a slot of its own for as long as a value
//! lives, like a `Box`.

use super::{alloc, free, slot};

/// A slot from the allocator. When dropped, the capability in it is deleted and
/// the slot is free again.
#[derive(Debug)]
pub struct OwnedSlot(usize);

impl OwnedSlot {
    /// An empty one, or none if there are no more slots.
    pub fn empty() -> Option<Self> {
        alloc().map(OwnedSlot)
    }

    /// One with the capability of slot `from`, which is moved: for one that
    /// arrived with a message, where the next one's will. None if there is no
    /// capability there, or no slot for it.
    pub fn take(from: usize) -> Option<Self> {
        let owned = Self::empty()?;
        slot(owned.0).move_from(slot(from)).ok()?;
        Some(owned)
    }

    pub fn number(&self) -> usize {
        self.0
    }
}

impl From<&OwnedSlot> for usize {
    fn from(owned: &OwnedSlot) -> usize {
        owned.0
    }
}

impl Drop for OwnedSlot {
    fn drop(&mut self) {
        // One that isn't empty can't be anybody else's.
        if slot(self.0).delete().is_ok() {
            free(self.0);
        }
    }
}
