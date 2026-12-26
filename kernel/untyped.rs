//! Retyping untyped memory into kernel objects, as seL4 does. This is the
//! only way kernel objects come into existence after boot, so every object's
//! memory is accounted to whoever held the untyped capability.
//!
//! An untyped capability is a bump allocator: the capability itself records
//! a waterline (`Cap::Untyped::waterline`, seL4's `freeIndex`), the offset
//! below which the region has been handed out. Each object is placed at the
//! next address above the waterline aligned to its own size, and the
//! waterline moves past it. There is no free list: memory below the
//! waterline is never reused while anything retyped from the region still
//! exists.
//!
//! Memory above the waterline is always zero, so new objects need no
//! zeroing. Once everything retyped from a region is gone (it has no
//! children), the next retype *resets* it: the memory below the waterline,
//! which old objects may have written, is zeroed from the top down, a chunk
//! at a time, the waterline following it down, with a preemption point
//! after each chunk. Zeroing a large region takes as long as it is big, so
//! the reset stops for interrupts and goes on when the call is restarted,
//! on the time of whoever retypes: the memory is theirs. Device memory is
//! never zeroed; its reset only lowers the waterline.

use sap_abi::{error, object, rights};

use crate::arch;
use crate::cap::Cap;
use crate::cspace::{self, Place};
use crate::endpoint::{ENDPOINT_BITS, REPLY_BITS};
use crate::notification::NOTIFICATION_BITS;
use crate::paging::MAX_UNTYPED_BITS;
use crate::preempt::{self, Preempted};
use crate::slots::{self, SLOT_BITS, Slot};
use crate::thread::{TCB_BITS, Tcb};
use crate::timer::TIMER_BITS;
use crate::vspace;

/// log2 of the smallest untyped region: the smallest object, an endpoint.
/// Anything smaller could hold nothing.
const MIN_UNTYPED_BITS: usize = ENDPOINT_BITS;
const _: () = assert!(NOTIFICATION_BITS >= MIN_UNTYPED_BITS && REPLY_BITS >= MIN_UNTYPED_BITS);
const _: () = assert!(TCB_BITS >= MIN_UNTYPED_BITS && SLOT_BITS >= MIN_UNTYPED_BITS);
const _: () = assert!(TIMER_BITS >= MIN_UNTYPED_BITS);

/// The largest CNode, in bits of slots (seL4 allows up to the word size; 26
/// bits is a 4 GiB table).
const MAX_CNODE_RADIX: usize = 26;

/// How much a reset zeroes between preemption points: one page, about a
/// microsecond on QEMU.
const RESET_CHUNK_BITS: usize = 12;

/// What the caller asked for.
pub struct Request {
    pub object_type: usize,
    pub size_bits: usize,
    /// The first of the slots that receive the new capabilities; the rest
    /// follow it in the same CNode.
    pub dest: Place,
    pub count: usize,
}

/// log2 of the size of one object of `object_type` with `size_bits`.
fn object_bits(object_type: usize, size_bits: usize) -> Result<usize, usize> {
    match object_type {
        object::UNTYPED => {
            let sizes = MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS;
            if !sizes.contains(&size_bits) {
                return Err(error::RANGE_ERROR);
            }
            Ok(size_bits)
        }

        object::CNODE => {
            if !(1..=MAX_CNODE_RADIX).contains(&size_bits) {
                return Err(error::RANGE_ERROR);
            }
            Ok(size_bits + SLOT_BITS)
        }

        object::TCB => Ok(TCB_BITS),
        object::NOTIFICATION => Ok(NOTIFICATION_BITS),
        object::ENDPOINT => Ok(ENDPOINT_BITS),
        object::REPLY => Ok(REPLY_BITS),
        object::TIMER => Ok(TIMER_BITS),
        other => vspace::object_bits(other).ok_or(error::INVALID_ARGUMENT),
    }
}

