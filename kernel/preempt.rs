//! Preemption points: places in a long kernel call (revoking, for one)
//! where it checks whether an interrupt is waiting, or another CPU for the lock
//! on capabilities, and, if so, stops so the interrupt is taken, or the other
//! CPU's call. The call keeps its progress in the objects it
//! works on and is restarted when its thread runs again, so the time it
//! takes is its thread's, and an interrupt waits at most a few steps.
//!
//! Looking at the interrupt-pending register costs about as much as a step
//! of most long operations (an empty slot of a CNode being deleted), so
//! only every `LOOK_EVERY`th check looks.
//!
//! With the audit, every `INJECT_EVERY`th check also stops, so every test
//! exercises the stopped and restarted paths, and the audit checks the
//! kernel after each stop. `SAP_INJECT_EVERY=N` at build time sets it (7 by
//! default; 1 stops at every check, which still makes progress: every call
//! takes at least one step).

use core::sync::atomic::Ordering;

use crate::{arch, cpu, slots};

/// A long operation stopped at a preemption point. Its progress is in the
/// objects; restarting the call goes on.
#[derive(Debug)]
pub struct Preempted;

/// How many checks share one look at the interrupt-pending register.
const LOOK_EVERY: usize = 8;

/// Whether a long operation should stop here.
pub fn wanted() -> bool {
    // Counted for `LOOK_EVERY` and `INJECT_EVERY`.
    let counter = &cpu::this().preemption_checks;
    let checks = counter.fetch_add(1, Ordering::Relaxed) + 1;

    #[cfg(feature = "audit")]
    if checks.is_multiple_of(INJECT_EVERY) {
        return true;
    }

    let looks = checks.is_multiple_of(LOOK_EVERY);
    looks && (arch::interrupt_pending() || slots::is_wanted())
}

/// With the audit, how often a check stops without an interrupt
/// (`SAP_INJECT_EVERY`).
#[cfg(feature = "audit")]
const INJECT_EVERY: usize = crate::audit::parse_count(env!("SAP_INJECT_EVERY"));
