//! Capabilities that travel with messages. A capability can't go through a
//! ring, which carries bytes; the kernel has to move it. So each direction of
//! a channel has a CNode of `SLOTS` slots, the receiver's, which the sender
//! may only put capabilities into (`sap_abi::rights`).
//!
//! Both ends use its slots in turn, so a record says only how many
//! capabilities come with its message (`Outbox` puts them in before the
//! record is published, `Landing` takes them out before it is released). The
//! sender knows a slot is free again once the consumer has passed the record
//! whose capability was in it.

use sap_ring::{Producer, Space};
use sap_sys::abi::{error, rights};
use sap_sys::cnode::{SlotRef, WORD};
use sap_sys::endpoint::Give;

use crate::Error;

/// The most capabilities that come with one message.
pub const MAX_CAPABILITIES: usize = 16;

/// The slots of a CNode that capabilities travel through, and log2 of it.
pub const SLOT_BITS: usize = 5;
const SLOTS: usize = 1 << SLOT_BITS;
const _: () = assert!(MAX_CAPABILITIES <= SLOTS);

/// What an end needs to send and receive capabilities, as capabilities and
/// slots of its process.
#[derive(Clone, Copy, Debug)]
pub struct Capabilities {
    /// The root CNode of the process.
    pub space: usize,
    /// The CNode this end receives through, of `1 << SLOT_BITS` slots, empty
    /// at first, without a guard.
    pub inbound: usize,
    /// The CNode the other end receives through, with only the WRITE right.
    pub outbound: usize,
    /// The first of `MAX_CAPABILITIES` empty slots of `space`, where the
    /// capabilities of the message received last are.
    pub landing: usize,
}

/// The capabilities that came with a message: in slots of the receiver's
/// space, until the channel's next message is received. What isn't moved or
/// copied out by then is deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Received {
    first: usize,
    count: usize,
    /// Bit `i` set: capability `i` arrived.
    present: u32,
}

impl Received {
    /// The `count` capabilities in the slots from `first`, all there.
    pub fn all(first: usize, count: usize) -> Self {
        assert!(count <= MAX_CAPABILITIES);
        Received {
            first,
            count,
            present: (1 << count) - 1,
        }
    }

    /// Move them into the `room` empty slots from `first` of the root CNode
    /// `space`: those that fit, each at the same place among them.
    pub fn moved(&self, space: usize, first: usize, room: usize) -> Self {
        let mut present = 0;
        for i in 0..self.count.min(room) {
            if let Some(slot) = self.get(i) {
                let moved = SlotRef::new(space, first + i).move_from(SlotRef::new(space, slot));
                present |= u32::from(moved.is_ok()) << i;
            }
        }
        Received {
            first,
            count: self.count,
            present,
        }
    }

    /// How many the sender sent, counting those that didn't arrive.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The slot capability `i` is in. None if the sender sent fewer, or if
    /// there was none to deliver: what it named was no capability, or was
    /// revoked on the way.
    pub fn get(&self, i: usize) -> Option<usize> {
        let arrived = i < self.count && self.present & (1 << i) != 0;
        arrived.then_some(self.first + i)
    }
}

/// The sending half.
pub struct Outbox {
    cnode: usize,
    space: usize,
    /// How many capabilities were ever sent; the next goes into slot
    /// `sent % SLOTS`.
    sent: usize,
    /// For each slot, the position in the ring just past the record its last
    /// capability came with.
    used_until: [Option<usize>; SLOTS],
}

impl Outbox {
    pub fn new(capabilities: &Capabilities) -> Self {
        Outbox {
            cnode: capabilities.outbound,
            space: capabilities.space,
            sent: 0,
            used_until: [None; SLOTS],
        }
    }

    /// What must be free in the ring before `count` more slots are. None if
    /// they never were in use.
    pub fn needs(&self, count: usize) -> Option<Space> {
        // Slots free up in the order they were used, so the last decides.
        let last = (self.sent + count).checked_sub(1)?;
        self.used_until[last % SLOTS].map(Space::Released)
    }

    /// Put `gives` into the next slots, which are free. One that can't be
    /// given is left out: the receiver finds its place empty.
    pub fn put(&mut self, gives: &[Give]) -> Result<(), Error> {
        for (i, give) in gives.iter().enumerate() {
            let slot = SlotRef {
                root: self.cnode,
                index: (self.sent + i) % SLOTS,
                depth: SLOT_BITS,
            };
            let from = SlotRef::new(self.space, give.cptr);
            let put = match give.moved {
                true => slot.move_from(from),
                false => slot.copy_from(from, rights::ALL),
            };

            // The receiver released the slot without emptying it.
            if put.is_err_and(|e| e.0 == error::DELETE_FIRST) {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }

    /// Note that the last record `producer` published brought the `count`
    /// capabilities put last.
    pub fn published(&mut self, count: usize, producer: &Producer) {
        for _ in 0..count {
            self.used_until[self.sent % SLOTS] = Some(producer.position());
            self.sent = self.sent.wrapping_add(1);
        }
    }
}

/// The receiving half.
pub struct Landing {
    cnode: usize,
    space: usize,
    first: usize,
    /// How many capabilities ever arrived; the next is in slot
    /// `taken % SLOTS`.
    taken: usize,
    /// What the last message brought.
    last: Received,
}

impl Landing {
    pub fn new(capabilities: &Capabilities) -> Self {
        Landing {
            cnode: capabilities.inbound,
            space: capabilities.space,
            first: capabilities.landing,
            taken: 0,
            last: Received::default(),
        }
    }

    /// Delete what is left of the last message's capabilities.
    pub fn clear(&mut self) {
        for i in 0..self.last.count {
            if let Some(slot) = self.last.get(i) {
                let _ = SlotRef::new(self.space, slot).delete();
            }
        }
        self.last = Received::default();
    }

    /// Take the next `count` capabilities, at most `MAX_CAPABILITIES`, out of
    /// the CNode, after `clear`. A place the sender left empty, or whose
    /// capability was revoked meanwhile, is reported as such.
    pub fn take(&mut self, count: usize) -> Received {
        let mut present = 0;
        for i in 0..count {
            let from = SlotRef {
                root: self.cnode,
                index: self.taken % SLOTS,
                depth: SLOT_BITS,
            };
            let to = SlotRef {
                root: self.space,
                index: self.first + i,
                depth: WORD,
            };
            present |= u32::from(to.move_from(from).is_ok()) << i;
            self.taken = self.taken.wrapping_add(1);
        }
        self.last = Received {
            first: self.first,
            count,
            present,
        };
        self.last
    }
}

impl Drop for Landing {
    fn drop(&mut self) {
        self.clear();
    }
}