/// Retype part of the untyped memory capability in `slot` per `request`.
/// Returns an error code without changing anything if the request can't be
/// met, or `Preempted` if the region's reset stopped partway (the call is
/// restarted, and goes on with it).
///
/// # Safety
/// `slot` must be a live slot (in a live CNode or thread) holding an untyped
/// capability, and `request.dest` must be in a live CNode, as every place
/// found by a lookup is.
pub unsafe fn retype(slot: *mut Slot, request: &Request) -> Result<(), usize> {
    // SAFETY: slot is live (caller's guarantee); this copies its capability
    // out, keeping no reference.
    let region = unsafe { slots::cap_in(slot) };
    let Cap::Untyped {
        size_bits: region_bits,
        device,
        base,
        waterline,
    } = region
    else {
        return Err(error::INVALID_CAPABILITY);
    };

    let bits = object_bits(request.object_type, request.size_bits)?;
    let is_memory = request.object_type == object::UNTYPED;
    let describes_memory = is_memory || vspace::is_frame_type(request.object_type);
    if device && !describes_memory {
        // Device memory may hold registers; only untyped and frames can
        // describe it.
        return Err(error::INVALID_ARGUMENT);
    }
    if request.count == 0 || request.count > object::MAX_RETYPE_COUNT {
        return Err(error::RANGE_ERROR);
    }

    // Destination slots: a range of empty slots in a CNode.
    let Place { cnode, index } = request.dest;
    let Cap::CNode { ptr, radix, .. } = cnode else {
        return Err(error::INVALID_CAPABILITY);
    };
    if index + request.count > 1 << radix {
        return Err(error::RANGE_ERROR);
    }
    let dest_slot = |i: usize| cspace::slot_at(ptr, index + i);
    // SAFETY: the range was checked against the CNode's size, so each slot
    // is inside the live destination CNode (caller's guarantee); each read
    // copies a tag, keeping no reference.
    let occupied = (0..request.count).any(|i| unsafe { !slots::cap_in(dest_slot(i)).is_null() });
    if occupied {
        return Err(error::DELETE_FIRST);
    }

    // Placement: after the waterline, or from the start if everything
    // retyped from this region is gone, once the region is reset.
    // SAFETY: slot is live (caller's guarantee).
    let reset = unsafe { !slots::has_children(slot) };
    let start = if reset { 0 } else { waterline };
    let aligned = start.next_multiple_of(1 << bits);
    let end = aligned + (request.count << bits);
    if bits > region_bits as usize || end > 1 << region_bits {
        return Err(error::NOT_ENOUGH_MEMORY);
    }

    if reset {
        // SAFETY: slot is live and holds an untyped capability, which has no
        // children (just checked).
        unsafe { reset_region(slot) }?;
    }

    // Commit: advance the waterline, then create and record each object.
    // SAFETY: slot is live and still holds the untyped capability: nothing
    // since the lookup could have removed it.
    unsafe { set_waterline(slot, end) };
    for i in 0..request.count {
        let pa = base + aligned + (i << bits);
        #[cfg(feature = "audit")]
        if !device {
            check_zero(pa, bits);
        }

        let cap = create(request.object_type, request.size_bits, pa, device);
        #[cfg(feature = "audit")]
        crate::audit::ledger::created(&cap);
        // SAFETY: the parent slot is live; the destination slot is inside the
        // live destination CNode and empty (checked above, and nothing since
        // has filled it: the reset touches only the region's memory, which
        // the CNode isn't in, since then it would be a child).
        unsafe { slots::insert_original(cap, Some(slot), dest_slot(i)) };
    }
    Ok(())
}

