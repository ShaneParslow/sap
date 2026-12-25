//! The hart's timer: one interrupt at a set time, through the SBI TIME
//! extension. `crate::clock` decides when.

use fdt::Fdt;
use riscv::register::{sie, time};

use super::sbi;

/// The `time` CSR (Zicntr). Every application-class RISC-V core has it, and
/// the RVA profiles require it.
pub fn now() -> u64 {
    time::read() as u64
}

/// How often `time` counts in a second, which the device tree says for each hart.
/// The counter is platform-wide, so they should all say the same.
pub fn frequency(tree: &Fdt) -> u64 {
    let mut all = tree.cpus().map(|cpu| cpu.timebase_frequency() as u64);
    let first = all.next().unwrap_or(0);
    for hz in all.filter(|&hz| hz != first) {
        crate::warn!("timer: harts disagree on timebase ({hz} vs {first} Hz), using {first}");
    }
    first
}

/// Let user mode read `time` (`rdtime`), as on Linux, for measuring.
///
/// TODO: a configuration with time protection would hide it, as part of
/// closing timing channels between partitions (design/prior-art.md in
/// sap-docs).
pub fn init() {
    // SAFETY: only grants U-mode read access to the time counter.
    unsafe { riscv::register::scounteren::set_tm() };
}

/// Let the timer interrupt. Interrupts must also be enabled globally
/// (`enable_interrupts`) for it to be taken.
pub fn enable() {
    // SAFETY: enables only the supervisor timer interrupt source, which the
    // trap handler handles.
    unsafe { sie::set_stimer() };
}

/// Interrupt at `deadline`, in `time` units; at once if that has passed. This also
/// clears a pending timer interrupt.
pub fn set(deadline: u64) {
    sbi::set_timer(deadline);
}
