//! Capability spaces: CNode operations and retyping untyped memory.

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{error, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{notification, println, tcb, untyped};

use crate::support::{TCB, VSPACE, fails, make, ok, slot, try_retype, untyped_at_least};

/// Copy, move, delete and revoke capabilities, and check the errors for
/// misuse.
pub fn cnode_operations(info: &BootInfo) {
    let a = slot(info.empty.start);
    let b = slot(info.empty.start + 1);
    let c = slot(info.empty.start + 2);
    let tcb = slot(TCB);
    let untyped = slot(info.untyped.start);

    ok("copy tcb", a.copy_from(tcb, rights::ALL));
    let occupied = a.copy_from(tcb, rights::ALL);
    fails("copy into occupied slot", occupied, error::DELETE_FIRST);
    ok("copy the copy", b.copy_from(a, rights::ALL));
    ok("move", c.move_from(b));
    let emptied = b.copy_from(b, rights::ALL);
    fails("copy from emptied slot", emptied, error::FAILED_LOOKUP);
    ok("delete", c.delete());
    ok("delete", a.delete());
    ok("delete empty slot", a.delete());

    // A copy of untyped memory is its child: revoking the original deletes
    // it.
    ok("copy untyped", a.copy_from(untyped, rights::ALL));
    ok("copy untyped copy", b.copy_from(a, rights::ALL));
    ok("revoke untyped", untyped.revoke());
    let copy = c.copy_from(a, rights::ALL);
    fails("revoked copy is gone", copy, error::FAILED_LOOKUP);
    let grandchild = c.copy_from(b, rights::ALL);
    fails(
        "revoked grandchild is gone",
        grandchild,
        error::FAILED_LOOKUP,
    );

    // Addresses that don't resolve.
    let out_of_range = a.copy_from(slot(1 << info.cnode_radix), rights::ALL);
    fails("slot out of range", out_of_range, error::FAILED_LOOKUP);
    let wrong_depth = a.copy_from(SlotRef { depth: 8, ..tcb }, rights::ALL);
    fails("wrong depth", wrong_depth, error::FAILED_LOOKUP);

    println!("CNode copy, move, delete and revoke behave");
}

/// A CNode capability with only WRITE puts capabilities into the CNode's
/// empty slots, and does nothing else: what is in there can't be seen, used,
/// taken, replaced or removed through it.
pub fn put_only(info: &BootInfo) {
    const RADIX: usize = 2;
    let base = info.empty.start + 160;
    let parent = untyped_at_least(info, 16);
    let cnode = base;
    let put = base + 1;
    let ntfn = base + 2;
    let moved = base + 3;
    let taken = base + 4;
    let useless = base + 5;
    let again = base + 6;
    let thread = base + 7;
    let guarded = base + 8;
    let ep = base + 9;

    ok(
        "make the CNode",
        try_retype(parent, object::CNODE, RADIX, cnode, 1),
    );
    make(parent, object::NOTIFICATION, ntfn);
    make(parent, object::TCB, thread);
    make(parent, object::ENDPOINT, ep);
    let write = slot(put).copy_from(slot(cnode), rights::WRITE);
    ok("a put-only capability", write);
    let read = slot(useless).copy_from(slot(cnode), rights::READ);
    ok("a READ-only capability", read);

    let through = |root: usize, index: usize| SlotRef {
        root,
        index,
        depth: RADIX,
    };
    let inside = |index: usize| through(cnode, index);
    let into = |index: usize| through(put, index);

    // What it allows: copy, mint and move into empty slots, in range.
    ok("put a copy", into(0).copy_from(slot(ntfn), rights::ALL));
    let mint = into(1).mint_from(slot(ntfn), rights::WRITE, 4);
    ok("put a badged copy", mint);
    ok("copy", slot(moved).copy_from(slot(ntfn), rights::ALL));
    ok("put by moving", into(2).move_from(slot(moved)));
    fails("it moved", slot(moved).identify(), error::FAILED_LOOKUP);
    let occupied = into(0).copy_from(slot(ntfn), rights::ALL);
    fails("put into a full slot", occupied, error::DELETE_FIRST);
    let too_deep = SlotRef {
        depth: RADIX + 1,
        ..into(3)
    };
    let too_deep = too_deep.copy_from(slot(ntfn), rights::ALL);
    fails("put further in", too_deep, error::FAILED_LOOKUP);

    // What it doesn't.
    let refused = error::ILLEGAL_OPERATION;
    fails("see", into(0).identify().map(drop), refused);
    fails("read a badge", into(0).badge_on(ep).map(drop), refused);
    fails("remove", into(0).delete(), refused);
    fails("revoke", into(0).revoke(), refused);
    let take = slot(taken).move_from(into(0));
    fails("take out", take, error::FAILED_LOOKUP);
    let copy = slot(taken).copy_from(into(0), rights::ALL);
    fails("copy out", copy, error::FAILED_LOOKUP);
    let objects = untyped::retype(parent, object::NOTIFICATION, 0, into(3), 1);
    fails("retype into it", objects, error::FAILED_LOOKUP);
    for weak in [put, useless] {
        let configured = tcb::configure(thread, weak, VSPACE, None);
        fails("run a thread in it", configured, error::INVALID_CAPABILITY);
    }
    let nothing = through(useless, 3).copy_from(slot(ntfn), rights::ALL);
    fails("put with READ alone", nothing, refused);

    // Rights never come back, by copying or by a new guard.
    ok("copy it", slot(again).copy_from(slot(put), rights::ALL));
    fails("a copy", through(again, 0).delete(), refused);
    // All bits of an address that the slot's number doesn't take, zeros.
    let guard = u64::from(usize::BITS) - RADIX as u64;
    let guarding = slot(guarded).mint_from(slot(put), rights::ALL, guard);
    ok("guard it", guarding);
    let full_width = |index: usize| SlotRef {
        root: guarded,
        ..slot(index)
    };
    fails("a guarded copy", full_width(0).delete(), refused);
    let put_guarded = full_width(3).copy_from(slot(ntfn), rights::ALL);
    ok("put through a guard", put_guarded);
    let wrong_guard = full_width(4).copy_from(slot(ntfn), rights::ALL);
    fails("a wrong guard", wrong_guard, error::FAILED_LOOKUP);

    // The owner finds what was put there, and taking it frees the slot.
    ok("the owner takes it", slot(taken).move_from(inside(1)));
    ok("and uses it", notification::signal(taken));
    assert_eq!(ok("poll", notification::poll(ntfn)), Some(4), "its badge");
    let reused = into(1).copy_from(slot(ntfn), rights::ALL);
    ok("put into the freed slot", reused);

    // It keeps the CNode alive when the owner's capability goes, still gives
    // no way in, and is the last to go.
    ok("the owner lets go", slot(cnode).delete());
    fails("still no way in", into(0).delete(), refused);
    for weak in [useless, again, guarded, put] {
        ok("let go", slot(weak).delete());
    }

    ok("revoke", slot(parent).revoke());
    println!("a put-only CNode capability puts, and does nothing else");
}

/// Whoever badges a capability and gives out copies can tell when the last of those is
/// gone, wherever they went.
pub fn copies_in_use(info: &BootInfo) {
    const RADIX: usize = 2;
    let base = info.empty.start + 160;
    let parent = untyped_at_least(info, 14);
    let [endpoint, badged, other, copy, second, cnode] = core::array::from_fn(|i| base + i);
    let elsewhere = SlotRef {
        root: cnode,
        index: 1,
        depth: RADIX,
    };
    make(parent, object::ENDPOINT, endpoint);
    let made = try_retype(parent, object::CNODE, RADIX, cnode, 1);
    ok("make a CNode", made);
    let is_in_use = |at: usize| ok("identify", slot(at).identify()).has_children();

    let mint = |to: usize, badge| slot(to).mint_from(slot(endpoint), rights::ALL, badge);
    ok("badge one", mint(badged, 7));
    ok("badge another", mint(other, 8));
    assert!(is_in_use(endpoint), "both come from it");
    assert!(!is_in_use(badged) && !is_in_use(other), "nobody has either");

    let limited = slot(copy).copy_from(slot(badged), rights::WRITE);
    ok("copy it", limited);
    ok(
        "copy the copy",
        slot(second).copy_from(slot(copy), rights::ALL),
    );
    ok("delete the first copy", slot(copy).delete());
    assert!(is_in_use(badged), "the second is there");
    ok("put it elsewhere", elsewhere.move_from(slot(second)));
    assert!(is_in_use(badged), "wherever it is");
    assert!(!is_in_use(other), "one with another badge isn't in use");
    ok("delete it with where it is", slot(cnode).delete());
    assert!(!is_in_use(badged), "the last copy is gone");

    ok("revoke", slot(parent).revoke());
    println!("the copies of a badged capability can be told to be gone");
}

/// Retype untyped memory into objects, run it out, and get it back by
/// revoking.
pub fn retype(info: &BootInfo) {
    let parent = untyped_at_least(info, 16);

    // A 64 KiB untyped region carved from the first big enough block, so
    // running out is quick.
    let region = info.empty.start + 8;
    ok(
        "carve 64 KiB",
        try_retype(parent, object::UNTYPED, 16, region, 1),
    );

    // A CNode with 16 slots, a TCB, a page table and four frames.
    let cnode = region + 1;
    ok(
        "retype cnode",
        try_retype(region, object::CNODE, 4, cnode, 1),
    );
    ok(
        "retype tcb",
        try_retype(region, object::TCB, 0, cnode + 1, 1),
    );
    let table = try_retype(region, object::PAGE_TABLE, 0, cnode + 2, 1);
    ok("retype page table", table);
    let frames = try_retype(region, object::FRAME_4K, 0, cnode + 3, 4);
    ok("retype frames", frames);

    let occupied = try_retype(region, object::FRAME_4K, 0, cnode, 1);
    fails("retype into occupied slot", occupied, error::DELETE_FIRST);
    let unknown = try_retype(region, 99, 0, cnode + 7, 1);
    fails("retype unknown type", unknown, error::INVALID_ARGUMENT);
    let with_children = slot(cnode + 7).copy_from(slot(region), rights::ALL);
    fails(
        "copy untyped with children",
        with_children,
        error::REVOKE_FIRST,
    );

    // Capabilities can go into the new CNode, addressed through it: its
    // capability is at slot `cnode` of the root, and its own slots take 4
    // bits.
    let inner = SlotRef {
        root: cnode,
        index: 3,
        depth: 4,
    };
    ok(
        "copy into the new cnode",
        inner.copy_from(slot(TCB), rights::ALL),
    );

    // Fill the rest of the 64 KiB with frames. The CNode (1 KiB) and TCB
    // (1 KiB) share the first page; the page table and four frames take
    // five more; ten pages remain.
    let filled = try_retype(region, object::FRAME_4K, 0, cnode + 7, 10);
    ok("fill with frames", filled);
    let exhausted = try_retype(region, object::FRAME_4K, 0, cnode + 17, 1);
    fails("out of memory", exhausted, error::NOT_ENOUGH_MEMORY);

    // Revoking the region deletes every object made from it, including the
    // copy inside the new CNode, and the memory can be used again.
    ok("revoke region", slot(region).revoke());
    let gone = slot(cnode + 17).copy_from(slot(cnode), rights::ALL);
    fails("objects are gone", gone, error::FAILED_LOOKUP);
    let reused = try_retype(region, object::FRAME_4K, 0, cnode, 16);
    ok("reuse after revoke", reused);
    ok("revoke again", slot(region).revoke());

    untyped_copies(region, cnode);

    ok("revoke the carve", slot(parent).revoke());
    println!("untyped retype, exhaustion and reuse after revoke behave");
}

/// Retype into a CNode that is reached through another: the address names the
/// first slot as it does for any other operation, and the run stays in the CNode
/// that slot is in.
pub fn retype_nested(info: &BootInfo) {
    const OUTER_RADIX: usize = 2;
    const INNER_RADIX: usize = 3;
    const INNER_SLOTS: usize = 1 << INNER_RADIX;
    let parent = untyped_at_least(info, 16);
    let outer = info.empty.start + 8;
    let inner = outer + 1;

    let made = try_retype(parent, object::CNODE, OUTER_RADIX, outer, 1);
    ok("the outer CNode", made);
    let made = try_retype(parent, object::CNODE, INNER_RADIX, inner, 1);
    ok("the inner CNode", made);
    for index in [1, 2] {
        let in_outer = SlotRef {
            root: outer,
            index,
            depth: OUTER_RADIX,
        };
        ok("nest it", in_outer.copy_from(slot(inner), rights::ALL));
    }

    let through = |outer_slot: usize, index: usize| SlotRef {
        root: outer,
        index: outer_slot << INNER_RADIX | index,
        depth: OUTER_RADIX + INNER_RADIX,
    };
    let make = |first, count| untyped::retype(parent, object::ENDPOINT, 0, first, count);
    ok("a run", make(through(1, 5), 3));
    for index in 0..INNER_SLOTS {
        let direct = SlotRef {
            root: inner,
            index,
            depth: INNER_RADIX,
        };
        let is_filled = direct.identify().is_ok();
        assert_eq!(is_filled, index >= 5, "slot {index} of the inner CNode");
    }

    // The slot after the last isn't the first of whatever comes next in the
    // outer CNode.
    let past_end = make(through(1, INNER_SLOTS - 1), 2);
    fails("a run past the end", past_end, error::RANGE_ERROR);
    fails("a full slot", make(through(2, 4), 2), error::DELETE_FIRST);
    let missing = make(through(0, 0), 1);
    fails("no CNode there", missing, error::FAILED_LOOKUP);
    let too_shallow = SlotRef {
        depth: OUTER_RADIX + 1,
        ..through(1, 0)
    };
    fails("between slots", make(too_shallow, 1), error::FAILED_LOOKUP);

    ok("revoke", slot(parent).revoke());
    println!("retype reaches a nested CNode, and stays in it");
}

/// A copy of untyped memory takes the memory over: the original counts as
/// full until the copy and everything made through it are gone, so the two
/// can't hand out the same memory twice. `region` must be empty, and the
/// slots from `copy` on free.
fn untyped_copies(region: usize, copy: usize) {
    let frame = try_retype(region, object::FRAME_4K, 0, copy, 1);
    ok("one frame", frame);
    ok("revoke it", slot(region).revoke());
    ok(
        "copy the empty region",
        slot(copy).copy_from(slot(region), rights::ALL),
    );

    let full = try_retype(region, object::FRAME_4K, 0, copy + 1, 1);
    fails("the original is full", full, error::NOT_ENOUGH_MEMORY);
    let through_copy = try_retype(copy, object::FRAME_4K, 0, copy + 1, 1);
    ok("the copy retypes", through_copy);
    ok("delete the copy", slot(copy).delete());

    let still_full = try_retype(region, object::FRAME_4K, 0, copy + 2, 1);
    fails(
        "full while the copy's frame lives",
        still_full,
        error::NOT_ENOUGH_MEMORY,
    );
    ok("revoke the frame", slot(region).revoke());

    let again = try_retype(region, object::FRAME_4K, 0, copy, 1);
    ok("the original retypes again", again);
    ok("revoke once more", slot(region).revoke());
}

/// How many CNodes deep the chain `deep_delete` builds is: past any fixed
/// limit on recursion.
const CHAIN: usize = 40;

/// Delete the last capability to the outermost of a chain of CNodes, each
/// holding the last capability to the next in its slot 0: the call must
/// succeed and leave the kernel consistent, and revoking the memory they
/// came from must free all of it.
pub fn deep_delete(info: &BootInfo) {
    let parent = untyped_at_least(info, 16);
    let base = info.empty.start + 900;
    let region = base;
    let chain = base + 1;
    let reuse = base + 1 + CHAIN;
    const REGION_BITS: usize = 16;
    const RADIX: usize = 1;

    let carve = try_retype(parent, object::UNTYPED, REGION_BITS, region, 1);
    ok("carve the region", carve);
    ok(
        "make the chain",
        try_retype(region, object::CNODE, RADIX, chain, CHAIN),
    );

    // From the innermost on, so each move's destination is still in the
    // root CNode.
    for i in (1..CHAIN).rev() {
        let inside = SlotRef {
            root: chain + i - 1,
            index: 0,
            depth: RADIX,
        };
        ok("nest a CNode", inside.move_from(slot(chain + i)));
    }

    ok("delete the outermost CNode", slot(chain).delete());

    ok("revoke the region", slot(region).revoke());
    let pages = 1 << (REGION_BITS - 12);
    let frames = try_retype(region, object::FRAME_4K, 0, reuse, pages);
    ok("reuse the region", frames);
    ok("revoke the reused region", slot(region).revoke());
    ok("delete the region", slot(region).delete());
    ok("revoke the parent", slot(parent).revoke());

    println!("a chain of {CHAIN} nested CNodes deletes and its memory comes back");
}