/// Reset the untyped region in `slot`: zero the memory below its waterline
/// from the top down, a chunk at a time, lowering the waterline after each
/// chunk, until it is at the bottom. Stops at a preemption point after any
/// chunk but the last; the waterline is its progress, so a restarted call
/// goes on from there.
///
/// # Safety
/// `slot` must be a live slot holding an untyped capability with no
/// children: then no capability names anything made from the region, so no
/// live object is in it (the audit checks that every live object in a
/// region is among its descendants).
unsafe fn reset_region(slot: *mut Slot) -> Result<(), Preempted> {
    // SAFETY: slot is live (caller's guarantee); this copies its capability
    // out.
    let region = unsafe { slots::cap_in(slot) };
    let Cap::Untyped {
        device,
        base,
        waterline,
        ..
    } = region
    else {
        unreachable!("reset of a capability that isn't untyped memory");
    };

    // Device memory may be registers: it is never zeroed.
    let chunk = 1usize << RESET_CHUNK_BITS;
    let mut waterline = if device { 0 } else { waterline };
    while waterline > 0 {
        let bottom = (waterline - 1) & !(chunk - 1);
        let at = arch::phys_to_virt(base + bottom) as *mut u8;
        // SAFETY: `bottom..waterline` is inside the region, which the direct
        // map covers, and holds no live object (caller's guarantee), so no
        // reference or mapping reaches it.
        unsafe { core::ptr::write_bytes(at, 0, waterline - bottom) };

        waterline = bottom;
        // SAFETY: slot is live and holds the untyped capability (caller's
        // guarantee); zeroing the region didn't touch it, since the slot is
        // in a live object, which isn't in the region.
        unsafe { set_waterline(slot, waterline) };
        if waterline > 0 && preempt::wanted() {
            return Err(Preempted);
        }
    }
    // SAFETY: as for the waterline above.
    unsafe { set_waterline(slot, 0) };

    #[cfg(feature = "audit")]
    if let Some((base, bits)) = region.extent() {
        crate::audit::ledger::reclaimed(base, bits as usize);
    }
    Ok(())
}

/// Set the waterline of the untyped capability in `slot`.
///
/// # Safety
/// `slot` must be a live slot holding an untyped capability.
unsafe fn set_waterline(slot: *mut Slot, value: usize) {
    // SAFETY: slot is live (caller's guarantee).
    let mut region = unsafe { slots::cap_in(slot) };
    if let Cap::Untyped { waterline, .. } = &mut region {
        *waterline = value;
        // SAFETY: as above.
        unsafe { slots::set_cap(slot, region) };
    }
}

/// With the audit: check that the `2^bits` bytes at `pa` that a new object
/// takes are zero, as all memory above a waterline must be.
#[cfg(feature = "audit")]
fn check_zero(pa: usize, bits: usize) {
    let words = arch::phys_to_virt(pa) as *const usize;
    let count = (1usize << bits) / size_of::<usize>();
    for i in 0..count {
        // SAFETY: the object's memory is inside the region, which the direct
        // map covers; the object isn't made yet, so nothing else refers to
        // it.
        let word = unsafe { words.add(i).read() };
        assert!(word == 0, "audit: new object at {pa:#x} isn't zeroed");
    }
}

/// The capability for a new object at physical address `pa`, whose memory
/// is zero.
fn create(object_type: usize, size_bits: usize, pa: usize, device: bool) -> Cap {
    // Only for objects the kernel uses itself: device memory isn't in the direct map.
    let ptr = || arch::phys_to_virt(pa);
    match object_type {
        object::UNTYPED => Cap::Untyped {
            size_bits: size_bits as u8,
            device,
            base: pa,
            waterline: 0,
        },

        // SAFETY: the TCB's memory is zero, above the waterline it was
        // placed above, and nothing else refers to it yet.
        object::TCB => Cap::Thread {
            ptr: unsafe { Tcb::init(ptr()) } as usize,
        },

        object::CNODE => Cap::CNode {
            rights: rights::ALL as u8,
            radix: size_bits as u8,
            guard_bits: 0,
            ptr: ptr(),
            guard: 0,
        },

        object::NOTIFICATION => Cap::Notification {
            rights: rights::ALL as u8,
            ptr: ptr(),
            badge: 0,
        },

        object::ENDPOINT => Cap::Endpoint {
            rights: rights::ALL as u8,
            ptr: ptr(),
            badge: 0,
        },

        object::REPLY => Cap::Reply { ptr: ptr() },
        object::TIMER => Cap::Timer { ptr: ptr() },
        other => Cap::Vspace(vspace::create_object(other, pa, device)),
    }
}
