//! Capabilities: what a slot in a capability table holds. A capability names
//! a kernel object and carries what its holder may do with it.
//!
//! Representation and rules follow seL4. Each variant records the object's
//! address and the per-capability state that seL4 keeps in its capability
//! bits (an untyped region's waterline, a frame's mapping). Those that address
//! spaces are made with (page tables, frames) are in `Cap::Vspace`.
//!
//! An all-zero `Cap` is `Cap::Null`, so zeroed memory is a table of empty
//! slots.

use sap_abi::args::cnode_copy::GUARD_SIZE_BITS;
use sap_abi::{error, object, rights};

use crate::arch;
use crate::endpoint::{ENDPOINT_BITS, REPLY_BITS};
use crate::notification::NOTIFICATION_BITS;
use crate::slots::SLOT_BITS;
use crate::thread::TCB_BITS;
use crate::timer::TIMER_BITS;
use crate::vspace::VspaceCap;

// `repr(u8)` gives a defined layout with the tag first and tag 0 = Null;
// small fields come first in each variant so they pack after the tag.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cap {
    Null = 0,

    /// Untyped memory at physical `base`, `1 << size_bits` bytes. Objects
    /// are retyped from it above its `waterline`, an offset into the region
    /// that only rises until the region resets (untyped.rs); below it are
    /// objects, live or dead, and above it zeroed memory.
    Untyped {
        size_bits: u8,
        device: bool,
        base: usize,
        waterline: usize,
    },

    /// A table of `1 << radix` slots at kernel address `ptr`. Resolving an
    /// address through it first matches `guard_bits` bits against `guard`.
    /// `rights` (abi `rights` bits) say whether it may be used in every way
    /// (`is_space`) or only to put capabilities into empty slots (`may_put`).
    CNode {
        rights: u8,
        radix: u8,
        guard_bits: u8,
        ptr: usize,
        guard: usize,
    },

    /// A thread control block at kernel address `ptr`.
    Thread {
        ptr: usize,
    },

    /// A notification at kernel address `ptr`. Signalling through this
    /// capability ORs `badge` into the notification's word; `rights` (abi
    /// `rights` bits) say whether it may signal (WRITE) and wait (READ).
    Notification {
        rights: u8,
        ptr: usize,
        badge: u64,
    },

    /// An endpoint at kernel address `ptr`. Messages sent through this
    /// capability carry `badge` to the receiver; `rights` say whether it may
    /// send (WRITE), receive (READ) and send capabilities (GRANT).
    Endpoint {
        rights: u8,
        ptr: usize,
        badge: u64,
    },

    /// A reply object at kernel address `ptr`, which a receiver lends to
    /// RECV so it can answer a CALL.
    Reply {
        ptr: usize,
    },

    /// A timer at kernel address `ptr` (`crate::timer`).
    Timer {
        ptr: usize,
    },

    /// The right to make the handler capabilities of the machine's interrupt
    /// lines (`crate::interrupt`).
    InterruptControl,

    /// The use of interrupt line `line`: choosing the notification its
    /// interrupts signal, and acknowledging them.
    InterruptHandler {
        line: usize,
    },

    /// A page table, a frame or the pool of address-space identifiers
    /// (`crate::vspace`).
    Vspace(VspaceCap),

    /// What the last capability to a container (a CNode, or a thread's own
    /// slots) becomes while the container is emptied (`cspace::delete`):
    /// the CNode of radix `radix` or the thread at kernel address `ptr`,
    /// with `remaining` slots not yet done. A *top* zombie heads a deletion,
    /// in the slot being deleted; a *member* is one the deletion found, in
    /// its own slot 0. `next` and `prev` (slot addresses) link a deletion's
    /// zombies in a circle. Only delete and revoke accept one.
    Zombie {
        top: bool,
        thread: bool,
        radix: u8,
        ptr: usize,
        remaining: usize,
        next: usize,
        prev: usize,
    },

    /// What the last capability to an endpoint, or to a notification if
    /// `notification`, at kernel address `ptr` becomes while the threads
    /// waiting on it are woken, one per step (`cspace::delete`). Nothing
    /// can wait on it again, so the waking ends. Only delete and revoke
    /// accept one.
    Closing {
        notification: bool,
        ptr: usize,
    },
}

const _: () = assert!(core::mem::size_of::<Cap>() <= 40);

impl Cap {
    pub fn is_null(&self) -> bool {
        matches!(self, Cap::Null)
    }

