//! The random number generator in SigmaStar's SSD202D, as Linux for these chips has it
//! (`msc313-rng.c`, by linux-chenxing): it makes 16 bits at a time and says when there are
//! new ones. How it makes them isn't documented.
//!
//! TODO: find out how much of what it gives is random, before keys that matter are made on
//! this board. The program `random` takes it for all of it.

use sap_rt::address::mapped;
use sap_rt::sys;

/// The offsets of the registers, of 16 bits each.
const CONTROL: usize = 0x0;
const VALUE: usize = 0x8;
const STATUS: usize = 0xc;

/// In `CONTROL`: the device runs.
const RUNNING: u16 = 1 << 7;
/// In `STATUS`: `VALUE` is new.
const READY: u16 = 1 << 0;

/// The device, running.
pub struct Source {
    registers: usize,
    /// How long it may take for a value, in units of time.
    longest: u64,
}

impl Source {
    /// Start the device whose registers are mapped at `registers`. There are `timer_hz` units
    /// of time in a second.
    ///
    /// # Safety
    /// They must be such a device's, and stay mapped, readable and writable.
    pub unsafe fn start(registers: usize, timer_hz: u64) -> Self {
        let source = Source {
            registers,
            longest: timer_hz,
        };
        let control = source.read(CONTROL) | RUNNING;
        // SAFETY: a register (this function's guarantee).
        unsafe { source.register(CONTROL).write_volatile(control) };
        source
    }

    fn register(&self, offset: usize) -> *mut u16 {
        mapped(self.registers + offset)
    }

    fn read(&self, offset: usize) -> u16 {
        // SAFETY: a register (`start`).
        unsafe { self.register(offset).read_volatile() }
    }

    /// Fill `out` with bytes that the device gives for this alone.
    pub fn fill(&mut self, out: &mut [u8]) {
        for bytes in out.chunks_mut(size_of::<u16>()) {
            let latest = sys::time() + self.longest;
            while self.read(STATUS) & READY == 0 {
                assert!(
                    sys::time() < latest,
                    "sigmastar-random: the device gives nothing"
                );
            }
            let value = self.read(VALUE).to_le_bytes();
            bytes.copy_from_slice(&value[..bytes.len()]);
        }
    }
}
