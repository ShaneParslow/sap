//! The clock in SigmaStar's chips, as Linux's `rtc-msc313.c` has it. Its interrupt goes
//! through the maker's own controller (`kernel/arch/arm/interrupts/sigmastar.rs`).
//!
//! It counts a clock of 12 MHz down to seconds, or whatever it is told a second is: here a
//! millisecond, so that alarms don't take long.

use sap_rt::address::mapped;

use super::{CLOCK_VA, Clock, PAGE};

const ADDRESS: usize = 0x1f00_2400;

/// Its line is number 44 of those that go through the controller, whose first is number 32
/// of those that the device tree counts for the GIC, after the CPU's own.
pub const CLOCK: Clock = Clock {
    name: b"mstar,msc313-rtc\0",
    address: ADDRESS,
    line: 32 + 32 + 44,
    start,
    time: || u64::from(time()),
    ring_now: || ring_in(2, true),
    ring_soon: || ring_in(20, false),
    quiet,
};

// Its registers, 16 bits each; numbers of 32 bits have two, the low half first.
const CONTROL: usize = 0x00;
/// How much of the 12 MHz is a second.
const FREQUENCY: usize = 0x04;
/// What the time is set to, that at which the alarm rings, and the time.
const NEW_TIME: usize = 0x0c;
const ALARM: usize = 0x14;
const TIME: usize = 0x20;
/// Whether the alarm rings.
const STATUS: usize = 0x1c;
const RINGS: u16 = 1 << 0;

// What the control register's bits do: let the clock out of its reset; have it count; set
// the time, and take it for reading, both of which are 0 again when that is done; hold the
// interrupt back; and stop the alarm.
const NO_RESET: u16 = 1 << 0;
const COUNT: u16 = 1 << 1;
const SET: u16 = 1 << 3;
const READ: u16 = 1 << 4;
const NO_INTERRUPT: u16 = 1 << 5;
const CLEAR_INTERRUPT: u16 = 1 << 7;

fn register(offset: usize) -> *mut u16 {
    mapped(CLOCK_VA + ADDRESS % PAGE + offset)
}

fn read(offset: usize) -> u16 {
    // SAFETY: the clock's registers are mapped while it is used (`Clock`), and reading them
    // has no other effect.
    unsafe { register(offset).read_volatile() }
}

fn write(offset: usize, value: u16) {
    // SAFETY: as in `read`; they affect nothing but the clock.
    unsafe { register(offset).write_volatile(value) }
}

/// Write `number` to the two registers from `offset` on.
fn write_number(offset: usize, number: u32) {
    write(offset, number as u16);
    write(offset + 4, (number >> 16) as u16);
}

/// Have the clock do what `bit` of the control register is for, and wait until it has.
fn run(bit: u16) {
    write(CONTROL, read(CONTROL) | bit);
    while read(CONTROL) & bit != 0 {}
}

fn start() {
    write(CONTROL, NO_RESET | NO_INTERRUPT);
    write_number(FREQUENCY, 12_000);
    write_number(NEW_TIME, 1);
    write(CONTROL, NO_RESET | NO_INTERRUPT | COUNT);
    run(SET);
}

fn time() -> u32 {
    run(READ);
    u32::from(read(TIME)) | u32::from(read(TIME + 4)) << 16
}

/// Have the alarm ring in `milliseconds`, and wait for that if `waits`.
fn ring_in(milliseconds: u32, waits: bool) {
    write_number(ALARM, time() + milliseconds);
    write(CONTROL, read(CONTROL) & !NO_INTERRUPT);
    while waits && read(STATUS) & RINGS == 0 {}
}

fn quiet() {
    write(CONTROL, read(CONTROL) | CLEAR_INTERRUPT);
}
