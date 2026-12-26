//! The lock on capabilities: one CPU at a time changes slots, and with them the
//! derivation tree, page tables, address spaces and what belongs to a thread. A
//! `Writer` has it, for one kernel call, or for one step of a long one.
//!
//! It comes before all other locks (`crate::lock`), and before anything is looked up:
//! waiting for it may take as long as the calls of all CPUs that came before, so a CPU
//! that waits counts as outside the kernel (`Cpu::presence`), and must hold nothing
//! that it found. That is what lets the one that has the lock wait for the others.
//!
//! **Nobody still has what was deleted.** Other CPUs look capabilities up without this
//! lock. One may have found a capability just before it was deleted, and be about to
//! use it. So a `Writer` that removed any waits, before it gives the lock back, until
//! every other CPU was outside the kernel once. After that call, then, no message with
//! a revoked badge arrives any more, and the memory of deleted objects can be used
//! again.

use core::sync::atomic::{AtomicBool, Ordering};

use sap_sync::Presence;

use crate::cpu;
use crate::lock::{self, Held, Lock, rank};

static LOCK: Lock<{ rank::CAPABILITIES }> = Lock::new();

/// Whether who has the lock removed a capability. Used only with the lock.
static HAS_REMOVED: AtomicBool = AtomicBool::new(false);

/// Has the lock on capabilities, until it is dropped.
pub struct Writer {
    _held: Held<'static>,
}

impl Writer {
    /// Wait for the lock and take it. The caller must hold nothing that it looked up
    /// before: it may be gone afterwards.
    ///
    /// TODO: the current thread may be deleted meanwhile, once there are several CPUs
    /// (design/multicore.md in sap-docs, step 6).
    pub fn begin() -> Writer {
        let presence = &cpu::this().presence;
        presence.leave();
        let held = LOCK.hold();
        presence.enter();
        Writer { _held: held }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if HAS_REMOVED.swap(false, Ordering::Relaxed) {
            // They may wait for any lock but this one.
            lock::assert_none_above(rank::CAPABILITIES);
            Presence::wait(cpu::others().map(|cpu| &cpu.presence));
        }
    }
}

/// Whether another CPU waits for the lock, which the caller has: a long operation
/// stops for it (`crate::preempt`).
pub fn is_wanted() -> bool {
    LOCK.is_wanted()
}

/// Check, in debug builds, that this CPU has the lock.
pub(super) fn assert_held() {
    lock::assert_held(rank::CAPABILITIES);
}

/// Note that a capability was removed.
pub(super) fn has_removed() {
    assert_held();
    HAS_REMOVED.store(true, Ordering::Relaxed);
}
