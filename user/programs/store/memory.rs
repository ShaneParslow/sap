//! Whether the store has memory for a call, asked before anything is changed:
//! without it, the store would panic, and everything in it would be gone.
//!
//! Part of its memory is a reserve, for calls that make room for others when
//! there is none left.

use alloc::vec::Vec;

use crate::graph::Error;

/// More than one call takes, for a value of up to 8 KiB and for new nodes on
/// every level of the graph's maps.
const NEEDED: usize = 24 * 1024;

pub struct Memory {
    /// Of the capacity `NEEDED`, or none while it is in use.
    reserve: Vec<u8>,
}

impl Memory {
    pub fn new() -> Self {
        let mut memory = Memory {
            reserve: Vec::new(),
        };
        memory.keep_reserve();
        memory
    }

    /// Before a call: take the reserve again if the last one used it.
    pub fn keep_reserve(&mut self) {
        if self.reserve.capacity() == 0 {
            let _ = self.reserve.try_reserve_exact(NEEDED);
        }
    }

    /// Whether there is enough for a call, besides the reserve.
    pub fn check(&self) -> Result<(), Error> {
        let mut needed = Vec::<u8>::new();
        needed
            .try_reserve_exact(NEEDED)
            .map_err(|_| Error::OutOfMemory)
    }

    /// Let this call have the reserve.
    pub fn use_reserve(&mut self) -> Result<(), Error> {
        self.reserve = Vec::new();
        self.check()
    }
}
