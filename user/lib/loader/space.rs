//! Pages of a new process: frames made from the parent's memory, filled
//! through the parent's scratch address, and mapped in the new address space,
//! with page tables added where they are missing.

use sap_abi::{attr, error, object, rights};
use sap_sys::cnode::SlotRef;
use sap_sys::sys::Error;
use sap_sys::vspace;

use crate::parts::Parts;
use crate::{LoadError, PAGE, Parent, Slots, retype};

/// An address space being built, or added to.
pub struct Space<'a> {
    pub parent: &'a Parent,
    /// Slots for the objects made for it.
    pub slots: &'a mut Slots,
    /// Its root page table.
    pub root: usize,
    /// Where the capabilities to them go once they are in place. Without that, they
    /// stay in `slots`.
    pub parts: Option<Parts>,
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

    /// Map `frame` at `va`, with rights `granted`, adding the page tables that are
    /// missing.
    pub fn map(
        &mut self,
        frame: usize,
        va: usize,
        granted: usize,
        attributes: usize,
    ) -> Result<(), LoadError> {
        let space = self.root;
        let map = || vspace::map_frame(frame, space, va, granted, attributes);
        match map() {
            Err(error) if error.0 == error::FAILED_LOOKUP => {
                self.add_tables(va)?;
                Ok(map()?)
            }
            result => Ok(result?),
        }
    }

    /// Add page tables until `va` has every level.
    pub fn add_tables(&mut self, va: usize) -> Result<(), LoadError> {
        while let Some(table) = add_table(self.parent, self.slots, self.root, va)? {
            self.keep(table)?;
        }
        Ok(())
    }

    /// The object whose capability is in slot `made`, the last one taken, is in place.
    pub fn keep(&mut self, made: usize) -> Result<(), Error> {
        if let Some(parts) = &mut self.parts {
            parts.keep(SlotRef::new(self.parent.cnode, made))?;
            self.slots.put_back(made);
        }
        Ok(())
    }
}

/// Add page tables to address space `space` until `va` has every level.
pub fn add_tables(
    parent: &Parent,
    slots: &mut Slots,
    space: usize,
    va: usize,
) -> Result<(), LoadError> {
    while add_table(parent, slots, space, va)?.is_some() {}
    Ok(())
}

/// Add a page table to address space `space` at the first level that has none for `va`:
/// its slot, unless every level was there.
fn add_table(
    parent: &Parent,
    slots: &mut Slots,
    space: usize,
    va: usize,
) -> Result<Option<usize>, LoadError> {
    let table = retype(parent, slots, object::PAGE_TABLE, 0)?;
    match vspace::map_page_table(table, space, va) {
        Ok(()) => Ok(Some(table)),
        Err(error) if error.0 == error::DELETE_FIRST => {
            // This one isn't needed.
            SlotRef::new(parent.cnode, table).delete()?;
            slots.put_back(table);
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}
