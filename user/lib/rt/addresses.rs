//! The program's addresses: which of them nothing uses.
//!
//! A program starts with one range of addresses that nothing is mapped at
//! (`sap_process::Startup::addresses`). The heap grows into it from its start
//! (`crate::heap`), and `Addresses` are handed out from its end: for stacks, channels,
//! a device's registers and whatever else a program maps. So neither has a size of its
//! own, and nothing is at an address that is fixed.
//!
//! Addresses come with the page tables for them, which are the heap's to make and stay
//! for as long as the program runs. Ranges that were given back are handed out again
//! first, so there are only as many tables as the most addresses ever in use at a time
//! need.

use alloc::vec::Vec;
use core::ops::Range;

use sap_sys::abi::error;
use sap_sys::sys::Error;

use crate::heap;
use crate::sync::Mutex;

const PAGE: usize = 4096;

/// The ranges that were given back, in order; no two are next to each other.
struct Free {
    ranges: Vec<Range<usize>>,
    /// How many are handed out.
    handed_out: usize,
}

static FREE: Mutex<Free> = Mutex::new(Free {
    ranges: Vec::new(),
    handed_out: 0,
});

/// Give the lock its notification.
pub(crate) fn init(notification: usize) {
    FREE.set_notification(notification);
}

/// Addresses in whole pages, with page tables in place, for whoever has this. What was
/// mapped there must be gone when it is dropped, as others get them then.
#[derive(Debug)]
#[must_use = "they are given back when this is dropped"]
pub struct Addresses {
    start: usize,
    pages: usize,
}

impl Addresses {
    /// `pages` pages of addresses. Fails if there are no more, or no memory for page
    /// tables.
    pub fn new(pages: usize) -> Result<Self, Error> {
        let full = Error(error::NOT_ENOUGH_MEMORY);
        let mut free = FREE.lock();
        // An entry for each that is handed out, this one too, and one while they are
        // joined.
        let entries = (free.handed_out + 2).saturating_sub(free.ranges.len());
        free.ranges.try_reserve(entries).map_err(|_| full)?;

        let bytes = pages.checked_mul(PAGE).ok_or(full)?;
        let start = match free.take(bytes) {
            Some(start) => start,
            None => heap::take_addresses(bytes)?,
        };
        free.handed_out += 1;
        Ok(Addresses { start, pages })
    }

    /// The first address.
    pub fn start(&self) -> usize {
        self.start
    }

    /// The address of page `index`.
    pub fn page(&self, index: usize) -> usize {
        assert!(index < self.pages, "addresses: no page {index}");
        self.start + index * PAGE
    }
}

impl Drop for Addresses {
    fn drop(&mut self) {
        let mut free = FREE.lock();
        free.handed_out -= 1;
        if self.pages > 0 {
            free.give_back(self.start..self.start + self.pages * PAGE);
        }
    }
}

impl Free {
    /// `bytes` bytes of addresses from a range that was given back, if one has as many:
    /// from the end of the last, so that those at the start can go back to the heap.
    fn take(&mut self, bytes: usize) -> Option<usize> {
        let fits = |range: &Range<usize>| range.len() >= bytes;
        let index = self.ranges.iter().rposition(fits)?;
        let range = &mut self.ranges[index];
        range.end -= bytes;
        let start = range.end;
        if range.start == range.end {
            self.ranges.remove(index);
        }
        Some(start)
    }

    /// Put `range` with the others, joined with those next to it, or back at the heap's
    /// end if it is there. This allocates nothing, as `Addresses::new` made room.
    fn give_back(&mut self, mut range: Range<usize>) {
        let index = self
            .ranges
            .partition_point(|other| other.end <= range.start);
        if self
            .ranges
            .get(index)
            .is_some_and(|next| next.start == range.end)
        {
            range.end = self.ranges.remove(index).end;
        }
        let previous = index
            .checked_sub(1)
            .filter(|&i| self.ranges[i].end == range.start);
        let index = match previous {
            Some(previous) => {
                range.start = self.ranges.remove(previous).start;
                previous
            }
            None => index,
        };

        if !heap::return_addresses(range.clone()) {
            self.ranges.insert(index, range);
        }
    }
}
