//! Whether the store has memory for a call, asked before anything is changed:
//! without it, the store would panic, and everything in it would be gone.
//!
//! Part of its memory is a reserve, for calls that make room for others when
//! there is none left; and a store on a disk has another, for saving.

use alloc::vec::Vec;

use crate::graph::Error;

/// More than one call takes, for a value of up to 8 KiB and for new nodes on
/// every level of the graph's maps.
const NEEDED: usize = 24 * 1024;

/// The reserve for saving is in pieces of this size: some of what saving takes
/// stays, in the middle of where it was.
const PIECE: usize = 16 * 1024;

pub struct Memory {
    /// Of the capacity `NEEDED`, or none while it is in use.
    reserve: Vec<u8>,
    /// Pieces of the capacity `PIECE`, `wanted` of them if there is memory, or none
    /// while the store saves. That is twice what saving takes, for some to be
    /// left the next time: with less than all, the store takes no more, and
    /// with half, it can still save.
    to_save: Vec<Vec<u8>>,
    wanted: usize,
}

impl Memory {
    pub fn new() -> Self {
        let mut memory = Memory {
            reserve: Vec::new(),
            to_save: Vec::new(),
            wanted: 0,
        };
        memory.keep_reserve(0);
        memory
    }

    /// Before a call: take the reserves again if the last one used them. Saving
    /// takes `needed_to_save` bytes now.
    pub fn keep_reserve(&mut self, needed_to_save: usize) {
        self.wanted = (2 * needed_to_save).div_ceil(PIECE);
        self.to_save.truncate(self.wanted);
        while self.to_save.len() < self.wanted {
            let mut piece = Vec::new();
            let is_there = self.to_save.try_reserve(1).is_ok();
            if !is_there || piece.try_reserve_exact(PIECE).is_err() {
                break;
            }
            self.to_save.push(piece);
        }
        if self.reserve.capacity() == 0 {
            let _ = self.reserve.try_reserve_exact(NEEDED);
        }
    }

    /// Whether there is enough for a call, besides the reserves.
    pub fn check(&self) -> Result<(), Error> {
        if self.to_save.len() < self.wanted {
            return Err(Error::OutOfMemory);
        }
        let mut needed = Vec::<u8>::new();
        needed
            .try_reserve_exact(NEEDED)
            .map_err(|_| Error::OutOfMemory)
    }

    /// Let this call have the reserve, not the one for saving.
    pub fn use_reserve(&mut self) -> Result<(), Error> {
        self.reserve = Vec::new();
        Vec::<u8>::new()
            .try_reserve_exact(NEEDED)
            .map_err(|_| Error::OutOfMemory)
    }

    /// Let the store save with the reserve for that: whether there is enough.
    pub fn use_reserve_to_save(&mut self) -> bool {
        let is_enough = 2 * self.to_save.len() >= self.wanted;
        if is_enough {
            self.to_save.clear();
        }
        is_enough
    }
}
