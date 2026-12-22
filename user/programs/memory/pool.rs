//! The machine's RAM as a buddy allocator over untyped capabilities: chunks of
//! power-of-two sizes, split from the regions the root task gave, whose free
//! halves merge back into their whole.
//!
//! The pool keeps the original capability of every chunk, and whoever holds
//! the chunk gets a copy, so taking it back is one revoke of the original,
//! which destroys the copy and everything made from it. Who holds which chunk
//! is `crate::accounts`' to know; the pool only records it.

use alloc::vec::Vec;

use sap_interfaces::memory_capnp::Status;
use sap_process::process_slot;
use sap_rt::abi::object;
use sap_rt::cnode::SlotRef;
use sap_rt::{slots, untyped};

use crate::slot;

/// What a block of RAM is at the moment.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Free,
    /// Retyped into two halves, by index.
    Split([usize; 2]),
    /// A chunk that account `account` holds, by the name `id`.
    Out {
        account: usize,
        id: u64,
    },
    /// Merged back into its whole; the entry is unused.
    Gone,
}

/// A block of RAM of 2^`bits` bytes.
pub struct Block {
    /// The manager's capability to it: the original of every chunk's copy.
    pub slot: usize,
    pub bits: u8,
    pub paddr: u64,
    /// The block it is half of.
    parent: Option<usize>,
    pub state: State,
}

/// All blocks, named by index.
pub struct Pool {
    pub blocks: Vec<Block>,
    /// How much RAM there is, and how much of it nobody holds, in bytes.
    pub total: u64,
    pub free: u64,
}

impl Pool {
    /// A pool of nothing.
    pub fn new() -> Self {
        Pool {
            blocks: Vec::new(),
            total: 0,
            free: 0,
        }
    }

    /// Add a region of RAM of 2^`bits` bytes at `paddr`: the untyped
    /// capability in slot `slot`.
    pub fn add_region(&mut self, slot: usize, bits: u8, paddr: u64) {
        self.blocks.push(Block {
            slot,
            bits,
            paddr,
            parent: None,
            state: State::Free,
        });
        self.total += 1 << bits;
        self.free += 1 << bits;
    }

    /// The chunks out, by index, with the account that holds each and its id.
    pub fn chunks(&self) -> impl Iterator<Item = (usize, usize, u64)> + '_ {
        let blocks = self.blocks.iter().enumerate();
        blocks.filter_map(|(index, block)| match block.state {
            State::Out { account, id } => Some((index, account, id)),
            _ => None,
        })
    }

    /// Hand out a block of exactly `bits` to `account` as chunk `id`, splitting
    /// a larger one if need be.
    pub fn take(&mut self, bits: u8, account: usize, id: u64) -> Result<usize, Status> {
        let fits = |block: &Block| block.state == State::Free && block.bits >= bits;
        let mut block = (0..self.blocks.len())
            .filter(|&index| fits(&self.blocks[index]))
            .min_by_key(|&index| self.blocks[index].bits)
            .ok_or(Status::OutOfMemory)?;
        while self.blocks[block].bits > bits {
            block = self.split(block)?;
        }

        self.blocks[block].state = State::Out { account, id };
        self.free -= 1 << bits;
        Ok(block)
    }

    /// Retype `block` into two halves; the first.
    fn split(&mut self, block: usize) -> Result<usize, Status> {
        let bits = self.blocks[block].bits - 1;
        let paddr = self.blocks[block].paddr;
        let first = slots::alloc_range(2).ok_or(Status::Full)?;
        // Depth 0 names the CNode itself as the destination.
        let cnode = SlotRef {
            root: process_slot::CNODE,
            index: 0,
            depth: 0,
        };
        let whole = self.blocks[block].slot;
        if untyped::retype(whole, object::UNTYPED, bits as usize, cnode, first, 2).is_err() {
            slots::free_range(first, 2);
            return Err(Status::Full);
        }

        let halves = [0, 1].map(|half| {
            self.insert(Block {
                slot: first + half,
                bits,
                paddr: paddr + ((half as u64) << bits),
                parent: Some(block),
                state: State::Free,
            })
        });
        self.blocks[block].state = State::Split(halves);
        Ok(halves[0])
    }

    /// Put `block` into an unused entry, or a new one; its index.
    fn insert(&mut self, block: Block) -> usize {
        match self.blocks.iter().position(|b| b.state == State::Gone) {
            Some(unused) => {
                self.blocks[unused] = block;
                unused
            }
            None => {
                self.blocks.push(block);
                self.blocks.len() - 1
            }
        }
    }

    /// Take chunk `block` back: revoke its original, destroying the copy and
    /// everything made from it, and merge it with its free half, and so on.
    pub fn put_back(&mut self, mut block: usize) {
        let _ = slot(self.blocks[block].slot).revoke();
        self.blocks[block].state = State::Free;
        self.free += 1 << self.blocks[block].bits;

        while let Some(parent) = self.blocks[block].parent {
            let State::Split(halves) = self.blocks[parent].state else {
                break;
            };
            if halves
                .iter()
                .any(|&half| self.blocks[half].state != State::Free)
            {
                break;
            }

            for half in halves {
                let _ = slot(self.blocks[half].slot).delete();
                slots::free(self.blocks[half].slot);
                self.blocks[half].state = State::Gone;
            }
            self.blocks[parent].state = State::Free;
            block = parent;
        }
    }
}
