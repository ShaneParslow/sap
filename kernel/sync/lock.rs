//! A lock that CPUs get in the order in which they came for it.

use core::sync::atomic::Ordering;

use crate::hardware::{AtomicU32, spin_loop};

/// What one more ticket adds to a lock's state: tickets are in the high half.
const TICKET: u32 = 1 << 16;

/// A ticket lock: whoever comes draws a number, and waits until it is served. All zero, it
/// is free. It protects no data of its own: what it is for is said where it is used.
///
/// In the low half of its state is the number that is served, in the high half the next
/// that will be drawn. So it is for less than 65,536 CPUs.
pub struct Lock(AtomicU32);

impl Lock {
    crate::const_unless_loom! {
        /// A free one.
        pub const fn new() -> Self {
            Lock(AtomicU32::new(0))
        }
    }

    /// Take the lock, once all who came before have had it. `meanwhile` is called again and
    /// again until then.
    pub fn lock(&self, mut meanwhile: impl FnMut()) {
        // Only the number: that what is protected is seen comes with being served.
        let drawn = self.0.fetch_add(TICKET, Ordering::Relaxed) >> 16;
        while self.0.load(Ordering::Acquire) & (TICKET - 1) != drawn {
            meanwhile();
            spin_loop();
        }
    }

    /// Give the lock to the next. The caller must have it.
    pub fn unlock(&self) {
        let state = self.0.load(Ordering::Relaxed);
        if state & (TICKET - 1) == TICKET - 1 {
            // The number served starts at 0 again, with nothing carried to the tickets.
            self.0.fetch_sub(TICKET - 1, Ordering::Release);
        } else {
            self.0.fetch_add(1, Ordering::Release);
        }
    }

    /// Whether somebody has the lock.
    pub fn is_taken(&self) -> bool {
        self.waiting_or_served() > 0
    }

    /// Whether somebody waits for the lock, which the caller has.
    pub fn is_wanted(&self) -> bool {
        self.waiting_or_served() > 1
    }

    /// How many have drawn a number and not given the lock back.
    fn waiting_or_served(&self) -> u32 {
        let state = self.0.load(Ordering::Relaxed);
        (state >> 16).wrapping_sub(state) & (TICKET - 1)
    }
}

impl Default for Lock {
    fn default() -> Self {
        Self::new()
    }
}
