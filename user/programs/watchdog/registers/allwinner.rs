//! The watchdog in Allwinner's D1, as Linux's `sunxi_wdt.c` has it. Its registers have 32
//! bits. The boot tools use them too (`tools/board/d1/run.sh`).

use sap_rt::address::mapped;

use super::Period;

/// Offsets of the registers used here.
mod offset {
    /// Winds the watchdog.
    pub const CONTROL: usize = 0x10;
    /// What happens when it runs down.
    pub const CONFIGURATION: usize = 0x14;
    /// Whether it runs, and how long it takes to run down.
    pub const MODE: usize = 0x18;
}

/// The upper half of whatever is written to the configuration or the mode, or the write is
/// ignored.
const KEY: u32 = 0x16aa << 16;
/// What winds the watchdog.
const WIND: u32 = 0x14af;
/// The configuration that resets all of the chip.
const RESET_ALL: u32 = 1;
/// The mode's bit that has it run.
const RUNS: u32 = 1;

/// Have the watchdog reset the machine in `period` from now.
///
/// # Safety
/// The registers of such a watchdog must be mapped at `address`, to be written.
pub unsafe fn wind(address: usize, period: Period) {
    let write = |offset: usize, value: u32| {
        // SAFETY: one of the registers, which are mapped (this function's guarantee). They
        // have no effect on memory, short of a reset of the machine.
        unsafe { mapped::<u32>(address + offset).write_volatile(value) }
    };
    // The mode has its own numbers for how long.
    let period = match period {
        Period::Second => 0x1 << 4,
        Period::SixteenSeconds => 0xb << 4,
    };

    write(offset::CONFIGURATION, KEY | RESET_ALL);
    write(offset::MODE, KEY | period | RUNS);
    write(offset::CONTROL, WIND);
}
