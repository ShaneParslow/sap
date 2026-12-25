//! Address-space invocations (RISC-V): page tables, frames, ASIDs.

use sap_abi::args::{frame_get_address, frame_map, page_table_map};
use sap_abi::{error, label};

use crate::sys::{Error, invoke};

/// Install the page table at `page_table` in address space `vspace`, at the
/// first level below the root that has no table covering `va`.
pub fn map_page_table(page_table: usize, vspace: usize, va: usize) -> Result<(), Error> {
    let mut words = [0; page_table_map::LENGTH];
    words[page_table_map::VADDR] = va as u64;
    invoke(page_table, label::PAGE_TABLE_MAP, &words, &[vspace]).map(drop)
}

pub fn unmap_page_table(page_table: usize) -> Result<(), Error> {
    invoke(page_table, label::PAGE_TABLE_UNMAP, &[], &[]).map(drop)
}

/// Map the frame at `frame` at `va` in `vspace` with `rights`
/// (`sap_abi::rights`) and `attributes` (`sap_abi::attr`).
pub fn map_frame(
    frame: usize,
    vspace: usize,
    va: usize,
    rights: usize,
    attributes: usize,
) -> Result<(), Error> {
    let mut words = [0; frame_map::LENGTH];
    words[frame_map::VADDR] = va as u64;
    words[frame_map::RIGHTS] = rights as u64;
    words[frame_map::ATTRIBUTES] = attributes as u64;
    invoke(frame, label::FRAME_MAP, &words, &[vspace]).map(drop)
}

/// `map_frame`, adding page tables when the address has none: a table from
/// `new_table` is installed at the first missing level, until the frame
/// maps. Tables are only made when needed.
pub fn map_frame_with_tables(
    frame: usize,
    vspace: usize,
    va: usize,
    rights: usize,
    attributes: usize,
    mut new_table: impl FnMut() -> Result<usize, Error>,
) -> Result<(), Error> {
    loop {
        match map_frame(frame, vspace, va, rights, attributes) {
            Err(e) if e.0 == error::FAILED_LOOKUP => map_page_table(new_table()?, vspace, va)?,
            done => return done,
        }
    }
}

pub fn unmap_frame(frame: usize) -> Result<(), Error> {
    invoke(frame, label::FRAME_UNMAP, &[], &[]).map(drop)
}

/// The frame's physical address.
pub fn frame_address(frame: usize) -> Result<usize, Error> {
    let results = invoke(frame, label::FRAME_GET_ADDRESS, &[], &[])?;
    Ok(results[frame_get_address::ADDRESS] as usize)
}

/// Make the unmapped page table at `page_table` the root of a new address
/// space, using the ASID pool at `pool`.
pub fn assign_asid(pool: usize, page_table: usize) -> Result<(), Error> {
    invoke(pool, label::ASID_POOL_ASSIGN, &[], &[page_table]).map(drop)
}