    /// Whether this is the last capability to an object being finalised in
    /// steps, a zombie or a closing capability, which only delete and
    /// revoke may touch.
    pub fn is_finalising(&self) -> bool {
        matches!(self, Cap::Zombie { .. } | Cap::Closing { .. })
    }

    /// For a zombie or a closing capability, a capability to the object it
    /// stands for; otherwise the capability itself.
    pub fn named(&self) -> Cap {
        match *self {
            Cap::Zombie {
                thread: true, ptr, ..
            } => Cap::Thread { ptr },

            Cap::Zombie { radix, ptr, .. } => Cap::CNode {
                rights: 0,
                radix,
                guard_bits: 0,
                ptr,
                guard: 0,
            },

            Cap::Closing {
                notification: true,
                ptr,
            } => Cap::Notification {
                rights: 0,
                ptr,
                badge: 0,
            },

            Cap::Closing { ptr, .. } => Cap::Endpoint {
                rights: 0,
                ptr,
                badge: 0,
            },

            other => other,
        }
    }

    /// Whether this is a CNode capability that may be used in every way:
    /// addresses resolve through it, and its slots can be read and emptied.
    pub fn is_space(&self) -> bool {
        let all = rights::READ | rights::WRITE;
        matches!(*self, Cap::CNode { rights, .. } if rights as usize & all == all)
    }

    /// Whether this is a CNode capability that may put capabilities into the
    /// CNode's empty slots.
    pub fn may_put(&self) -> bool {
        matches!(*self, Cap::CNode { rights, .. } if rights as usize & rights::WRITE != 0)
    }

    /// The physical memory the object occupies, if it has a fixed extent:
    /// `(base, size_bits)`.
    pub fn extent(&self) -> Option<(usize, u8)> {
        let (ptr, bits) = match *self {
            Cap::Untyped {
                base, size_bits, ..
            } => return Some((base, size_bits)),
            Cap::Vspace(a) => return a.extent(),
            Cap::Zombie { .. } | Cap::Closing { .. } => return self.named().extent(),
            Cap::Null | Cap::InterruptControl | Cap::InterruptHandler { .. } => return None,

            Cap::CNode { ptr, radix, .. } => (ptr, radix as usize + SLOT_BITS),
            Cap::Thread { ptr } => (ptr, TCB_BITS),
            Cap::Notification { ptr, .. } => (ptr, NOTIFICATION_BITS),
            Cap::Endpoint { ptr, .. } => (ptr, ENDPOINT_BITS),
            Cap::Reply { ptr } => (ptr, REPLY_BITS),
            Cap::Timer { ptr } => (ptr, TIMER_BITS),
        };
        Some((arch::virt_to_phys(ptr), bits as u8))
    }

    /// Whether `b` names the same object as `self` or, for untyped memory,
    /// an object inside it, or for interrupt control, a line's handler.
    /// Decides parenthood in the derivation tree.
    pub fn same_region_as(&self, b: &Cap) -> bool {
        if matches!(self, Cap::Untyped { .. }) {
            let (Some((base, bits)), Some((b_base, b_bits))) = (self.extent(), b.extent()) else {
                return false;
            };
            // Last bytes, so a region at the top of memory doesn't overflow.
            let last = base + (1usize << bits) - 1;
            let b_last = b_base + (1usize << b_bits) - 1;
            return base <= b_base && b_last <= last;
        }

        match (*self, *b) {
            // The same table: the same address and size.
            (Cap::CNode { .. }, Cap::CNode { .. }) => self.extent() == b.extent(),
            (Cap::Thread { ptr }, Cap::Thread { ptr: p }) => ptr == p,
            (Cap::Notification { ptr, .. }, Cap::Notification { ptr: p, .. }) => ptr == p,
            (Cap::Endpoint { ptr, .. }, Cap::Endpoint { ptr: p, .. }) => ptr == p,
            (Cap::Reply { ptr }, Cap::Reply { ptr: p }) => ptr == p,
            (Cap::Timer { ptr }, Cap::Timer { ptr: p }) => ptr == p,
            (Cap::InterruptControl, Cap::InterruptControl | Cap::InterruptHandler { .. }) => true,
            (Cap::InterruptHandler { line }, Cap::InterruptHandler { line: l }) => line == l,
            (Cap::Vspace(a), Cap::Vspace(b)) => a.same_region_as(&b),
            _ => false,
        }
    }

    /// Whether `b` names exactly the same object as `self`. Two untyped
    /// capabilities never do: each is its own allocator.
    pub fn same_object_as(&self, b: &Cap) -> bool {
        match (*self, *b) {
            (Cap::Untyped { .. }, _) => false,
            (Cap::InterruptControl, _) => matches!(b, Cap::InterruptControl),
            (Cap::Vspace(a), Cap::Vspace(b)) => a.same_object_as(&b),
            _ => self.same_region_as(b),
        }
    }

