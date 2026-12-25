//! The time, and what the kernel does at a set time: the scheduler's ticks, at a steady
//! rate (`start`), and the timers that programs arm (`crate::timer`).
//!
//! The machine has one timer for both (`crate::arch::timer`), which interrupts once, when
//! its counter reaches a value. It is always set to whichever comes first. Times here are
//! values of that counter.
//!
//! TODO: stop the ticks while nothing runs, or one thread runs alone at its
//! priority, so an idle machine sleeps until its next timer (when power or
//! idle hosts matter; design/kernel.md in sap-docs).

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::arch::timer;

pub use timer::now;

/// How often the counter counts in a second.
static FREQUENCY: AtomicU64 = AtomicU64::new(0);
/// The time between ticks, when the next one is due, and how many there were.
static INTERVAL: AtomicU64 = AtomicU64::new(0);
static NEXT_TICK: AtomicU64 = AtomicU64::new(u64::MAX);
static TICKS: AtomicUsize = AtomicUsize::new(0);
/// When the machine's timer interrupts next.
static SET_TO: AtomicU64 = AtomicU64::new(u64::MAX);

/// Record that the counter counts `frequency` times a second. Call before anything else
/// here.
pub fn init(frequency: u64) {
    assert!(frequency > 0, "clock: the timer's frequency is zero");
    FREQUENCY.store(frequency, Ordering::Relaxed);
}

/// How often the counter counts in a second.
pub fn frequency() -> u64 {
    let frequency = FREQUENCY.load(Ordering::Relaxed);
    assert!(frequency > 0, "clock: used before init");
    frequency
}

/// Start the ticks, `hz` of them a second. They are only taken while interrupts are
/// enabled.
pub fn start(hz: u64) {
    let interval = frequency() / hz;
    INTERVAL.store(interval, Ordering::Relaxed);
    NEXT_TICK.store(now() + interval, Ordering::Relaxed);
    set(now() + interval);
    timer::enable();
}

/// Do nothing for so many microseconds; or for none, if the clock can't be used yet.
pub fn spin(micros: u64) {
    let time = FREQUENCY.load(Ordering::Relaxed) * micros / 1_000_000;
    let start = now();
    while now().wrapping_sub(start) < time {
        core::hint::spin_loop();
    }
}

pub fn to_micros(time: u64) -> u64 {
    time * 1_000_000 / frequency()
}

/// How many ticks there were.
pub fn ticks() -> usize {
    TICKS.load(Ordering::Relaxed)
}

/// Interrupt at `deadline`, if not before: a timer was armed with it
/// (`crate::timer::arm`).
pub fn expect(deadline: u64) {
    if deadline < SET_TO.load(Ordering::Relaxed) {
        set(deadline);
    }
}

/// Set the machine's timer to interrupt at `deadline`; at once if that has passed.
fn set(deadline: u64) {
    SET_TO.store(deadline, Ordering::Relaxed);
    timer::set(deadline);
}

/// Take an interrupt of the machine's timer: a tick if one is due, and the timers that
/// are due (`crate::timer::fire_due`); then set the next one. Neither may be due: a
/// timer that was the first can have been disarmed.
pub fn on_interrupt() {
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
        // program's, take at most about half of the CPU's time.
        let end = now();
        next = end + (end - start);
    }
    set(next.min(NEXT_TICK.load(Ordering::Relaxed)));
}
