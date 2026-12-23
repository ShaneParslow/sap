//! Mapping frames that a program was given, or made, into its address space,
//! with the page tables that takes.

use sap_process::process_slot;
use sap_sys::abi::{attr, error, object};
use sap_sys::{sys, untyped, vspace};

use crate::account::{self, Error};
use crate::slots::{self, slot};

/// log2 of a page table's size.
const TABLE_BITS: u8 = 12;

/// Map the frame at `frame` at `address` with `rights` (`sap_abi::rights`), not
/// for running code from. Page tables where there are none come from the
/// program's account, and stay for as long as the program runs: use the same
/// addresses again.
pub fn map(frame: usize, address: usize, rights: usize) -> Result<(), Error> {
    let vspace = process_slot::VSPACE;
    loop {
        match vspace::map_frame(frame, vspace, address, rights, attr::EXECUTE_NEVER) {
            Err(e) if e.0 == error::FAILED_LOOKUP => add_table(address)?,
            done => return done.map_err(Error::Call),
        }
    }
}

/// Add a page table at the first level that has none for `address`.
fn add_table(address: usize) -> Result<(), Error> {
    let no_slots = Error::Call(sys::Error(error::NOT_ENOUGH_MEMORY));
    let first = slots::alloc_range(2).ok_or(no_slots)?;
    let table = first + 1;

    let chunk = match account::allocate(process_slot::ACCOUNT, TABLE_BITS, slot(first)) {
        Ok(chunk) => chunk,
        Err(e) => {
            slots::free_range(first, 2);
            return Err(e);
        }
    };
    let made = untyped::retype(first, object::PAGE_TABLE, 0, slot(table), 1);
    made.and_then(|()| vspace::map_page_table(table, process_slot::VSPACE, address))
        .map_err(|e| {
            // The table goes with its memory.
            let _ = account::release(process_slot::ACCOUNT, chunk.id);
            slots::free_range(first, 2);
            Error::Call(e)
        })
}