    /// Whether a copy derived from `src` becomes a parent of later copies
    /// (seL4's `isCapRevocable`): copies of untyped memory and of interrupt
    /// control do, so revoking one copy deletes what was made through it; so
    /// does a copy given a new badge, so revoking it cuts off exactly the
    /// holders of that badge.
    pub fn is_revocable_copy(&self, src: &Cap) -> bool {
        match self {
            Cap::Untyped { .. } | Cap::InterruptControl => true,
            _ => self.badge().is_some() && self.badge() != src.badge(),
        }
    }

    /// The badge of a notification or endpoint capability.
    pub fn badge(&self) -> Option<u64> {
        match *self {
            Cap::Notification { badge, .. } | Cap::Endpoint { badge, .. } => Some(badge),
            _ => None,
        }
    }

    /// The object type (`sap_abi::object`) this capability names.
    pub fn object_type(&self) -> Option<usize> {
        Some(match *self {
            // An object being finalised is not one anyone may use.
            Cap::Null | Cap::Zombie { .. } | Cap::Closing { .. } => return None,

            Cap::Untyped { .. } => object::UNTYPED,
            Cap::CNode { .. } => object::CNODE,
            Cap::Thread { .. } => object::TCB,
            Cap::Notification { .. } => object::NOTIFICATION,
            Cap::Endpoint { .. } => object::ENDPOINT,
            Cap::Reply { .. } => object::REPLY,
            Cap::Timer { .. } => object::TIMER,
            Cap::InterruptControl => object::INTERRUPT_CONTROL,
            Cap::InterruptHandler { .. } => object::INTERRUPT_HANDLER,
            Cap::Vspace(a) => a.object_type(),
        })
    }

    /// The capability with its rights reduced to `rights` (abi `rights`
    /// bits). Only CNodes, frames, notifications and endpoints carry rights.
    pub fn masked(&self, rights: usize) -> Cap {
        let mask = rights as u8;
        match *self {
            Cap::Vspace(a) => Cap::Vspace(a.masked(rights)),

            Cap::CNode {
                rights,
                radix,
                guard_bits,
                ptr,
                guard,
            } => Cap::CNode {
                rights: rights & mask,
                radix,
                guard_bits,
                ptr,
                guard,
            },

            Cap::Notification { rights, ptr, badge } => Cap::Notification {
                rights: rights & mask,
                ptr,
                badge,
            },

            Cap::Endpoint { rights, ptr, badge } => Cap::Endpoint {
                rights: rights & mask,
                ptr,
                badge,
            },

            other => other,
        }
    }

    /// The capability as CNODE_MINT makes it from `data`
    /// (`sap_abi::args::cnode_copy::DATA`): a CNode capability with a new
    /// guard, or an unbadged notification or endpoint capability with
    /// `data` as its badge. A badge, once set, can't be changed.
    pub fn minted(&self, data: u64) -> Result<Cap, usize> {
        match *self {
            Cap::CNode {
                rights, ptr, radix, ..
            } => {
                let data = usize::try_from(data).map_err(|_| error::RANGE_ERROR)?;
                let guard_bits = (data & mask(GUARD_SIZE_BITS)) as u8;
                if radix as usize + guard_bits as usize > usize::BITS as usize {
                    return Err(error::RANGE_ERROR);
                }
                Ok(Cap::CNode {
                    rights,
                    ptr,
                    radix,
                    guard_bits,
                    guard: data >> GUARD_SIZE_BITS,
                })
            }

            Cap::Notification { badge: 0, .. } | Cap::Endpoint { badge: 0, .. } => {
                Ok(self.with_badge(data))
            }

            Cap::Notification { .. } | Cap::Endpoint { .. } => Err(error::ILLEGAL_OPERATION),

            other => Ok(other),
        }
    }

    /// A notification or endpoint capability with `badge` instead of its
    /// own; any other capability unchanged.
    pub fn with_badge(&self, badge: u64) -> Cap {
        match *self {
            Cap::Notification { rights, ptr, .. } => Cap::Notification { rights, ptr, badge },
            Cap::Endpoint { rights, ptr, .. } => Cap::Endpoint { rights, ptr, badge },
            other => other,
        }
    }
}

/// The low `bits` bits set.
const fn mask(bits: usize) -> usize {
    (1 << bits) - 1
}
