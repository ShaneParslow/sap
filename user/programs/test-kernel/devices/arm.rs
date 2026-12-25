//! The devices of QEMU's `virt` machine for Arm: its clock is a PL031, which counts
//! seconds.

use super::{read_clock, write_clock};

/// The name the clock goes by in the device tree, its registers' physical address, and
/// its interrupt line: number 2 of those the device tree counts, after the CPU's own.
pub const CLOCK_NAME: &[u8] = b"arm,pl031\0";
pub const CLOCK_ADDRESS: usize = 0x901_0000;
pub const CLOCK_LINE: usize = 32 + 2;

/// The registers of a virtio device.
pub const VIRTIO_ADDRESS: usize = 0xa00_0000;
/// The line of a virtio device that isn't there.
pub const UNUSED_LINE: usize = 32 + 16;
/// Lines that no device can have: the first ones are the CPU's own.
pub const NO_LINES: [usize; 4] = [0, 31, 1020, usize::MAX];

// The clock's registers, 32 bits each.
/// Seconds since 1970, and those at which the alarm rings.
const TIME: usize = 0x00;
const ALARM: usize = 0x04;
/// Whether a ringing alarm interrupts, whether it rings, and stopping it.
const INTERRUPT_ENABLED: usize = 0x10;
const RINGS: usize = 0x14;
const CLEAR_INTERRUPT: usize = 0x1c;

/// The time since 1970, in the clock's own units.
pub fn time() -> u64 {
    u64::from(read_clock(TIME))
}

/// Make the alarm ring at once, and interrupt until it is made `quiet`.
pub fn ring_now() {
    write_clock(INTERRUPT_ENABLED, 1);
    // It rings when both are the same: once more if a second began between them.
    loop {
        write_clock(ALARM, read_clock(TIME));
        if read_clock(RINGS) != 0 {
            return;
        }
    }
}

/// The same when the next second begins, or the one after if that is close.
pub fn ring_soon() {
    write_clock(INTERRUPT_ENABLED, 1);
    write_clock(ALARM, read_clock(TIME) + 2);
}

/// Stop the alarm.
pub fn quiet() {
    write_clock(CLEAR_INTERRUPT, 1);
}
