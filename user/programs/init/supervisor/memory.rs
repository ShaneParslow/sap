//! The memory an instance is made from, all of it: ending the instance is
//! revoking its memory, which deletes every kernel object made from it.
//!
//! It is a memory account of the instance's own
//! (`interfaces/system/memory.capnp`), a child of the supervisor's or of a
//! caller's that pays; or, for the memory manager, which can't be its own
//! client, untyped memory from the supervisor's pool.

use sap_interfaces::component_capnp::limits;
use sap_rt::abi::{object, root_task};
use sap_rt::{account, println, slots};

use super::message::{account_terms, untyped_terms};
use super::objects::{drop_original, drop_slot, new_object, new_slot, slot};
use super::{StartError, Supervisor};

/// Where an instance's objects come from, by the slots of its capabilities.
pub(super) enum Memory {
    /// Untyped memory carved from the pool.
    Untyped(usize),
    /// A memory account: its own capability, its control, and the chunk of
    /// it the instance is built from.
    Account {
        account: usize,
        control: usize,
        chunk: usize,
    },
}

/// What the loader builds a process from.
pub(super) struct ProcessMemory {
    /// Untyped memory for the process's objects.
    pub untyped: usize,
    /// log2 of the part of it the process gets as its own; 0 for none.
    pub spare_bits: u8,
    /// The account the process gets, if it has one.
    pub account: Option<usize>,
}

impl Memory {
    /// The untyped memory `limits` asks for, carved from `pool`.
    pub fn from_pool(pool: usize, limits: limits::Reader) -> Result<Memory, StartError> {
        let bits = untyped_terms(limits)?.get_bits() as usize;
        let memory = new_object(pool, object::UNTYPED, bits).map_err(|_| StartError::OverLimit)?;
        Ok(Memory::Untyped(memory))
    }

    /// The account `limits` asks for, a child of the account in slot
    /// `parent`.
    pub fn from_account(parent: usize, limits: limits::Reader) -> Result<Memory, StartError> {
        let terms = account_terms(limits)?;
        let reservation = terms.get_reservation();
        let limit = terms.get_limit();

        // The account's own capability, then its control's.
        let caps = slots::alloc_range(2).expect("init: out of slots");
        let cnode = root_task::slot::CNODE;
        if account::child(parent, reservation, limit, cnode, caps).is_err() {
            slots::free_range(caps, 2);
            return Err(StartError::OverLimit);
        }

        Ok(Memory::Account {
            account: caps,
            control: caps + 1,
            chunk: new_slot(),
        })
    }

    /// Get the memory ready to build a process from: an account's chunk is
    /// allocated now.
    pub fn for_process(&self, limits: limits::Reader) -> Result<ProcessMemory, StartError> {
        match *self {
            Memory::Untyped(untyped) => Ok(ProcessMemory {
                untyped,
                spare_bits: untyped_terms(limits)?.get_spare_bits(),
                account: None,
            }),

            Memory::Account { account, chunk, .. } => {
                let bits = account_terms(limits)?.get_process_bits();
                account::allocate(account, bits, root_task::slot::CNODE, chunk)
                    .map_err(|_| StartError::OverLimit)?;
                Ok(ProcessMemory {
                    untyped: chunk,
                    spare_bits: 0,
                    account: Some(account),
                })
            }
        }
    }

    /// Destroy everything made from the memory, and keep it for a new
    /// process, with the limit `limits` gives.
    pub fn empty(&self, limits: limits::Reader) -> Result<(), StartError> {
        match *self {
            Memory::Untyped(memory) => {
                let _ = slot(memory).revoke();
            }

            Memory::Account { control, .. } => {
                account::revoke(control).map_err(|_| StartError::OverLimit)?;
                let limit = account_terms(limits)?.get_limit();
                account::set_limit(control, limit).map_err(|_| StartError::OverLimit)?;
            }
        }
        Ok(())
    }

    /// Destroy everything made from the memory, and give it back.
    pub fn end(&self) {
        match *self {
            Memory::Untyped(memory) => drop_original(memory),

            Memory::Account {
                account,
                control,
                chunk,
            } => {
                if let Err(error) = account::destroy(control) {
                    println!("init: ending an account failed: {error:?}");
                }
                for cap in [account, control, chunk] {
                    drop_slot(cap);
                }
            }
        }
    }
}

impl Supervisor {
    /// The memory a component of the supervisor's own composition with
    /// `limits` is made from: untyped from its pool, or a child of its
    /// account.
    pub(super) fn memory(&self, limits: limits::Reader) -> Result<Memory, StartError> {
        match limits.get_memory().which()? {
            limits::memory::Untyped(_) => Memory::from_pool(self.pool, limits),
            limits::memory::Account(_) => {
                let (account, _) = self.account.ok_or(StartError::BadComponent)?;
                Memory::from_account(account, limits)
            }
        }
    }
}
