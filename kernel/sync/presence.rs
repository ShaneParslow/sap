//! Knowing when a CPU can't use something any more that it found earlier.

use core::sync::atomic::Ordering;

use crate::hardware::{AtomicUsize, fence, spin_loop};

/// Whether one CPU is *inside*: may hold pointers to things that it found, without a lock
/// on them. Who takes something away, so that nobody finds it any more, waits for every
/// CPU to have been outside once (`wait`): then nobody has it (what is called a grace
/// period elsewhere, as in RCU). All zero, the CPU is outside.
///
/// Counts how often the CPU came in and went out: odd while it is inside.
pub struct Presence(AtomicUsize);

impl Presence {
    crate::const_unless_loom! {
        /// Outside.
        pub const fn new() -> Self {
            Presence(AtomicUsize::new(0))
        }
    }

    /// This CPU, whose this must be, comes in: from now on it may look for things.
    pub fn enter(&self) {
        let count = self.0.load(Ordering::Relaxed);
        debug_assert!(count.is_multiple_of(2), "came in twice");
        // Released, as `wait` may see this one instead of that of the `leave` before.
        self.0.store(count.wrapping_add(1), Ordering::Release);
        // Either `wait` sees it inside, or it doesn't find what was taken away before that.
        fence(Ordering::SeqCst);
    }

    /// This CPU goes out: it has nothing any more that it found.
    pub fn leave(&self) {
        let count = self.0.load(Ordering::Relaxed);
        debug_assert!(!count.is_multiple_of(2), "went out twice");
        self.0.store(count.wrapping_add(1), Ordering::Release);
    }

    /// Whether this CPU is inside.
    pub fn is_inside(&self) -> bool {
        !self.0.load(Ordering::Relaxed).is_multiple_of(2)
    }

    /// Wait until each CPU of `others` was outside at some moment since the call.
    ///
    /// None of them may wait for something that the caller has while it is inside, or both
    /// wait for good.
    pub fn wait<'a>(others: impl Iterator<Item = &'a Presence>) {
        // What the caller took away is seen by whoever isn't seen inside here.
        fence(Ordering::SeqCst);
        for other in others {
            let count = other.0.load(Ordering::Acquire);
            if count.is_multiple_of(2) {
                continue;
            }
            while other.0.load(Ordering::Acquire) == count {
                spin_loop();
            }
        }
    }
}

impl Default for Presence {
    fn default() -> Self {
        Self::new()
    }
}
