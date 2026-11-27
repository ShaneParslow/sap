//! How long the longest kernel calls a program can make take: retyping a
//! large CNode, deleting it (every slot is looked at), resetting the region
//! it was in (the kernel zeroes what it used), deleting a CNode full of
//! capabilities, and revoking untyped memory with thousands of children.
//! The kernel runs with interrupts off, so each would be a stretch in which
//! nothing else runs, but for the preemption points each one stops at.
//!
//! The times are only reported. `preemption` checks that a long revoke
//! lets a thread of equal priority run partway through; deletion.rs does
//! the same for deletes. A reset can't outlast a time slice in QEMU's
//! 128 MiB (zeroing is about 4 GB/s there), so its preemption points are
//! exercised only under the audit, which also stops without an interrupt.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_rt::abi::{BootInfo, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{println, sys, tcb};

use crate::support::{AUDIT, TCB, make, ok, slot, spawn_with, try_retype, untyped_at_least};

/// The largest CNode made here, in radix bits, and the untyped region it
/// is made from (64-byte slots).
const BIG_RADIX: usize = if AUDIT { 10 } else { 18 };
const BIG_BITS: usize = BIG_RADIX + 6;

/// A CNode filled with copies of one capability.
const FULL_RADIX: usize = if AUDIT { 8 } else { 12 };

/// Children made for the revoke: calls of 256 frames each.
const FRAME_CALLS: usize = if AUDIT { 1 } else { 8 };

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

    // A large CNode: making it, looking at every slot to delete it, then
    // zeroing the memory it used when the region is next retyped from.
    let made = timed(info, || {
        ok(
            "big CNode",
            try_retype(region, object::CNODE, BIG_RADIX, big, 1),
        );
    });
    let deleted = timed(info, || ok("delete it", slot(big).delete()));
    ok("revoke the region", slot(region).revoke());
    let reset = timed(info, || make(region, object::ENDPOINT, ep));
    ok("delete the endpoint", slot(ep).delete());

    let slots = 1usize << BIG_RADIX;
    let kib = (slots * 64) >> 10;
    println!("latency: retype a {slots}-slot CNode ({kib} KiB): {made} us");
    println!("latency: delete it, empty: {deleted} us");
    println!("latency: reset its region, zeroing {kib} KiB, and retype: {reset} us");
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

    // Untyped memory with thousands of children (as many frames as fit,
    // under the audit).
    let per_call = 256.min(1 << (BIG_BITS + 1 - 12));
    for call in 0..FRAME_CALLS {
        let dest = frames + call * per_call;
        let made = try_retype(region, object::FRAME_4K, 0, dest, per_call);
        ok("frames", made);
    }
    let revoked = timed(info, || ok("revoke the frames", slot(region).revoke()));
    let children = FRAME_CALLS * per_call;
    println!("latency: revoke untyped memory with {children} children: {revoked} us");

    ok("delete the region", slot(region).delete());
    ok("revoke the parent", slot(parent).revoke());
}

/// Children of the untyped memory `preemption` revokes: more than a time
/// slice's worth of deleting, or under the audit as many as its ledger
/// holds room for (there the kernel stops at preemption points without an
/// interrupt too, so the restarts are exercised anyway).
const MANY_RADIX: usize = if AUDIT { 10 } else { 18 };

/// Counted by `spinner` whenever it runs.
static SPINS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn spinner(_: usize, _: usize, _: usize) -> ! {
    loop {
        SPINS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Revoke untyped memory with 2^18 children (about 85 ms on QEMU, longer
/// than a 50 ms time slice) while a thread of the same priority spins: the
/// revoke must stop for the timer partway through and let it run, then
/// finish when it is resumed. Under the audit, only that it finishes.
pub fn preemption(info: &BootInfo) {
    let parent = untyped_at_least(info, 25);
    let base = info.empty.start + 960;
    let tables = base;
    let objects = base + 1;
    let table = base + 2;
    let spinner_memory = base + 3;
    let spinner_slots = base + 4;

    // The children's slots come from one region, the children from
    // another, so revoking the second deletes them one by one.
    let carve = try_retype(parent, object::UNTYPED, BIG_BITS, tables, 1);
    ok("carve the table's region", carve);
    let carve = try_retype(parent, object::UNTYPED, BIG_BITS - 2, objects, 1);
    ok("carve the objects' region", carve);
    let carve = try_retype(parent, object::UNTYPED, 16, spinner_memory, 1);
    ok("carve the spinner's region", carve);
    ok(
        "the children's table",
        try_retype(tables, object::CNODE, MANY_RADIX, table, 1),
    );

    let table_root = SlotRef {
        root: table,
        index: 0,
        depth: 0,
    };
    let children = 1usize << MANY_RADIX;
    for first in (0..children).step_by(256) {
        let made = sap_rt::untyped::retype(objects, object::ENDPOINT, 0, table_root, first, 256);
        ok("children", made);
    }

    // The spinner has this thread's priority, so it runs only when this
    // thread's slice ends.
    let va = 0x18_0000_0000;
    let thread = spawn_with(spinner_memory, spinner_slots, va, spinner, [0; 3], false);
    ok("spinner priority", tcb::set_priority(thread, TCB, 255));
    ok("start the spinner", tcb::resume(thread));
    sys::yield_now();

    let before = SPINS.load(Ordering::Relaxed);
    let revoked = timed(info, || ok("revoke the children", slot(objects).revoke()));
    let during = SPINS.load(Ordering::Relaxed) - before;
    println!("latency: revoke {children} children: {revoked} us, the spinner ran {during} times");
    assert!(
        during > 0 || AUDIT,
        "a {revoked} us revoke ran without letting a thread of equal priority run"
    );

    ok("stop the spinner", tcb::suspend(thread));
    ok("revoke the parent", slot(parent).revoke());
}
