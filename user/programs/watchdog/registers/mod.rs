//! The registers of the watchdogs that this program drives: one module for each maker's.

mod allwinner;
mod sigmastar;

/// Whose watchdog it is, which says what the registers are.
#[derive(Clone, Copy)]
pub enum Maker {
    /// The one in Allwinner's D1 that resets all of the chip.
    Allwinner,
    /// The one in SigmaStar's SSD202D and its relatives.
    SigmaStar,
}

impl Maker {
    /// Whose it is by the names in `compatible`, the property of a device tree: texts that
    /// each end with a zero byte.
    pub fn of(compatible: &[u8]) -> Option<Maker> {
        let mut names = compatible.split(|&byte| byte == 0);
        names.find_map(|name| match name {
            b"allwinner,sun20i-d1-wdt-reset" => Some(Maker::Allwinner),
            b"mstar,msc313e-wdt" => Some(Maker::SigmaStar),
            _ => None,
        })
    }
}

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
