//! Which places of a volume are in use.

use alloc::vec::Vec;

use crate::Error;

/// The most blocks of a disk that are used, 1 GiB, which bounds the memory for a
/// set of them.
/// TODO: more, once volumes can be larger than memory.
const MAX_COUNT: u64 = 1 << 18;

/// A set of places, among the first `count` of a volume.
pub struct Places {
    words: Vec<u64>,
    count: u64,
}

impl Places {
    /// None of a volume of `count` blocks.
    pub fn none(count: u64) -> Result<Self, Error> {
        let count = count.min(MAX_COUNT);
        let len = count.div_ceil(64) as usize;
        let mut words = Vec::new();
        words.try_reserve_exact(len)?;
        words.resize(len, 0);
        Ok(Places { words, count })
    }

    /// The same places once more.
    pub fn copy(&self) -> Result<Self, Error> {
        let mut copy = Places::none(self.count)?;
        copy.words.copy_from_slice(&self.words);
        Ok(copy)
    }

    /// How many bytes a set takes.
    pub fn memory(&self) -> usize {
        size_of_val(&*self.words)
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// Whether `place` is one that a volume of this size uses.
    pub fn is_inside(&self, place: u64) -> bool {
        place < self.count
    }

    pub fn has(&self, place: u64) -> bool {
        self.words[(place / 64) as usize] & 1 << (place % 64) != 0
    }

    /// Add `place`. False if it was there already.
    pub fn add(&mut self, place: u64) -> bool {
        let is_new = !self.has(place);
        self.words[(place / 64) as usize] |= 1 << (place % 64);
        is_new
    }
}
