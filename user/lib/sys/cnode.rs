//! CNode invocations. A slot is named by a CNode capability and an
//! (index, depth) pair within it; for a single-level CNode, the depth is
//! the full word, and the index is the slot number.

use sap_abi::args::{cnode_copy, cnode_read_badge, cnode_slot};
use sap_abi::{identify, label};

use crate::sys::{Error, invoke};

/// The depth that names a slot of a single-level CNode by its number.
pub const WORD: usize = usize::BITS as usize;

/// What a capability is, without invoking it (`SlotRef::identify`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Its object type (`sap_abi::object`).
    pub object_type: usize,
    /// `sap_abi::identify` flags.
    pub flags: usize,
    /// For untyped memory: log2 of its size, and its physical address; 0
    /// for anything else.
    pub size_bits: usize,
    pub paddr: usize,
}

/// A capability that sends to an endpoint, as whoever receives there sees it
/// (`SlotRef::sender_on`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sender {
    pub badge: u64,
    /// `sap_abi::rights`: WRITE, and whether capabilities can go with messages
    /// (GRANT) and come with replies (GRANT_REPLY).
    pub rights: usize,
}

impl Identity {
    /// No other capability names the same object.
    pub fn exclusive(&self) -> bool {
        self.flags & identify::EXCLUSIVE != 0
    }

    /// A frame or page table mapped somewhere.
    pub fn mapped(&self) -> bool {
        self.flags & identify::MAPPED != 0
    }

    /// Capabilities derived from it are still there.
    pub fn has_children(&self) -> bool {
        self.flags & identify::HAS_CHILDREN != 0
    }
}

/// A slot: the CNode capability addressed through, the index and depth.
#[derive(Clone, Copy, Debug)]
pub struct SlotRef {
    pub root: usize,
    pub index: usize,
    pub depth: usize,
}

impl SlotRef {
    /// Slot `index` of the CNode capability at `root` in this thread's own
    /// capability space, named at full depth.
    pub const fn new(root: usize, index: usize) -> Self {
        Self {
            root,
            index,
            depth: WORD,
        }
    }

    pub fn copy_from(self, src: SlotRef, rights: usize) -> Result<(), Error> {
        let mut words = [0; cnode_copy::COPY_LENGTH];
        self.fill_copy(&mut words, src);
        words[cnode_copy::RIGHTS] = rights as u64;
        invoke(self.root, label::CNODE_COPY, &words, &[src.root]).map(drop)
    }

    pub fn mint_from(self, src: SlotRef, rights: usize, data: u64) -> Result<(), Error> {
        let mut words = [0; cnode_copy::MINT_LENGTH];
        self.fill_copy(&mut words, src);
        words[cnode_copy::RIGHTS] = rights as u64;
        words[cnode_copy::DATA] = data;
        invoke(self.root, label::CNODE_MINT, &words, &[src.root]).map(drop)
    }

    pub fn move_from(self, src: SlotRef) -> Result<(), Error> {
        let mut words = [0; cnode_copy::MOVE_LENGTH];
        self.fill_copy(&mut words, src);
        invoke(self.root, label::CNODE_MOVE, &words, &[src.root]).map(drop)
    }

    pub fn delete(self) -> Result<(), Error> {
        invoke(self.root, label::CNODE_DELETE, &self.slot_words(), &[]).map(drop)
    }

    pub fn revoke(self) -> Result<(), Error> {
        invoke(self.root, label::CNODE_REVOKE, &self.slot_words(), &[]).map(drop)
    }

    /// Describe the capability in the slot without invoking it. Use this
    /// before invoking a capability someone else sent: invoking one of
    /// unexpected type does what that type does (on an endpoint, it calls).
    pub fn identify(self) -> Result<Identity, Error> {
        let r = invoke(self.root, label::CNODE_IDENTIFY, &self.slot_words(), &[])?;
        Ok(Identity {
            object_type: r[identify::OBJECT_TYPE] as usize,
            flags: r[identify::FLAGS] as usize,
            size_bits: r[identify::SIZE_BITS] as usize,
            paddr: r[identify::PADDR] as usize,
        })
    }

    /// The badge of the capability in the slot, if it sends to `endpoint`,
    /// an endpoint this thread may receive on; none if it is any other
    /// capability. This is how a server recognises an object of its own
    /// that a client passes to it.
    pub fn badge_on(self, endpoint: usize) -> Result<Option<u64>, Error> {
        let sender = self.sender_on(endpoint)?;
        Ok(sender.map(|sender| sender.badge))
    }

    /// As `badge_on`, with the capability's rights.
    pub fn sender_on(self, endpoint: usize) -> Result<Option<Sender>, Error> {
        let words = self.slot_words();
        let r = invoke(self.root, label::CNODE_READ_BADGE, &words, &[endpoint])?;
        let sender = Sender {
            badge: r[cnode_read_badge::BADGE],
            rights: r[cnode_read_badge::RIGHTS] as usize,
        };
        Ok((sender.rights != 0).then_some(sender))
    }

    /// The message words naming this slot (`sap_abi::args::cnode_slot`).
    fn slot_words(self) -> [u64; cnode_slot::LENGTH] {
        let mut words = [0; cnode_slot::LENGTH];
        words[cnode_slot::INDEX] = self.index as u64;
        words[cnode_slot::DEPTH] = self.depth as u64;
        words
    }

    /// Fill in the destination (this slot) and source words of a copy,
    /// mint or move (`sap_abi::args::cnode_copy`).
    fn fill_copy(self, words: &mut [u64], src: SlotRef) {
        words[cnode_copy::DEST_INDEX] = self.index as u64;
        words[cnode_copy::DEST_DEPTH] = self.depth as u64;
        words[cnode_copy::SOURCE_INDEX] = src.index as u64;
        words[cnode_copy::SOURCE_DEPTH] = src.depth as u64;
    }
}
