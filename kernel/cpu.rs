//! What each CPU has for itself: the stack the kernel runs on there, its scheduler and
//! its clock. Everything else in the kernel is one for the whole machine.
//!
//! A CPU finds its own `Cpu` in a register that the kernel keeps for this
//! (`crate::arch::this_cpu`). The entry code uses it too, to get to the stack.
//!
//! TODO: more than the CPU that booted: a `Cpu` for each, from boot memory, before they
//! are started (design/multicore.md in sap-docs, step 5).

use core::mem::offset_of;
use core::sync::atomic::{AtomicU32, AtomicUsize};

use sap_sync::Presence;

use crate::clock::Clock;
use crate::sched::Scheduler;

/// One CPU's own. The other CPUs may look at it, so all of it is atomic or has a lock.
#[repr(C)]
pub struct Cpu {
    /// The end of its kernel stack, from where it grows down. The stack holds nothing
    /// between two entries into the kernel, so each starts there. First, as the entry code
    /// can only reach a little way into this.
    stack_top: *const u8,
    /// Which thread it runs, and which are waiting to.
    pub scheduler: Scheduler,
    /// When its timer interrupts next, and why.
    pub clock: Clock,
    /// How often long operations have looked whether to stop (`crate::preempt`).
    pub preemption_checks: AtomicUsize,
    /// Whether it is in the kernel, where it may hold what it looked up. Not while it
    /// runs a thread, sleeps, or waits for the lock on capabilities
    /// (`crate::slots::Writer`).
    pub presence: Presence,
    /// The ranks of the locks it has, a bit for each, in debug builds (`crate::lock`).
    pub locks_held: AtomicU32,
}

/// Where the entry code finds the stack.
pub const STACK_TOP: usize = offset_of!(Cpu, stack_top);

// SAFETY: the stack's address is only a number to other CPUs, and the rest is `Sync`.
unsafe impl Sync for Cpu {}

unsafe extern "C" {
    /// The end of the stack that the linker script has room for.
    static __boot_stack_top: u8;
}

/// The one that the machine starts with.
static BOOT: Cpu = Cpu {
    stack_top: &raw const __boot_stack_top,
    scheduler: Scheduler::new(),
    clock: Clock::new(),
    preemption_checks: AtomicUsize::new(0),
    presence: Presence::new(),
    locks_held: AtomicU32::new(0),
};

/// Have the CPU that boots know its `Cpu`. Call before anything else: most of the kernel
/// uses it.
pub fn init() {
    crate::arch::set_this_cpu(&BOOT);
    BOOT.presence.enter();
}

/// The CPU that this runs on.
pub fn this() -> &'static Cpu {
    crate::arch::this_cpu()
}

/// All CPUs but the one that this runs on.
///
/// TODO: those that were started (design/multicore.md in sap-docs, step 5).
pub fn others() -> impl Iterator<Item = &'static Cpu> {
    core::iter::empty()
}

/// Do `work`, which an interrupt in the kernel is for. It mostly comes while the CPU
/// sleeps, so outside the kernel (`Cpu::presence`).
pub fn in_interrupt(work: impl FnOnce()) {
    let presence = &this().presence;
    let was_outside = !presence.is_inside();
    if was_outside {
        presence.enter();
    }
    work();
    if was_outside {
        presence.leave();
    }
}
