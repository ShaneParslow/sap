//! The memory an instance is made from, and all it may use: a memory account
//! of the instance's own (`interfaces/system/memory.capnp`), a child of the
//! supervisor's or of a caller's that pays. What the supervisor needs to run
//! it is on another (`crate::overhead`). Ending the instance is ending
//! its account, which deletes every kernel object made from its memory.

use sap_interfaces::component_capnp::limits;
use sap_process::process_slot;
use sap_rt::{account, println, slots};

use crate::objects::{drop_slot, new_slot};
use crate::supervisor::StartError;

/// An instance's memory account, by the slots of its capabilities.
pub struct Memory {
    /// The account, which the instance gets a copy of.
    pub account: usize,
    /// Its control, to empty it and end it, and for the overheads of the
    /// components the instance starts.
    pub control: usize,
    /// The untyped memory from it that the instance's process is built
    /// from.
    pub process: usize,
}

impl Memory {
    /// The account `limits` asks for, a child of the account in slot
    /// `parent`.
    pub fn new(parent: usize, limits: limits::Reader) -> Result<Memory, StartError> {
        let terms = limits.get_memory()?;
        let reservation = terms.get_reservation();
        let limit = terms.get_limit();

        let process = new_slot()?;
        // The account's own capability, then its control's.
        let Some(caps) = slots::alloc_range(2) else {
            slots::free(process);
            return Err(StartError::Full);
        };
        if account::child(parent, reservation, limit, process_slot::CNODE, caps).is_err() {
            slots::free_range(caps, 2);
            slots::free(process);
            return Err(StartError::OverLimit);
        }

        Ok(Memory {
            account: caps,
            control: caps + 1,
            process,
        })
    }

    /// Allocate the memory to build a process from, of the size `limits`
    /// gives.
    pub fn allocate_process(&self, limits: limits::Reader) -> Result<(), StartError> {
        let bits = limits.get_memory()?.get_process_bits();
        account::allocate(self.account, bits, process_slot::CNODE, self.process)
            .map_err(|_| StartError::OverLimit)?;
        Ok(())
    }

    /// Destroy everything made from the memory, and keep it for a new
    /// process, with the limit `limits` gives.
    pub fn empty(&self, limits: limits::Reader) -> Result<(), StartError> {
        account::revoke(self.control).map_err(|_| StartError::OverLimit)?;
        let limit = limits.get_memory()?.get_limit();
        account::set_limit(self.control, limit).map_err(|_| StartError::OverLimit)
    }

    /// Destroy everything made from the memory, and give it back.
    pub fn end(&self) {
        if let Err(error) = account::destroy(self.control) {
            println!("supervisor: ending an account failed: {error:?}");
        }
        for cap in [self.account, self.control, self.process] {
            drop_slot(cap);
        }
    }
}
