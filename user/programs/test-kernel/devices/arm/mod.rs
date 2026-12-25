//! The devices of the Arm machines: QEMU's `virt`, with a PL031 as its clock, and boards with
//! SigmaStar's chips, which have a clock of their own.

mod pl031;
mod sigmastar;

use super::{CLOCK_VA, Clock, PAGE, read_clock, write_clock};

pub const CLOCKS: [Clock; 2] = [pl031::CLOCK, sigmastar::CLOCK];

/// A line that a device can have: QEMU's clock's.
pub const A_LINE: usize = pl031::CLOCK.line;
/// The registers of a virtio device.
pub const VIRTIO_ADDRESS: usize = 0xa00_0000;
/// The line of a virtio device that isn't there.
pub const UNUSED_LINE: usize = 32 + 16;
/// Lines that no device can have: the first ones are the CPU's own.
pub const NO_LINES: [usize; 4] = [0, 31, 1020, usize::MAX];
