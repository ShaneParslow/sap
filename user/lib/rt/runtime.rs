//! Starting the runtime: what a program lets it use on its behalf.

use core::ops::Range;

use sap_process::{Startup, process_slot};
use sap_sys::abi::object;
use sap_sys::untyped;

use crate::account;
#[cfg(feature = "heap")]
use crate::addresses;
#[cfg(feature = "heap")]
use crate::heap;
use crate::slots::{self, slot};

/// Where the runtime's memory comes from.
#[derive(Clone, Copy)]
pub enum Memory {
    /// One untyped region for the runtime's own objects and the heap,
    /// which stop growing when it is used up. Revoking it destroys them.
    Untyped(usize),
    /// A memory account (`interfaces/system/memory.capnp`): the runtime takes
    /// chunks of it as the heap grows.
    Account(usize),
}

/// The log2 of the first chunk the runtime takes from an account, for its own
/// objects and the heap's first growth.
const FIRST_CHUNK_BITS: u8 = 16;

/// What the runtime may use on the program's behalf.
pub struct Resources {
    /// log2 of the slots of the program's CNode, `process_slot::CNODE`, and the
    /// free slots of it for the slot allocator: nothing else may use them.
    pub cnode_radix: usize,
    pub slots: Range<usize>,
    /// Where the runtime's own objects, more slots and the heap come from.
    pub memory: Memory,
    /// Addresses that nothing uses, in whole pages: the heap grows into them, and the
    /// rest is handed out (`crate::addresses`).
    pub addresses: Range<usize>,
}

impl Resources {
    /// Those of a process whose parent gave it `startup`: its memory account, and all the
    /// slots and addresses that are free.
    pub fn of(startup: &Startup) -> Self {
        Resources {
            cnode_radix: startup.cnode_radix,
            slots: startup.free.start..startup.free.end,
            memory: Memory::Account(process_slot::ACCOUNT),
            addresses: startup.addresses.start..startup.addresses.end,
        }
    }
}

/// Start the slot allocator and, with the `heap` feature, the heap. Call
/// once, before using either and before starting a thread: it changes the
/// capability space of the calling one (`slots::space`).
///
/// TODO: start the runtime in the entry code, from the startup record,
/// before `sap_main` (M7). Today each program calls this itself: the root
/// task from its boot information, `check` from its startup record.
pub fn start(resources: Resources) {
    let memory = resources.memory;
    let mut free = resources.slots;

    // The untyped memory its objects come from: the region, or a first chunk of
    // the account, in the first free slot.
    let untyped = match memory {
        Memory::Untyped(untyped) => untyped,
        Memory::Account(account) => {
            let chunk = free.next().expect("runtime: no free slots");
            account::allocate(account, FIRST_CHUNK_BITS, slot(chunk))
                .expect("runtime: a first chunk of the account");
            chunk
        }
    };

    // A notification for each lock, from the next free slots: the slots', the heap's and
    // the addresses'.
    const LOCKS: usize = 3;
    let locks = free.start;
    untyped::retype(untyped, object::NOTIFICATION, 0, slot(locks), LOCKS)
        .expect("runtime: notifications");
    free.start += LOCKS;

    let spare = [free.start, free.start + 1];
    slots::space::split(untyped, resources.cnode_radix, spare).expect("runtime: a larger space");
    slots::init(free, memory, locks);

    #[cfg(feature = "heap")]
    {
        const PAGE: usize = 4096;
        const FIRST_CHUNK: usize = 1 << FIRST_CHUNK_BITS;
        // The notifications took the start of the first page, and the root of
        // the space, a page large, the next.
        const _: () = assert!(1 << slots::space::ROOT_SIZE_BITS == PAGE);
        let left = match memory {
            Memory::Untyped(_) => None,
            Memory::Account(_) => Some(FIRST_CHUNK / PAGE - 2),
        };
        heap::init(memory, untyped, left, resources.addresses, locks + 1);
        addresses::init(locks + 2);
    }
}
