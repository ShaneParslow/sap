//! The machine's RAM as a buddy allocator over untyped capabilities: chunks of
//! power-of-two sizes, split from the regions the root task gave, whose free
//! halves merge back into their whole.
//!
//! The pool keeps the original capability of every chunk, and whoever holds
//! the chunk gets a copy, so taking it back is one revoke of the original,
//! which destroys the copy and everything made from it. Who holds which chunk
//! is `crate::accounts`' to know; the pool only records it, with each account's
//! chunks in a list.
//!
//! TODO: finding a free block looks at every block. Keep the free ones in a list
//! per size once machines have so many that it shows (more than ~10,000).

use core::ops::Range;

use sap_interfaces::memory_capnp::Status;
use sap_rt::abi::object;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::slot;
use sap_rt::untyped;

use crate::hand::Hand;
use crate::table::{Key, Table};

/// For a chunk whose place doesn't matter: all addresses.
pub const ANYWHERE: Range<u64> = 0..u64::MAX;

/// A block of RAM, by the pair it is in and which half of it it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block(Key);

impl Block {
    pub fn new(pair: usize, half: usize) -> Block {
        Block(Key::new(pair * 2 + half))
    }

    pub fn pair(self) -> usize {
        self.0.index() / 2
    }

    pub fn half(self) -> usize {
        self.0.index() % 2
    }
}

/// What a block of RAM is at the moment.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Free,
    /// Retyped into two halves, by the pair they are.
    Split(Key),
    /// A chunk that `account` holds, by the name `id`, in the list of its chunks.
    Out {
        account: Key,
        next: Option<Block>,
        previous: Option<Block>,
        id: u64,
    },
    /// There is no such half: a region the root task gave is the first of a pair
    /// of its own.
    Absent,
}

/// The two halves of a block, or a region. The original capability to each is in
/// the entry's slot of the same number.
pub struct Pair {
    pub halves: [State; 2],
    /// Where the first half is; the second is right after it.
    paddr: u64,
    /// The block they are halves of.
    whole: Option<Block>,
    /// log2 of the size of each.
    bits: u8,
}

impl Pair {
    /// log2 of the size of each half.
    pub fn bits(&self) -> u8 {
        self.bits
    }
}

pub struct Pool {
    pub pairs: Table<Pair>,
    pub hand: Hand,
    /// How much RAM there is, and how much of it nobody holds, in bytes.
    pub total: u64,
    pub free: u64,
}

impl Pool {
    /// A pool of nothing, and with no room for records yet.
    pub fn new(hand: Hand) -> Self {
        Pool {
            pairs: Table::new(),
            hand,
            total: 0,
            free: 0,
        }
    }

    /// Add a region of RAM of 2^`bits` bytes at `paddr`: the untyped
    /// capability in slot `region`.
    pub fn add_region(&mut self, region: usize, bits: u8, paddr: u64) {
        let pair = Pair {
            halves: [State::Free, State::Absent],
            paddr,
            whole: None,
            bits,
        };
        let pair = self.pairs.insert(pair).expect("memory: room for a region");
        let moved = self.pairs.slot(pair, 0).move_from(slot(region));
        moved.expect("memory: a region's capability");
        self.total += 1 << bits;
        self.free += 1 << bits;
    }

    pub fn state(&self, block: Block) -> State {
        self.pairs[block.pair()].halves[block.half()]
    }

    pub fn set_state(&mut self, block: Block, state: State) {
        self.pairs[block.pair()].halves[block.half()] = state;
    }

    /// The size of `block`, in bytes.
    pub fn size(&self, block: Block) -> u64 {
        1 << self.pairs[block.pair()].bits
    }

    pub fn paddr(&self, block: Block) -> u64 {
        let first = self.pairs[block.pair()].paddr;
        first + block.half() as u64 * self.size(block)
    }

    /// The slot of the original capability to `block`.
    pub fn slot(&self, block: Block) -> SlotRef {
        self.pairs.slot(block.pair(), block.half())
    }

    /// Take a free block of exactly `bits`, all of it at addresses in `within`, out of the
    /// pool, splitting a larger one if need be. The caller says what it is then.
    pub fn take(&mut self, bits: u8, within: &Range<u64>) -> Result<Block, Status> {
        let mut block = self
            .smallest_free(bits, within)
            .ok_or(Status::OutOfMemory)?;
        while self.pairs[block.pair()].bits > bits {
            match self.split(block) {
                Ok(halves) => {
                    let mut halves = halves.into_iter();
                    let half = halves.find(|&half| self.has_part(half, bits, within));
                    block = half.expect("memory: a part is in one of the halves");
                }
                Err(status) => {
                    self.merge(block);
                    return Err(status);
                }
            }
        }
        self.free -= 1 << bits;
        Ok(block)
    }

