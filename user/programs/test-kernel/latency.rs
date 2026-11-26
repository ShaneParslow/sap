//! How long the longest kernel calls a program can make take. The kernel
//! runs with interrupts off, so each is a stretch in which nothing else
//! runs and no interrupt is taken: retyping a large CNode (the kernel zeroes
//! it), deleting it (every slot is looked at), deleting a CNode full of
//! capabilities, and revoking untyped memory with thousands of children.
//!
//! This only reports, so the cost is known before preemption points bound
//! it. TODO: once the kernel has preemption points (I3), check that a
//! thread of equal priority runs during each of these calls.

use sap_rt::abi::{BootInfo, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{println, sys};

use crate::support::{make, ok, slot, try_retype, untyped_at_least};

/// The largest CNode made here, in radix bits, and the untyped region it
/// is made from (64-byte slots).
const BIG_RADIX: usize = 18;
const BIG_BITS: usize = BIG_RADIX + 6;

/// A CNode filled with copies of one capability.
const FULL_RADIX: usize = 12;

/// Children made for the revoke: calls of 256 frames each.
const FRAME_CALLS: usize = 8;

/// Time `call`, in microseconds.
fn timed(info: &BootInfo, call: impl FnOnce()) -> u64 {
    let start = sys::time();
    call();
    let ticks = sys::time() - start;
    ticks * 1_000_000 / info.timer_hz
}

pub fn calls(info: &BootInfo) {
    let parent = untyped_at_least(info, (BIG_BITS + 1) as u8);
    let base = info.empty.start + 960;
    let region = base;
    let big = base + 1;
    let full = base + 2;
    let ep = base + 3;
    let frames = base + 4;

    let carve = try_retype(parent, object::UNTYPED, BIG_BITS + 1, region, 1);
    ok("carve the region", carve);

    // A large CNode: zeroing it, then looking at every slot to delete it.
    let made = timed(info, || {
        ok(
            "big CNode",
            try_retype(region, object::CNODE, BIG_RADIX, big, 1),
        );
    });
    let deleted = timed(info, || ok("delete it", slot(big).delete()));
    let slots = 1usize << BIG_RADIX;
    let mib = (slots * 64) >> 20;
    println!("latency: retype a {slots}-slot CNode ({mib} MiB): {made} us");
    println!("latency: delete it, empty: {deleted} us");
    ok("revoke the region", slot(region).revoke());

    // A CNode full of capabilities, each deleted in turn.
    make(region, object::ENDPOINT, ep);
    ok(
        "full CNode",
        try_retype(region, object::CNODE, FULL_RADIX, full, 1),
    );
    for index in 0..1usize << FULL_RADIX {
        let inside = SlotRef {
            root: full,
            index,
            depth: FULL_RADIX,
        };
        ok("fill it", inside.copy_from(slot(ep), rights::ALL));
    }
    let deleted = timed(info, || ok("delete it", slot(full).delete()));
    let caps = 1usize << FULL_RADIX;
    println!("latency: delete a CNode holding {caps} capabilities: {deleted} us");
    ok("revoke the region", slot(region).revoke());

    // Untyped memory with thousands of children.
    for call in 0..FRAME_CALLS {
        let dest = frames + call * 256;
        ok("frames", try_retype(region, object::FRAME_4K, 0, dest, 256));
    }
    let revoked = timed(info, || ok("revoke the frames", slot(region).revoke()));
    let children = FRAME_CALLS * 256;
    println!("latency: revoke untyped memory with {children} children: {revoked} us");

    ok("delete the region", slot(region).delete());
    ok("revoke the parent", slot(parent).revoke());
}
