//! The watchdog in SigmaStar's SSD202D, as Linux's `msc313e_wdt.c` has it: it counts up from
//! 0, and resets the machine when it gets to its period, unless that is 0. Its registers
//! have 16 bits. The boot tools use them too (`tools/board/dongshanpi/receiver.rs`).

use sap_rt::address::mapped;

use super::Period;

/// Offsets of the registers.
mod offset {
    /// Starts it again from 0.
    pub const CLEAR: usize = 0x00;
    /// The period's halves.
    pub const PERIOD_LOW: usize = 0x10;
    pub const PERIOD_HIGH: usize = 0x14;
}

/// How often it counts in a second: half of the board's crystal, on every board with it.
const FREQUENCY: u32 = 12_000_000;

/// Have the watchdog reset the machine in `period` from now.
///
/// # Safety
/// The registers of such a watchdog must be mapped at `address`, to be written.
pub unsafe fn wind(address: usize, period: Period) {
    let write = |offset: usize, value: u16| {
        // SAFETY: one of the registers, which are mapped (this function's guarantee). They
        // have no effect on memory, short of a reset of the machine.
        unsafe { mapped::<u16>(address + offset).write_volatile(value) }
    };
    let period = match period {
        Period::Second => FREQUENCY,
        Period::SixteenSeconds => 16 * FREQUENCY,
    };

    // It must never have counted past the period, or it resets the machine: so from 0, and
    // the high half first, as the low one alone could be next to nothing.
    write(offset::CLEAR, 1);
    write(offset::PERIOD_HIGH, (period >> 16) as u16);
    write(offset::PERIOD_LOW, period as u16);
    write(offset::CLEAR, 1);
}
