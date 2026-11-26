//! Deletions that stop partway. Deleting a large CNode stops at preemption
//! points and restarts, so a thread of equal priority runs in between. A
//! deletion whose thread stops for good (here: suspended while preempted)
//! stays where it was, in its slot, as a zombie, and others finish it:
//! deleting the CNode that holds that slot finishes it whole, and revoking
//! the memory of one container it found finishes only that container. Each
//! test ends by filling every region it used with frames, which fails if
//! anything made from one is still alive: nothing is left behind.
//!
//! The pauses depend on the timer: a thread's 50 ms slice ending inside a
//! deletion that takes longer. Under the audit (`AUDIT`) the deletions are
//! smaller, for the audit's ledger, so whether they pause is reported, not
//! required; the kernel's injected preemption exercises the restarts there.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_rt::abi::{BootInfo, error, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::untyped;
use sap_rt::{println, sys, tcb};

use crate::support::{AUDIT, TCB, fails, ok, slot, spawn_with, try_retype, untyped_at_least};

/// The big CNode's radix: deleting it, full of endpoints, takes longer than
/// a time slice (about 80 ms on QEMU at 2^18).
const BIG_RADIX: usize = if AUDIT { 9 } else { 18 };

/// The CNode found inside the big one, in its last slot.
const INNER_RADIX: usize = if AUDIT { 5 } else { 12 };

/// Where the deleter's thread lives in this address space.
const DELETER_VA: usize = 0x1c_0000_0000;

/// The deleter's progress: 0 before it starts, 1 while it deletes, then 2
/// plus the error code its delete ended with.
static DELETER: AtomicUsize = AtomicUsize::new(0);

/// Delete the slot `index` at `depth` in the CNode `root`, record how it
/// ended, and stop. `me` is its own thread.
extern "C" fn deleter(root: usize, index: usize, depth: usize) -> ! {
    DELETER.store(1, Ordering::Relaxed);
    let target = SlotRef { root, index, depth };
    let code = match target.delete() {
        Ok(()) => 0,
        Err(e) => e.0,
    };
    DELETER.store(2 + code, Ordering::Relaxed);
    loop {
        sys::yield_now();
    }
}

/// Regions carved from one parent, and the slots the tests use.
struct Setup {
    parent: usize,
    /// The big CNode's table; the endpoints filling it; the inner CNode
    /// and its endpoints; the deleter's thread.
    tables: usize,
    objects: usize,
    inner_memory: usize,
    thread_memory: usize,
    big: usize,
    inner: usize,
    holder: usize,
    thread_slots: usize,
    reuse: usize,
}

impl Setup {
    fn new(info: &BootInfo) -> Setup {
        let base = info.empty.start + 970;
        Setup {
            parent: untyped_at_least(info, 25),
            tables: base,
            objects: base + 1,
            inner_memory: base + 2,
            thread_memory: base + 3,
            big: base + 4,
            inner: base + 5,
            holder: base + 6,
            thread_slots: base + 8,
            reuse: base + 16,
        }
    }

    fn carve(&self) {
        let regions = [
            (self.tables, BIG_RADIX + 6),
            (self.objects, BIG_RADIX + 4),
            (self.inner_memory, INNER_RADIX + 6 + 1),
            (self.thread_memory, 16),
        ];
        for (region, bits) in regions {
            ok(
                "carve",
                try_retype(self.parent, object::UNTYPED, bits, region, 1),
            );
        }
    }

    /// The big CNode, every slot an endpoint, the last the inner CNode
    /// (itself full of endpoints): deleting it finds the inner one first.
    fn big_cnode(&self) {
        ok(
            "big CNode",
            try_retype(self.tables, object::CNODE, BIG_RADIX, self.big, 1),
        );
        fill(self.big, self.objects, (1 << BIG_RADIX) - 1);

        ok(
            "inner CNode",
            try_retype(self.inner_memory, object::CNODE, INNER_RADIX, self.inner, 1),
        );
        fill(self.inner, self.inner_memory, 1 << INNER_RADIX);

        let last = SlotRef {
            root: self.big,
            index: (1 << BIG_RADIX) - 1,
            depth: BIG_RADIX,
        };
        ok("nest the inner CNode", last.move_from(slot(self.inner)));
    }

    /// Start a deleter of slot `index` at `depth` in `root`, at this
    /// thread's priority, and let it run until its slice ends.
    fn start_deleter(&self, root: usize, index: usize, depth: usize) -> usize {
        DELETER.store(0, Ordering::Relaxed);
        let args = [root, index, depth];
        let thread = spawn_with(
            self.thread_memory,
            self.thread_slots,
            DELETER_VA,
            deleter,
            args,
            false,
        );
        ok("deleter priority", tcb::set_priority(thread, TCB, 255));
        ok("start the deleter", tcb::resume(thread));
        sys::yield_now();
        thread
    }

    /// Fill every region with frames, which fails if anything made from it
    /// lives, then give all of it back.
    fn nothing_left(&self, what: &str) {
        let regions = [
            (self.tables, BIG_RADIX + 6),
            (self.objects, BIG_RADIX + 4),
            (self.inner_memory, INNER_RADIX + 6 + 1),
        ];
        for (region, bits) in regions {
            reusable(what, region, self.reuse, bits);
        }
        ok("revoke the parent", slot(self.parent).revoke());
    }
}

