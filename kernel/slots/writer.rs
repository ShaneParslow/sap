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
//!
//! **A CPU uses two things without being in the kernel:** the thread it runs, and the
//! address space that is active. Who has the lock waits for another CPU to stop using
//! them (`sched::wait_until_off`, `vspace::wait_until_left`). That CPU may itself wait for
//! the lock, in a system call of that thread: so it gives both up while it waits, if they
//! are gone, and then has no system call to carry out any more (`Writer::begin`).

use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu;
use crate::lock::{self, Held, Lock, rank};
use crate::{sched, vspace};

static LOCK: Lock<{ rank::CAPABILITIES }> = Lock::new();

/// Whether who has the lock removed a capability. Used only with the lock.
static HAS_REMOVED: AtomicBool = AtomicBool::new(false);

/// Has the lock on capabilities, until it is dropped.
pub struct Writer {
    _held: Held<'static>,
}

impl Writer {
    /// Wait for the lock and take it, for a system call of the current thread that did
    /// nothing yet. The caller must hold nothing that it looked up before: it may be gone
    /// afterwards.
    ///
    /// None if the thread was stopped meanwhile. It starts its system call over if it is
    /// resumed. The caller must not touch it any more, as it may be deleted, and leaves
    /// the kernel.
    pub fn begin() -> Option<Writer> {
        Self::wait(true)
    }

    /// The same after the current thread's system call was carried out, which it doesn't
    /// start over then.
    #[cfg(feature = "audit")]
    pub fn begin_after_call() -> Option<Writer> {
        Self::wait(false)
    }

    /// `begin`, where `starts_over` is whether the current thread starts its system call
    /// over if it was stopped.
    fn wait(starts_over: bool) -> Option<Writer> {
        let had_thread = !sched::current().is_null();
        let presence = &cpu::this().presence;
        presence.leave();
        let held = LOCK.hold_meanwhile(|| {
            sched::give_up_if_stopped(starts_over);
            vspace::leave_if_dead();
        });
        presence.enter();

        let has_lost_thread = had_thread && sched::current().is_null();
        (!has_lost_thread).then_some(Writer { _held: held })
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if HAS_REMOVED.swap(false, Ordering::Relaxed) {
            // They may wait for any lock but this one.
            lock::assert_none_above(rank::CAPABILITIES);
            vspace::leave_if_dead();
            cpu::wait_for_others();
            vspace::wait_until_left();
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
