//! The slots that capabilities pass through. The manager's records keep their
//! capabilities in CNodes outside its capability space (`crate::table`), but only
//! what is in that space can be used or given away: for that it is put in the
//! manager's hand.

use alloc::vec::Vec;

use sap_rt::abi::rights;
use sap_rt::cnode::SlotRef;
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, slot};
use sap_rt::sys::Error;

/// The most capabilities a reply carries.
const SLOTS: usize = 2;

#[derive(Clone, Copy)]
pub struct Hand {
    /// The first of its slots.
    first: usize,
}

impl Hand {
    pub fn new() -> Hand {
        let first = slots::alloc_range(SLOTS).expect("memory: slots to give from");
        Hand { first }
    }

    /// Empty it: a caller that made no room for capabilities left them in it.
    fn clear(self) {
        for index in 0..SLOTS {
            let _ = slot(self.first + index).delete();
        }
    }

    /// Run `with` on the address of the capability in `place`, which is back there
    /// afterwards.
    pub fn hold(
        self,
        place: SlotRef,
        with: impl FnOnce(usize) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.clear();
        slot(self.first).move_from(place)?;
        let result = with(self.first);
        let back = place.move_from(slot(self.first));
        back.expect("memory: a capability back in its place");
        result
    }

    /// Copies of the capabilities in `places`, for the next reply.
    pub fn copies<const N: usize>(self, places: [SlotRef; N]) -> Result<Vec<Give>, Error> {
        const { assert!(N <= SLOTS) };
        self.clear();
        for (index, place) in places.into_iter().enumerate() {
            slot(self.first + index).copy_from(place, rights::ALL)?;
        }
        Ok((0..N)
            .map(|index| Give::moved(self.first + index))
            .collect())
    }
}
