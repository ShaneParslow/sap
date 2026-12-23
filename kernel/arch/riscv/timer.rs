//! The hart's timer: one interrupt at a set time, through the SBI TIME
//! extension. It is shared between the scheduler's ticks, at a steady rate
//! (`start`), and the timers programs arm (`crate::timer`), and always set to
//! whichever comes first.
//!
//! TODO: stop the ticks while nothing runs, or one thread runs alone at its
//! priority, so an idle machine sleeps until its next timer (when power or
//! idle hosts matter; design/kernel.md in sap-docs).

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use riscv::register::{sie, time};

use super::sbi;

/// Frequency of the `time` CSR, from the device tree.
static TIMEBASE_HZ: AtomicU64 = AtomicU64::new(0);
/// The time between ticks, when the next one is due, and how many there were.
static INTERVAL: AtomicU64 = AtomicU64::new(0);
static NEXT_TICK: AtomicU64 = AtomicU64::new(u64::MAX);
static TICKS: AtomicUsize = AtomicUsize::new(0);
/// When the hart's timer interrupts next.
static SET_TO: AtomicU64 = AtomicU64::new(u64::MAX);

/// The `time` CSR (Zicntr). Every application-class RISC-V core has it, and
/// the RVA profiles require it.
pub fn now() -> u64 {
    time::read() as u64
}

pub fn init(timebase_hz: u64) {
    assert!(timebase_hz > 0, "timer: timebase frequency is zero");
    TIMEBASE_HZ.store(timebase_hz, Ordering::Relaxed);
    // User mode may read `time` (`rdtime`), as on Linux, for measuring.
    // TODO: a configuration with time protection would hide it, as part of
    // closing timing channels between partitions (design/prior-art.md in
    // sap-docs).
    // SAFETY: only grants U-mode read access to the time counter.
    unsafe { riscv::register::scounteren::set_tm() };
}

pub fn timebase_hz() -> u64 {
    let hz = TIMEBASE_HZ.load(Ordering::Relaxed);
    assert!(hz > 0, "timer: used before init");
    hz
}

/// Start the ticks, `hz` of them a second. Interrupts must also be enabled
/// globally (`enable_interrupts`) for them to be taken.
pub fn start(hz: u64) {
    let interval = timebase_hz() / hz;
    INTERVAL.store(interval, Ordering::Relaxed);
    NEXT_TICK.store(now() + interval, Ordering::Relaxed);
    set(now() + interval);
    // SAFETY: enables only the supervisor timer interrupt source, which the
    // trap handler handles.
    unsafe { sie::set_stimer() };
}

pub fn to_micros(time: u64) -> u64 {
    time * 1_000_000 / timebase_hz()
}

pub fn ticks() -> usize {
    TICKS.load(Ordering::Relaxed)
}

/// Interrupt at `deadline`, in `time` units, if not before: a timer was armed
/// with it (`crate::timer::arm`).
pub fn expect(deadline: u64) {
    if deadline < SET_TO.load(Ordering::Relaxed) {
        set(deadline);
    }
}

/// Set the hart's timer to interrupt at `deadline`, in `time` units; at once
/// if that has passed. This also clears a pending timer interrupt.
fn set(deadline: u64) {
    SET_TO.store(deadline, Ordering::Relaxed);
    sbi::set_timer(deadline);
}

/// Take a timer interrupt: a tick if one is due, and the timers that are due
/// (`crate::timer::fire_due`); then set the next one. Neither may be due: a
/// timer that was the first can have been disarmed.
pub(super) fn on_interrupt() {
    let start = now();
    if start >= NEXT_TICK.load(Ordering::Relaxed) {
        TICKS.fetch_add(1, Ordering::Relaxed);
        NEXT_TICK.store(start + INTERVAL.load(Ordering::Relaxed), Ordering::Relaxed);
        crate::sched::tick();
    }

    let mut next = crate::timer::fire_due(start).unwrap_or(u64::MAX);
    if next <= start {
        // More are due than fire at once. Threads get as long as this took
        // before the rest, so many timers due together, which can be any
        // program's, take at most about half of the hart's time.
        let end = now();
        next = end + (end - start);
    }
    set(next.min(NEXT_TICK.load(Ordering::Relaxed)));
}
