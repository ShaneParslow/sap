//! The shape of the program's capability space, once the runtime has started: a
//! root CNode whose slots hold the CNodes with the program's slots.
//!
//! A process starts with a single CNode, guarded so that a slot's number is its
//! capability address. `split` puts a root above it without changing what any
//! number means: that CNode becomes the first under the root, and holds numbers
//! below `NUMBERS_PER_NODE`; the one at place `n` holds those from
//! `n * NUMBERS_PER_NODE` on, as many as it has slots. The kernel's walk
//! through both is `kernel/cspace.rs`.
//!
//! `process_slot::CNODE` is the capability to the whole space, before and after.

use sap_process::process_slot;
use sap_sys::abi::{object, rights};
use sap_sys::cnode::{SlotRef, WORD};
use sap_sys::sys::{Error, ipc_buffer};
use sap_sys::{tcb, untyped};

use super::slot;
use crate::account;
use crate::runtime::Memory;

/// log2 of how many numbers each CNode under the root has, used or not.
const NUMBER_BITS: usize = 14;
pub const NUMBERS_PER_NODE: usize = 1 << NUMBER_BITS;

/// log2 of the slots of the root, and of its size in bytes.
const ROOT_RADIX: usize = 6;
#[cfg(feature = "heap")]
pub const ROOT_SIZE_BITS: usize = ROOT_RADIX + SLOT_SIZE_BITS;

/// log2 of the size of a slot, in bytes.
const SLOT_SIZE_BITS: usize = 6;

/// How many CNodes with slots to hand out there can be. The last place is the
/// heap's (`crate::heap`).
pub const NODES: usize = (1 << ROOT_RADIX) - 1;
#[cfg(feature = "heap")]
pub const HEAP_NODE: usize = NODES;

/// log2 of the slots of the largest CNode added.
pub const MAX_RADIX: usize = 12;

/// The bits of an address that lead to a place in the root.
const ROOT_DEPTH: usize = WORD - NUMBER_BITS;

/// What `cnode_copy::DATA` is for a guard of `bits` zero bits.
const fn zero_guard(bits: usize) -> u64 {
    bits as u64
}

/// Put a root above the program's CNode of 2^`radix` slots, made from the
/// memory at `untyped`, using two empty slots, `spare`. Only the calling thread
/// sees the new space, so it must be the program's only one; threads it starts
/// later get it with `process_slot::CNODE`.
pub fn split(untyped: usize, radix: usize, spare: [usize; 2]) -> Result<(), Error> {
    assert!(radix <= NUMBER_BITS, "slots: too large a CNode");
    let [made, root] = spare;
    untyped::retype(untyped, object::CNODE, ROOT_RADIX, slot(made), 1)?;

    // The CNode there is, at place 0 of the new root.
    let first = SlotRef {
        root: made,
        index: 0,
        depth: ROOT_RADIX,
    };
    let guard = zero_guard(NUMBER_BITS - radix);
    first.mint_from(slot(process_slot::CNODE), rights::ALL, guard)?;

    // Numbers are addresses through the root, too.
    let guard = zero_guard(WORD - NUMBER_BITS - ROOT_RADIX);
    slot(root).mint_from(slot(made), rights::ALL, guard)?;
    let address = core::ptr::from_mut(ipc_buffer()).addr();
    let buffer = Some((process_slot::IPC_BUFFER, address));
    tcb::configure(process_slot::TCB, root, process_slot::VSPACE, buffer)?;

    // The space's capability takes the place of the CNode's, which the root
    // holds now. In between, `process_slot::CNODE` is empty and the new
    // capability names the slots.
    let through = |number: usize| SlotRef::new(root, number);
    through(made).delete()?;
    through(process_slot::CNODE).delete()?;
    through(process_slot::CNODE).move_from(through(root))
}

/// The slot of the root at `place`.
fn root_slot(place: usize) -> SlotRef {
    SlotRef {
        root: process_slot::CNODE,
        index: place,
        depth: ROOT_DEPTH,
    }
}

/// Put the CNode of 2^`radix` slots whose capability is in slot `cnode` under
/// the root, at `place`, which must be free: its slots then have numbers.
pub fn mount(place: usize, cnode: usize, radix: usize) -> Result<(), Error> {
    let guard = zero_guard(NUMBER_BITS - radix);
    root_slot(place).mint_from(slot(cnode), rights::ALL, guard)
}

/// Take the CNode at `place` from under the root. It keeps what is in it, as
/// long as there is another capability to it.
#[cfg(feature = "heap")]
pub fn unmount(place: usize) -> Result<(), Error> {
    root_slot(place).delete()
}

/// A CNode the runtime made.
#[derive(Clone, Copy)]
pub struct CNode {
    /// The slot of its capability.
    pub capability: usize,
    /// The chunk of the program's account it is made from, if it is.
    chunk: Option<u64>,
}

impl CNode {
    /// Make one of 2^`radix` slots from `memory`, with its capability in slot
    /// `capability`. `scratch` is an empty slot, and is again afterwards.
    pub fn make(
        memory: Memory,
        radix: usize,
        capability: usize,
        scratch: usize,
    ) -> Result<CNode, Error> {
        let make = |from| untyped::retype(from, object::CNODE, radix, slot(capability), 1);
        let account = match memory {
            Memory::Untyped(region) => {
                make(region)?;
                let chunk = None;
                return Ok(CNode { capability, chunk });
            }
            Memory::Account(account) => account,
        };

        // A chunk of just its size. The manager still has the capability this
        // one is a copy of, so what is made from it stays when it is deleted.
        let bits = (radix + SLOT_SIZE_BITS) as u8;
        let chunk = account::allocate(account, bits, slot(scratch));
        let chunk = chunk.map_err(|_| Error(sap_sys::abi::error::NOT_ENOUGH_MEMORY))?;
        let made = make(scratch);
        let _ = slot(scratch).delete();
        if let Err(error) = made {
            let _ = account::release(account, chunk.id);
            return Err(error);
        }
        let chunk = Some(chunk.id);
        Ok(CNode { capability, chunk })
    }

    /// Whether its memory can be given back: an untyped region's can't, but all
    /// at once.
    pub fn is_returnable(&self) -> bool {
        self.chunk.is_some()
    }

    /// Give its memory back to `memory`, which it came from. That deletes it,
    /// what is in it, and every capability to it, the one under the root too.
    pub fn destroy(&self, memory: Memory) {
        if let (Memory::Account(account), Some(chunk)) = (memory, self.chunk) {
            let _ = account::release(account, chunk);
        } else {
            let _ = slot(self.capability).delete();
        }
    }
}
