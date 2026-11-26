//! Preemption points: places in a long kernel call (revoking, for one)
//! where it checks whether an interrupt is waiting and, if one is, stops so
//! the interrupt is taken. The call keeps its progress in the objects it
//! works on and is restarted when its thread runs again, so the time it
//! takes is its thread's, and an interrupt waits at most one step.
//!
//! With the audit, every `INJECT_EVERY`th check also stops, so every test
//! exercises the stopped and restarted paths, and the audit checks the
//! kernel after each stop.

/// A long operation stopped at a preemption point. Its progress is in the
/// objects; restarting the call goes on.
#[derive(Debug)]
pub struct Preempted;

/// Whether a long operation should stop here.
pub fn wanted() -> bool {
    #[cfg(feature = "audit")]
    if injected() {
        return true;
    }
    crate::arch::interrupt_pending()
}

/// With the audit, how often a check stops without an interrupt.
#[cfg(feature = "audit")]
const INJECT_EVERY: usize = 7;

#[cfg(feature = "audit")]
fn injected() -> bool {
    use core::sync::atomic::{AtomicUsize, Ordering};

    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let checks = CHECKS.fetch_add(1, Ordering::Relaxed) + 1;
    checks.is_multiple_of(INJECT_EVERY)
}
