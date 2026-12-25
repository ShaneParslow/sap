//! The devices of QEMU's `virt` machine for RISC-V: its clock is a goldfish RTC, which
//! counts nanoseconds.

use super::{read_clock, write_clock};

/// The name the clock goes by in the device tree, its registers' physical address, and
/// its interrupt line.
pub const CLOCK_NAME: &[u8] = b"google,goldfish-rtc\0";
pub const CLOCK_ADDRESS: usize = 0x10_1000;
pub const CLOCK_LINE: usize = 11;

/// The registers of a virtio device.
pub const VIRTIO_ADDRESS: usize = 0x1000_8000;
/// The line of a virtio device that isn't there.
pub const UNUSED_LINE: usize = 2;
/// Lines that no device can have.
pub const NO_LINES: [usize; 3] = [0, 1024, usize::MAX];

// The clock's registers, 32 bits each.
/// Nanoseconds since 1970, the low half first, which latches the high one.
const TIME_LOW: usize = 0x00;
const TIME_HIGH: usize = 0x04;
/// When the alarm rings, the high half first: writing the low one sets it.
const ALARM_LOW: usize = 0x08;
const ALARM_HIGH: usize = 0x0c;
/// Whether a ringing alarm interrupts, and turning the interrupt off again.
const INTERRUPT_ENABLED: usize = 0x10;
const CLEAR_INTERRUPT: usize = 0x1c;

/// The time since 1970, in the clock's own units.
pub fn time() -> u64 {
    let low = read_clock(TIME_LOW);
    u64::from(read_clock(TIME_HIGH)) << 32 | u64::from(low)
}

/// Make the alarm ring at once, and interrupt until it is made `quiet`.
pub fn ring_now() {
    ring_at(time());
}

/// The same in a moment, long enough to go to sleep before.
pub fn ring_soon() {
    ring_at(time() + 20_000_000);
}

fn ring_at(time: u64) {
    write_clock(INTERRUPT_ENABLED, 1);
    write_clock(ALARM_HIGH, (time >> 32) as u32);
    write_clock(ALARM_LOW, time as u32);
}

/// Stop the alarm.
pub fn quiet() {
    write_clock(CLEAR_INTERRUPT, 1);
}
