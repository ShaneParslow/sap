//! Copying something out that another CPU may be writing.

use core::sync::atomic::Ordering;

use crate::hardware::{AtomicU32, fence, spin_loop};

/// Counts the writes of something that is more than one word, so that a reader notices when
/// it read parts of two versions, and reads again. Readers write nothing, so any number of
/// them don't hold each other up. All zero, nothing was written yet.
///
/// Odd while a write is under way.
pub struct Sequence(AtomicU32);

impl Sequence {
    crate::const_unless_loom! {
        /// Of something that nobody writes yet.
        pub const fn new() -> Self {
            Sequence(AtomicU32::new(0))
        }
    }

    /// Run `write`, which changes what this is for. Only one CPU may do so at a time, which
    /// is for the caller to see to, with a lock.
    pub fn write<T>(&self, write: impl FnOnce() -> T) -> T {
        let before = self.0.load(Ordering::Relaxed);
        self.0.store(before.wrapping_add(1), Ordering::Relaxed);
        // Whoever sees any of the write sees the odd number too.
        fence(Ordering::Release);

        let result = write();
        self.0.store(before.wrapping_add(2), Ordering::Release);
        result
    }

    /// What `read` copies out, as it was at one moment. `read` may run several times, and
    /// get to see parts of different versions, so it must only copy.
    pub fn read<T>(&self, mut read: impl FnMut() -> T) -> T {
        loop {
            let before = self.0.load(Ordering::Acquire);
            if before.is_multiple_of(2) {
                let copy = read();
                // Whatever was read came before this second look.
                fence(Ordering::Acquire);
                if self.0.load(Ordering::Relaxed) == before {
                    return copy;
                }
            }
            spin_loop();
        }
    }
}

impl Default for Sequence {
    fn default() -> Self {
        Self::new()
    }
}
