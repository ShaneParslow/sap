//! The registers of the watchdog, as Linux's `sunxi_wdt.c` has them for the D1. Each is 32
//! bits. The boot tools use them too (`tools/board/d1/run.sh`).

use sap_rt::address::mapped;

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

/// How long the watchdog takes to run down, in the mode register's own numbers.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Period {
    Second = 0x1 << 4,
    /// 16 seconds, the longest.
    Longest = 0xb << 4,
}

/// The registers of the watchdog.
pub struct Registers {
    address: usize,
}

impl Registers {
    /// The registers mapped at `address`.
    ///
    /// # Safety
    /// They must stay mapped, readable and writable, while this is used, and be those of a
    /// watchdog of the D1's kind.
    pub unsafe fn new(address: usize) -> Self {
        Registers { address }
    }

    fn write(&self, offset: usize, value: u32) {
        // SAFETY: the registers are mapped (`new`), and `offset` is one of theirs. They
        // have no effect on memory, short of a reset of the machine.
        unsafe { mapped::<u32>(self.address + offset).write_volatile(value) }
    }

    /// Have the watchdog reset the machine in `period` from now, whatever it was doing.
    pub fn wind(&self, period: Period) {
        self.write(offset::CONFIGURATION, KEY | RESET_ALL);
        self.write(offset::MODE, KEY | period as u32 | RUNS);
        self.write(offset::CONTROL, WIND);
    }
}
