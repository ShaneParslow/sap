//! Cycles of containers: CNodes and threads holding the last capabilities
//! to each other, so deleting every capability from outside leaves them
//! alive. They can't escape their memory: each object stays in the
//! derivation tree under the untyped memory it was made from, so revoking
//! the memory of any one member deletes it, and deleting it deletes the
//! last capabilities it held, which finalises the rest in turn.
//!
//! Every object is made from a region of exactly its size, and each cycle
//! is made and reclaimed `ROUNDS` times, revoking a different member's
//! memory each time. An object left alive keeps its region's waterline up,
//! so the next round's retype from that region fails: running for as long
//! as it likes leaves nothing behind.

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{error, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{println, tcb};

use crate::support::{AUDIT, VSPACE, fails, ok, slot, try_retype, untyped_at_least};

/// How often each cycle is made and reclaimed.
const ROUNDS: usize = if AUDIT { 8 } else { 200 };

/// The CNodes in a cycle have two slots: 128 bytes each.
const RADIX: usize = 1;
const CNODE_BITS: usize = RADIX + 6;

/// A thread's size.
const TCB_BITS: usize = 10;

/// CNodes in the ring, each holding the next.
const RING: usize = 8;

/// The regions and slots the cycles use.
struct Cycles {
    parent: usize,
    /// `RING` regions of one CNode each, and the slots their CNodes go in.
    regions: usize,
    cnodes: usize,
    /// A region of one thread, and the thread's slot.
    thread_region: usize,
    thread: usize,
}

impl Cycles {
    fn new(info: &BootInfo) -> Cycles {
        let base = info.empty.start + 1400;
        let end = base + 2 * RING + 2;
        assert!(end <= info.empty.end, "cycles: out of slots");
        Cycles {
            parent: untyped_at_least(info, 16),
            regions: base,
            cnodes: base + RING,
            thread_region: base + 2 * RING,
            thread: base + 2 * RING + 1,
        }
    }

    fn carve(&self) {
        for i in 0..RING {
            self.carve_one(CNODE_BITS, self.regions + i);
        }
        self.carve_one(TCB_BITS, self.thread_region);
    }

    /// Carve a region of `2^bits` bytes from the parent into slot `at`.
    fn carve_one(&self, bits: usize, at: usize) {
        let carved = try_retype(self.parent, object::UNTYPED, bits, at, 1);
        ok("carve a region", carved);
    }

    /// Make CNode `i` from its region. Fails if what was made there in an
    /// earlier round still lives.
    fn make_cnode(&self, round: usize, i: usize) {
        let made = try_retype(self.regions + i, object::CNODE, RADIX, self.cnodes + i, 1);
        if made.is_err() {
            panic!("cycles: round {round}: CNode {i}'s memory wasn't reclaimed");
        }
    }

    /// Slot `index` of CNode `i`.
    fn inside(&self, i: usize, index: usize) -> SlotRef {
        SlotRef {
            root: self.cnodes + i,
            index,
            depth: RADIX,
        }
    }

    /// Put a copy of the capability in `from` (a slot of the root CNode)
    /// into slot 0 of CNode `i`.
    fn hold(&self, i: usize, from: usize) {
        let copied = self.inside(i, 0).copy_from(slot(from), rights::ALL);
        ok("hold a capability", copied);
    }

    /// Delete this thread's capability in `at`: the object stays, held only
    /// inside the cycle.
    fn let_go(&self, at: usize) {
        ok("let go", slot(at).delete());
        fails("let go", slot(at).identify(), error::FAILED_LOOKUP);
    }

    /// Revoke the region of CNode `i`.
    fn reclaim(&self, i: usize) {
        ok("revoke a member's memory", slot(self.regions + i).revoke());
    }

    /// Two CNodes, each holding the other's last capability.
    fn pair(&self, round: usize) {
        self.make_cnode(round, 0);
        self.make_cnode(round, 1);
        self.hold(0, self.cnodes + 1);
        self.hold(1, self.cnodes);

        self.let_go(self.cnodes);
        self.let_go(self.cnodes + 1);
        self.reclaim(round % 2);
    }

    /// A CNode holding its own last capability.
    fn own(&self, round: usize) {
        self.make_cnode(round, 2);
        self.hold(2, self.cnodes + 2);

        self.let_go(self.cnodes + 2);
        self.reclaim(2);
    }

    /// A thread whose capability space holds its last capability, while
    /// the thread holds the space's: a process holding its own thread.
    /// Even rounds revoke the thread's memory, odd ones the CNode's.
    fn thread_and_space(&self, round: usize) {
        let made = try_retype(self.thread_region, object::TCB, 0, self.thread, 1);
        if made.is_err() {
            panic!("cycles: round {round}: the thread's memory wasn't reclaimed");
        }
        self.make_cnode(round, 3);
        let space = self.cnodes + 3;
        let configured = tcb::configure(self.thread, space, VSPACE, None);
        ok("configure", configured);
        self.hold(3, self.thread);

        self.let_go(self.thread);
        self.let_go(space);
        if round % 2 == 0 {
            let revoked = slot(self.thread_region).revoke();
            ok("revoke the thread's memory", revoked);
        } else {
            self.reclaim(3);
        }
    }

    /// `RING` CNodes, each holding the next one's last capability, the
    /// last holding the first's.
    fn ring(&self, round: usize) {
        for i in 0..RING {
            self.make_cnode(round, i);
        }
        for i in 0..RING {
            let next = self.cnodes + (i + 1) % RING;
            self.hold(i, next);
        }

        for i in 0..RING {
            self.let_go(self.cnodes + i);
        }
        self.reclaim(round % RING);
    }

    fn done(&self) {
        for i in 0..RING {
            ok("delete a region", slot(self.regions + i).delete());
        }
        let deleted = slot(self.thread_region).delete();
        ok("delete the thread's region", deleted);
        ok("revoke the parent", slot(self.parent).revoke());
    }
}

pub fn reclaimed(info: &BootInfo) {
    let cycles = Cycles::new(info);
    cycles.carve();
    for round in 0..ROUNDS {
        cycles.pair(round);
        cycles.own(round);
        cycles.thread_and_space(round);
        cycles.ring(round);
    }
    cycles.done();

    println!("cycles: {ROUNDS} rounds of containers holding each other, each freed by one revoke");
}