/// Retype `count` endpoints from `memory` into the CNode `table`, from
/// slot 0 on.
fn fill(table: usize, memory: usize, count: usize) {
    let root = SlotRef {
        root: table,
        index: 0,
        depth: 0,
    };
    for first in (0..count).step_by(256) {
        let n = 256.min(count - first);
        let made = untyped::retype(memory, object::ENDPOINT, 0, root, first, n);
        ok("fill", made);
    }
}

/// Revoke `region` (of 2^`bits` bytes) and fill it with frames at `dest`,
/// which the kernel refuses if anything made from it still lives.
fn reusable(what: &str, region: usize, dest: usize, bits: usize) {
    ok("revoke", slot(region).revoke());
    let frames = 1usize << (bits - 12);
    for first in (0..frames).step_by(256) {
        let n = 256.min(frames - first);
        let refill = try_retype(region, object::FRAME_4K, 0, dest, n);
        if refill.is_err() {
            panic!("{what}: memory still in use after revoking region {region}");
        }
        ok("revoke the frames", slot(region).revoke());
    }
}

/// Whether the slot holds a zombie: it names no object, but isn't empty
/// (copying into it is refused as occupied).
fn holds_zombie(target: SlotRef) -> bool {
    if target.identify().is_ok() {
        return false;
    }
    match target.copy_from(slot(TCB), rights::READ) {
        Err(e) => e.0 == error::DELETE_FIRST,
        Ok(()) => {
            ok("undo the probe", target.delete());
            false
        }
    }
}

/// Whether the deleter stopped partway: started, not finished.
fn paused() -> bool {
    DELETER.load(Ordering::Relaxed) == 1
}

pub fn deletions(info: &BootInfo) {
    meeting(info);
    who_pays(info);
}

/// A deleter paused inside a big delete, then the CNode holding the slot it
/// was deleting is deleted by this thread: that finishes the paused one.
fn meeting(info: &BootInfo) {
    let s = Setup::new(info);
    s.carve();
    s.big_cnode();

    // The big CNode's only capability goes into slot 0 of a small CNode.
    const HOLDER_RADIX: usize = 2;
    ok(
        "holder",
        try_retype(s.thread_memory, object::CNODE, HOLDER_RADIX, s.holder, 1),
    );
    let held = SlotRef {
        root: s.holder,
        index: 0,
        depth: HOLDER_RADIX,
    };
    ok("hold the big CNode", held.move_from(slot(s.big)));

    let thread = s.start_deleter(s.holder, 0, HOLDER_RADIX);
    let was_paused = paused();
    ok("stop the deleter", tcb::suspend(thread));
    if was_paused {
        assert!(holds_zombie(held), "a paused deletion left no zombie");
    } else {
        assert!(AUDIT, "the deleter didn't pause inside an 80 ms delete");
    }

    // Deleting the holder deletes the slot the paused deletion heads.
    ok("delete the holder", slot(s.holder).delete());

    // The deleter, resumed, finds its slot gone.
    ok("resume the deleter", tcb::resume(thread));
    sys::yield_now();
    let ended = DELETER.load(Ordering::Relaxed);
    if was_paused {
        assert_eq!(ended, 2 + error::FAILED_LOOKUP, "the deleter's restart");
    }
    ok("delete the deleter", slot(thread).delete());

    s.nothing_left("two deletions meeting");
    println!(
        "deletion: a paused deletion inside a deleted CNode is finished (paused: {was_paused})"
    );
}

/// A deleter paused inside a big delete that has found the inner CNode;
/// this thread revokes the inner CNode's memory: that finishes only the
/// inner CNode, and the paused deletion still heads its slot; resumed, it
/// finishes the rest.
fn who_pays(info: &BootInfo) {
    let s = Setup::new(info);
    s.carve();
    s.big_cnode();

    let thread = s.start_deleter(crate::support::CNODE, s.big, 64);
    let was_paused = paused();
    ok("stop the deleter", tcb::suspend(thread));

    // Revoke the inner CNode's memory: the inner CNode is finished, and its
    // memory is free, while the big one is still being deleted.
    reusable("who pays", s.inner_memory, s.reuse, INNER_RADIX + 6 + 1);
    if was_paused {
        assert!(
            holds_zombie(slot(s.big)),
            "revoking a found container's memory finished the whole deletion"
        );
    } else {
        assert!(AUDIT, "the deleter didn't pause inside an 80 ms delete");
    }

    // Resumed, the deleter finishes.
    ok("resume the deleter", tcb::resume(thread));
    while DELETER.load(Ordering::Relaxed) < 2 {
        sys::yield_now();
    }
    let ended = DELETER.load(Ordering::Relaxed) - 2;
    assert_eq!(ended, 0, "the resumed deletion failed");
    fails(
        "the big CNode is gone",
        slot(s.big).identify(),
        error::FAILED_LOOKUP,
    );
    ok("delete the deleter", slot(thread).delete());

    s.nothing_left("who pays");
    println!(
        "deletion: revoking a found container's memory finishes only it (paused: {was_paused})"
    );
}
