//! Pages of a new process: frames made from the parent's memory, filled
//! through the parent's scratch address, and mapped in the new address space,
//! with page tables added where they are missing.

use sap_abi::{attr, error, object, rights};
use sap_sys::cnode::SlotRef;
use sap_sys::vspace;

use crate::{LoadError, PAGE, Parent, Slots, retype};

/// An address space being built.
pub struct Space<'a> {
    pub parent: &'a Parent,
    /// Slots for the objects made for it.
    pub slots: &'a mut Slots,
    /// Its root page table.
    pub root: usize,
}

impl Space<'_> {
    /// A new frame, whose contents are zero.
    pub fn frame(&mut self) -> Result<usize, LoadError> {
        retype(self.parent, self.slots, object::FRAME_4K, 0)
    }

    /// A new frame, zeroes then filled by `fill`.
    pub fn filled_frame(&mut self, fill: impl FnOnce(&mut [u8; PAGE])) -> Result<usize, LoadError> {
        let frame = self.frame()?;
        let Parent {
            vspace, scratch, ..
        } = *self.parent;
        let read_write = rights::READ | rights::WRITE;
        vspace::map_frame(frame, vspace, scratch, read_write, attr::EXECUTE_NEVER)?;
        // SAFETY: the frame was just mapped read-write at the scratch address,
        // and nothing else uses that address.
        fill(unsafe { &mut *sap_sys::address::mapped::<[u8; PAGE]>(scratch) });
        vspace::unmap_frame(frame)?;
        Ok(frame)
    }

    /// Map `frame` at `va`.
    pub fn map(
        &mut self,
        frame: usize,
        va: usize,
        granted: usize,
        attributes: usize,
    ) -> Result<(), LoadError> {
        map(
            self.parent,
            self.slots,
            self.root,
            frame,
            va,
            granted,
            attributes,
        )
    }
}

/// Map `frame` at `va` in address space `space`, with rights `granted`,
/// adding the page tables that are missing.
pub fn map(
    parent: &Parent,
    slots: &mut Slots,
    space: usize,
    frame: usize,
    va: usize,
    granted: usize,
    attributes: usize,
) -> Result<(), LoadError> {
    let map = || vspace::map_frame(frame, space, va, granted, attributes);
    match map() {
        Err(error) if error.0 == error::FAILED_LOOKUP => {
            add_tables(parent, slots, space, va)?;
            Ok(map()?)
        }
        result => Ok(result?),
    }
}

/// Add page tables to address space `space` until `va` has every level.
pub fn add_tables(
    parent: &Parent,
    slots: &mut Slots,
    space: usize,
    va: usize,
) -> Result<(), LoadError> {
    loop {
        let table = retype(parent, slots, object::PAGE_TABLE, 0)?;
        match vspace::map_page_table(table, space, va) {
            Ok(()) => {}
            Err(error) if error.0 == error::DELETE_FIRST => {
                // Every level was there: this table isn't needed.
                SlotRef::new(parent.cnode, table).delete()?;
                slots.put_back(table);
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
    }
}
