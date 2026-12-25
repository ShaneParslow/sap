//! The clock of QEMU's `virt` machine for Arm, a PL031, which counts seconds.

use super::{Clock, read_clock, write_clock};

/// Its line is number 2 of those the device tree counts, after the CPU's own.
pub const CLOCK: Clock = Clock {
    name: b"arm,pl031\0",
    address: 0x901_0000,
    line: 32 + 2,
    start: || (),
    time: || u64::from(read_clock(TIME)),
    ring_now,
    ring_soon,
    quiet: || write_clock(CLEAR_INTERRUPT, 1),
};

// Its registers, 32 bits each.
/// Seconds since 1970, and those at which the alarm rings.
const TIME: usize = 0x00;
const ALARM: usize = 0x04;
/// Whether a ringing alarm interrupts, whether it rings, and stopping it.
const INTERRUPT_ENABLED: usize = 0x10;
const RINGS: usize = 0x14;
const CLEAR_INTERRUPT: usize = 0x1c;

fn ring_now() {
    write_clock(INTERRUPT_ENABLED, 1);
    // It rings when both are the same: once more if a second began between them.
    loop {
        write_clock(ALARM, read_clock(TIME));
        if read_clock(RINGS) != 0 {
            return;
        }
    }
}

/// When the next second begins, or the one after if that is close.
fn ring_soon() {
    write_clock(INTERRUPT_ENABLED, 1);
    write_clock(ALARM, read_clock(TIME) + 2);
}
