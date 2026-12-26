//! The kernel's locks for what several CPUs use: `sap_sync::Lock`, with a place in the order
//! in which a CPU may take them (`rank`), so that two never wait for each other. Debug
//! builds check the order.
//!
//! An object's lock is in the object (`crate::endpoint`, `crate::notification`), which the
//! kernel reaches by raw pointers: `Lock::hold` returns a value that has the lock until it
//! is dropped. What isn't an object in user memory is in a `Locked`, which gives access to
//! it only with the lock.
//!
//! The kernel runs with interrupts disabled, so a CPU that has a lock isn't interrupted. No
//! lock is held on leaving the kernel (`assert_none_held`).
//!
//! After a panic there are no more locks: the CPU may have the one it needs, to say what
//! happened (`give_up`).

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu;

/// The order: a CPU that has a lock takes only those of a higher rank, so never two of the
/// same.
pub mod rank {
    /// The one on all capabilities (`crate::slots::Writer`).
    pub const CAPABILITIES: u32 = 1;
    /// The one on all armed timers.
    pub const TIMERS: u32 = 2;
    /// The one on all interrupt lines, never taken together with that.
    pub const INTERRUPTS: u32 = 2;
    /// A notification's.
    pub const NOTIFICATION: u32 = 3;
    /// An endpoint's.
    pub const ENDPOINT: u32 = 4;
    /// A reply object's.
    pub const REPLY: u32 = 5;
    /// That of a CPU's ready queues.
    pub const SCHEDULER: u32 = 6;
    /// That of the kernel's console, which prints with any other held.
    pub const CONSOLE: u32 = 7;
}

/// Whether the kernel panicked.
static GIVEN_UP: AtomicBool = AtomicBool::new(false);

/// Have locks taken without waiting or checks from now on: the kernel panicked, and only
/// says so before the machine is turned off.
///
/// TODO: stop the other CPUs first (design/multicore.md in sap-docs, step 5).
pub fn give_up() {
    GIVEN_UP.store(true, Ordering::Relaxed);
}

/// A lock with its rank. All zero, it is free, as in a new object.
#[repr(transparent)]
pub struct Lock<const RANK: u32>(sap_sync::Lock);

impl<const RANK: u32> Lock<RANK> {
    /// A free one.
    pub const fn new() -> Self {
        Lock(sap_sync::Lock::new())
    }

    /// Whether another CPU waits for the lock, which the caller has.
    pub fn is_wanted(&self) -> bool {
        self.0.is_wanted()
    }

    /// Take the lock, waiting for the CPUs that came before.
    pub fn hold(&self) -> Held<'_> {
        if GIVEN_UP.load(Ordering::Relaxed) {
            return Held {
                lock: None,
                rank: RANK,
            };
        }

        if cfg!(debug_assertions) {
            let held = cpu::this().locks_held.load(Ordering::Relaxed);
            assert!(
                held >> RANK == 0,
                "lock: one of rank {RANK} is taken with those of ranks {held:#b} held"
            );
            let held = held | 1 << RANK;
            cpu::this().locks_held.store(held, Ordering::Relaxed);
        }

        self.0.lock(|| {});
        Held {
            lock: Some(&self.0),
            rank: RANK,
        }
    }
}

/// Has a lock, and gives it back when dropped.
#[must_use]
pub struct Held<'a> {
    /// None if it was taken after a panic.
    lock: Option<&'a sap_sync::Lock>,
    rank: u32,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let Some(lock) = self.lock else {
            return;
        };
        lock.unlock();
        if cfg!(debug_assertions) {
            let held = cpu::this().locks_held.load(Ordering::Relaxed);
            let held = held & !(1 << self.rank);
            cpu::this().locks_held.store(held, Ordering::Relaxed);
        }
    }
}

/// Check, in debug builds, that this CPU has no lock.
pub fn assert_none_held() {
    let held = cpu::this().locks_held.load(Ordering::Relaxed);
    debug_assert!(held == 0, "lock: those of ranks {held:#b} are still held");
}

/// Check, in debug builds, that this CPU has none of a higher rank than `rank`.
pub fn assert_none_above(rank: u32) {
    let held = cpu::this().locks_held.load(Ordering::Relaxed);
    debug_assert!(
        held >> rank <= 1,
        "lock: those of ranks {held:#b} are held, some above {rank}"
    );
}

/// Check, in debug builds, that this CPU has the lock of `rank`.
pub fn assert_held(rank: u32) {
    let held = cpu::this().locks_held.load(Ordering::Relaxed);
    debug_assert!(
        !cfg!(debug_assertions) || held & 1 << rank != 0,
        "lock: that of rank {rank} is needed here"
    );
}

/// A value together with its lock.
pub struct Locked<T, const RANK: u32> {
    lock: Lock<RANK>,
    value: UnsafeCell<T>,
}

// SAFETY: only who has the lock gets at the value, one CPU at a time.
unsafe impl<T: Send, const RANK: u32> Sync for Locked<T, RANK> {}

impl<T, const RANK: u32> Locked<T, RANK> {
    /// `value`, with a free lock.
    pub const fn new(value: T) -> Self {
        Locked {
            lock: Lock::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Take the lock, for the value.
    pub fn lock(&self) -> Access<'_, T> {
        Access {
            _held: self.lock.hold(),
            value: &self.value,
        }
    }
}

/// Access to the value in a `Locked`, until it is dropped.
pub struct Access<'a, T> {
    _held: Held<'a>,
    value: &'a UnsafeCell<T>,
}

impl<T> Deref for Access<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this has the lock, so there is no other access.
        unsafe { &*self.value.get() }
    }
}

impl<T> DerefMut for Access<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and this one is borrowed mutably.
        unsafe { &mut *self.value.get() }
    }
}