    /// The smallest free block that has a part of `bits` in `within`.
    fn smallest_free(&self, bits: u8, within: &Range<u64>) -> Option<Block> {
        let large = self.pairs.iter().filter(|(_, pair)| pair.bits >= bits);
        let fits = large.filter_map(|(index, pair)| {
            // One at most is free, or they would be merged.
            let half = pair.halves.iter().position(|&half| half == State::Free)?;
            let block = Block::new(index, half);
            let has_part = self.has_part(block, bits, within);
            has_part.then_some((pair.bits, block))
        });
        fits.min_by_key(|&(bits, _)| bits).map(|(_, block)| block)
    }

    /// Whether one of the parts of 2^`bits` bytes that `block` can be split into, or all of
    /// it, is at addresses in `within`.
    fn has_part(&self, block: Block, bits: u8, within: &Range<u64>) -> bool {
        let start = self.paddr(block);
        let end = (start + self.size(block)).min(within.end);
        let size = 1u64 << bits;
        // As large blocks are at multiples of their size, so are their parts.
        let first = start.max(within.start).checked_next_multiple_of(size);
        let first_end = first.and_then(|first| first.checked_add(size));
        first_end.is_some_and(|first_end| first_end <= end)
    }

    /// Retype `whole`, a free block, into two free halves.
    fn split(&mut self, whole: Block) -> Result<[Block; 2], Status> {
        let bits = self.pairs[whole.pair()].bits - 1;
        let pair = Pair {
            halves: [State::Free; 2],
            paddr: self.paddr(whole),
            whole: Some(whole),
            bits,
        };
        let pair = self.pairs.insert(pair).ok_or(Status::Full)?;

        let first = self.pairs.slot(pair, 0);
        let made = self.hand.hold(self.slot(whole), |whole| {
            untyped::retype(whole, object::UNTYPED, bits as usize, first, 2)
        });
        if made.is_err() {
            self.pairs.take(pair);
            return Err(Status::Full);
        }
        self.set_state(whole, State::Split(Key::new(pair)));
        Ok([0, 1].map(|half| Block::new(pair, half)))
    }

    /// Put `block`, which was taken out, back: revoke its original, destroying
    /// the copy and everything made from it.
    pub fn put_back(&mut self, block: Block) {
        let _ = self.slot(block).revoke();
        self.set_state(block, State::Free);
        self.free += self.size(block);
        self.merge(block);
    }

    /// Merge `block`, which is free, with the other half of its whole if that is
    /// free too, and so on.
    fn merge(&mut self, block: Block) {
        let mut pair = block.pair();
        while let Some(whole) = self.pairs[pair].whole
            && self.pairs[pair].halves == [State::Free; 2]
        {
            for half in [0, 1] {
                let _ = self.pairs.slot(pair, half).delete();
            }
            self.pairs.take(pair);
            self.set_state(whole, State::Free);
            pair = whole.pair();
        }
    }

    /// Move the pair `from` to an entry on another shelf, with everything here
    /// that names it; where it is now. The caller corrects what names it as the
    /// first of an account's chunks.
    pub fn move_pair(&mut self, from: usize, shelf: usize) -> Option<usize> {
        let old = &self.pairs[from];
        let copy = Pair {
            halves: old.halves,
            paddr: old.paddr,
            whole: old.whole,
            bits: old.bits,
        };
        let to = self.pairs.insert_outside(Some(shelf), copy)?;

        if let Some(whole) = self.pairs[to].whole {
            self.set_state(whole, State::Split(Key::new(to)));
        }
        self.rename_links(from, to);
        for half in [0, 1] {
            let (old, new) = (Block::new(from, half), Block::new(to, half));
            if self.state(new) != State::Absent {
                let moved = self.pairs.slot(to, half).move_from(self.slot(old));
                moved.expect("memory: a block's capability");
            }
            match self.state(new) {
                State::Split(halves) => self.pairs[halves.index()].whole = Some(new),
                State::Out { next, previous, .. } => {
                    self.link(previous, Some(new));
                    self.link(Some(new), next);
                }
                State::Free | State::Absent => {}
            }
        }
        self.pairs.take(from);
        Some(to)
    }

    /// In the pair `to`, name the halves of the pair `from`, which it is a copy
    /// of, by where they are now: they can be next to each other in a list.
    fn rename_links(&mut self, from: usize, to: usize) {
        let renamed = |link: &mut Option<Block>| {
            if let Some(block) = link
                && block.pair() == from
            {
                *link = Some(Block::new(to, block.half()));
            }
        };
        for half in &mut self.pairs[to].halves {
            if let State::Out { next, previous, .. } = half {
                renamed(next);
                renamed(previous);
            }
        }
    }

    /// Make `second` come after `first` in the list of an account's chunks.
    pub fn link(&mut self, first: Option<Block>, second: Option<Block>) {
        if let Some(block) = first
            && let State::Out { next, .. } = &mut self.pairs[block.pair()].halves[block.half()]
        {
            *next = second;
        }
        if let Some(block) = second
            && let State::Out { previous, .. } = &mut self.pairs[block.pair()].halves[block.half()]
        {
            *previous = first;
        }
    }
}
