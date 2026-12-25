//! The CPU's timer, Arm's generic timer: one interrupt at a set time. `crate::clock`
//! decides when.
//!
//! It is the virtual one, which user mode may read. Its counter is the physical one less an
//! offset (CNTVOFF) that only hypervisor mode and secure monitor mode can set: `entry` does
//! if it starts in hypervisor mode, otherwise what starts the kernel has to.

use core::arch::asm;

use fdt::Fdt;

use super::interrupts;

/// Its interrupt, one that each CPU has for itself.
///
/// TODO: from the device tree, once a board's differs.
const LINE: usize = 27;

/// The timer runs; its interrupt is held back; and its time has come (CNTV_CTL).
const ENABLED: u32 = 1 << 0;
const MASKED: u32 = 1 << 1;
const DUE: u32 = 1 << 2;

/// A deadline that is as good as never: half of the counter's range, which is "later"
/// however the hardware compares.
const NEVER: u64 = u64::MAX / 2;

/// The virtual counter.
pub fn now() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: only reads the counter. The barrier keeps it from being read before what
    // comes first in the program is done.
    unsafe {
        asm!("isb", "mrrc p15, 1, {}, {}, c14", out(reg) low, out(reg) high,
             options(nomem, nostack));
    }
    u64::from(high) << 32 | u64::from(low)
}

/// How often it counts in a second. The CPU has a register for that, which firmware
/// fills in; the device tree says it where firmware didn't. Panics if neither does, as
/// nothing would ever wake up.
pub fn frequency(tree: &Fdt) -> u64 {
    let node = tree.find_compatible(&["arm,armv7-timer", "arm,armv8-timer"]);
    let said = node.and_then(|node| node.property("clock-frequency")?.as_usize());

    let register: u32;
    // SAFETY: only reads CNTFRQ.
    unsafe { asm!("mrc p15, 0, {}, c14, c0, 0", out(reg) register, options(nomem, nostack)) };
    let frequency = said.map_or(u64::from(register), |hz| hz as u64);
    assert!(
        frequency != 0,
        "timer: neither the CPU (CNTFRQ is 0) nor the device tree says how fast it counts"
    );
    frequency
}

/// Let user mode read the counter, for measuring, and nothing else of the timer. It is
/// off until it is set. Panics if the counter can't be used.
///
/// TODO: a configuration with time protection would hide it, as part of closing timing
/// channels between partitions (design/prior-art.md in sap-docs).
pub fn init() {
    let count = now();
    assert!(
        count < NEVER,
        "timer: the virtual counter is at {count:#x}, as nobody set its offset (CNTVOFF)"
    );

    const USER_READS_VIRTUAL: u32 = 1 << 1;
    // SAFETY: only grants user mode read access to the virtual counter (CNTKCTL).
    unsafe { asm!("mcr p15, 0, {}, c14, c1, 0", in(reg) USER_READS_VIRTUAL, options(nostack)) };
    write_control(MASKED);
}

/// Let the timer interrupt. Interrupts must also be enabled for the CPU
/// (`idle_once`, or user mode) for it to be taken.
pub fn enable() {
    interrupts::enable_own(LINE);
}

/// Interrupt at `deadline`, a value of the counter; at once if that has passed. This also
/// clears a pending timer interrupt.
pub fn set(deadline: u64) {
    let deadline = deadline.min(NEVER);
    // SAFETY: only changes when this timer interrupts (CNTV_CVAL).
    unsafe {
        asm!("mcrr p15, 3, {}, {}, c14", in(reg) deadline as u32,
             in(reg) (deadline >> 32) as u32, options(nostack));
    }
    write_control(ENABLED);
}

/// Whether its time has come.
pub fn is_due() -> bool {
    let control: u32;
    // SAFETY: only reads CNTV_CTL.
    unsafe { asm!("mrc p15, 0, {}, c14, c3, 1", out(reg) control, options(nomem, nostack)) };
    control & (ENABLED | MASKED | DUE) == ENABLED | DUE
}

fn write_control(value: u32) {
    // SAFETY: only turns this timer on or off (CNTV_CTL). After the barrier its
    // interrupt is as the new value says.
    unsafe { asm!("mcr p15, 0, {}, c14, c3, 1", "isb", in(reg) value, options(nostack)) };
}
