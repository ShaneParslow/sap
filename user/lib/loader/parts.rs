//! The CNode with the capabilities to all that a process is made of, in no particular
//! order. It is made from the process's own memory, so ending that ends both.

use sap_abi::object;
use sap_sys::cnode::SlotRef;
use sap_sys::sys::Error;

use crate::{LoadError, Parent, Slots, retype};

/// How many objects a process has besides its pages and the page tables for them, at
/// most: its thread, CNode and address space, and the tables above others.
const OTHERS: usize = 24;
/// A page table for this many pages in a row, or more on some machines.
const PAGES_PER_TABLE: usize = 128;

pub struct Parts {
    /// The caller's slot with the capability to it.
    pub cnode: usize,
    /// log2 of its slots, and how many of them are in use.
    radix: usize,
    used: usize,
}

impl Parts {
    /// One with room for the objects of a process with `pages` pages.
    pub fn new(parent: &Parent, slots: &mut Slots, pages: usize) -> Result<Parts, LoadError> {
        let count = pages + pages / PAGES_PER_TABLE + OTHERS;
        let radix = count.next_power_of_two().ilog2() as usize;
        Ok(Parts {
            cnode: retype(parent, slots, object::CNODE, radix)?,
            radix,
            used: 0,
        })
    }

    /// Its next slot, for a capability to one more object.
    pub fn next(&mut self) -> SlotRef {
        self.used += 1;
        SlotRef {
            root: self.cnode,
            index: self.used - 1,
            depth: self.radix,
        }
    }

    /// Move the capability in `from` into it.
    pub fn keep(&mut self, from: SlotRef) -> Result<(), Error> {
        self.next().move_from(from)
    }
}
