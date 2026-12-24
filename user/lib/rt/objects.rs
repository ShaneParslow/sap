//! Small kernel objects of the program's own, such as notifications and reply objects,
//! in the memory of its account: made when they are needed, many to a page.

use alloc::vec::Vec;

use sap_process::process_slot;
use sap_sys::abi::error;
use sap_sys::untyped;

use crate::account;
use crate::slots::{self, slot};

/// log2 of the memory taken at a time: the smallest chunk an account gives.
const CHUNK_BITS: u8 = 12;

/// Kernel objects of one type, each of them in use or spare. There are as many as were
/// ever in use at once, for as long as the program runs.
pub struct Pool {
    /// Their type (`sap_abi::object`), one that has no size to choose.
    object: usize,
    /// The capability to the memory that the next are made from.
    memory: Option<usize>,
    spare: Vec<usize>,
}

impl Pool {
    /// None yet, of type `object`.
    pub const fn new(object: usize) -> Self {
        Pool {
            object,
            memory: None,
            spare: Vec::new(),
        }
    }

    /// The slot of one that isn't in use. None if there isn't one and the account has no
    /// memory for another, or there is no slot.
    pub fn take(&mut self) -> Option<usize> {
        if let Some(spare) = self.spare.pop() {
            return Some(spare);
        }

        let made = slots::alloc()?;
        if let Some(memory) = self.memory {
            match untyped::retype(memory, self.object, 0, slot(made), 1) {
                Ok(()) => return Some(made),
                // It is full.
                Err(e) if e.0 == error::NOT_ENOUGH_MEMORY => self.memory = None,
                Err(_) => {
                    slots::free(made);
                    return None;
                }
            }
        }
        let is_made = self.grow().is_some_and(|memory| {
            let retyped = untyped::retype(memory, self.object, 0, slot(made), 1);
            retyped.is_ok()
        });
        if !is_made {
            slots::free(made);
        }
        is_made.then_some(made)
    }

    /// The object in slot `spare`, which came from here, isn't in use any more.
    pub fn give_back(&mut self, spare: usize) {
        self.spare.push(spare);
    }

    /// Take more memory to make objects from.
    fn grow(&mut self) -> Option<usize> {
        let memory = slots::alloc()?;
        match account::allocate(process_slot::ACCOUNT, CHUNK_BITS, slot(memory)) {
            Ok(_) => {
                self.memory = Some(memory);
                Some(memory)
            }
            Err(_) => {
                slots::free(memory);
                None
            }
        }
    }
}
