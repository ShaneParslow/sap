//! The registers of the watchdogs that this program drives: one module for each maker's.

mod allwinner;
mod sigmastar;

use crate::components::watchdog_capnp::Maker;

/// How long a watchdog takes to run down.
#[derive(Clone, Copy)]
pub enum Period {
    Second,
    /// The longest that all of them can.
    SixteenSeconds,
}

/// The registers of a watchdog.
pub struct Registers {
    address: usize,
    maker: Maker,
}

impl Registers {
    /// The registers of `maker`'s watchdog, mapped at `address`.
    ///
    /// # Safety
    /// They must stay mapped, readable and writable, while this is used, and be those of a
    /// watchdog of `maker`'s.
    pub unsafe fn new(address: usize, maker: Maker) -> Self {
        Registers { address, maker }
    }

    /// Have the watchdog reset the machine in `period` from now, whatever it was doing.
    pub fn wind(&self, period: Period) {
        // SAFETY: the registers are mapped and of this kind (`new`).
        unsafe {
            match self.maker {
                Maker::Allwinner => allwinner::wind(self.address, period),
                Maker::SigmaStar => sigmastar::wind(self.address, period),
            }
        }
    }
}
