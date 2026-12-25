//! Timers of the program's own, in the memory of its account: each signals a
//! notification of the program's (`sap_sys::timer`), beside whatever else it
//! waits for there.

#[cfg(feature = "heap")]
use core::mem::ManuallyDrop;

#[cfg(feature = "heap")]
use sap_channel::{Channel, Release};
use sap_process::process_slot;
use sap_sys::abi::{object, rights};
use sap_sys::{sys, timer, untyped};

use crate::account;
use crate::slots::{self, OwnedSlot, slot};

/// log2 of the memory of one: the smallest chunk an account gives.
/// TODO: share a page among the small objects of a program, once some has more
/// than a few.
const CHUNK_BITS: u8 = 12;

/// Why there is no timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Account(account::Error),
    /// The notification isn't one that can be signalled, or not with a badge of
    /// the program's choosing.
    Kernel(sys::Error),
    /// There are no more slots.
    NoSlot,
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

/// A timer, there until it is dropped.
#[derive(Debug)]
pub struct Timer {
    /// Its two slots: the memory it is made from, then the timer.
    slots: usize,
    /// That memory, by its id in the account.
    chunk: u64,
}

impl Timer {
    /// One that signals `notification` with `badge`, a capability without a badge
    /// that may signal. It isn't armed yet.
    pub fn new(notification: usize, badge: u64) -> Result<Self, Error> {
        let badged = OwnedSlot::empty().ok_or(Error::NoSlot)?;
        let slots = slots::alloc_range(2).ok_or(Error::NoSlot)?;
        let chunk = account::allocate(process_slot::ACCOUNT, CHUNK_BITS, slot(slots));
        let made = Timer {
            slots,
            chunk: chunk
                .inspect_err(|_| slots::free_range(slots, 2))
                .map_err(Error::Account)?
                .id,
        };

        untyped::retype(slots, object::TIMER, 0, slot(made.number()), 1)?;
        // The timer keeps a copy of the capability it is given.
        let signals = slot(badged.number());
        signals.mint_from(slot(notification), rights::WRITE, badge)?;
        timer::set_notification(made.number(), badged.number())?;
        Ok(made)
    }

    /// The capability to it.
    pub fn number(&self) -> usize {
        self.slots + 1
    }

    /// Give it to `channel`, for its deadlines.
    #[cfg(feature = "heap")]
    pub(crate) fn time(self, channel: Channel<'_>) -> Channel<'_> {
        let timer = ManuallyDrop::new(self);
        let release = Release {
            run: end,
            with: [timer.slots as u64, timer.chunk],
        };
        channel.timed(timer.number(), release)
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        end([self.slots as u64, self.chunk]);
    }
}

/// End the timer made from chunk `chunk`, whose slots are the two from `first`.
fn end([first, chunk]: [u64; 2]) {
    // The timer goes with its memory.
    let _ = account::release(process_slot::ACCOUNT, chunk);
    let first = first as usize;
    for at in [first, first + 1] {
        let _ = slot(at).delete();
    }
    slots::free_range(first, 2);
}
