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
//!
//! Deleting the last capability to an endpoint or notification wakes the
//! threads waiting on it a step at a time too (`closing`). No test here has
//! enough threads waiting to outlast a time slice; the audit's injected
//! preemption stops those deletions partway.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{error, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{endpoint, notification, untyped};
use sap_rt::{println, sys, tcb};

use crate::support::{AUDIT, TCB, fails, make, ok, slot, spawn_with, try_retype, untyped_at_least};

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
        fill(self.big, BIG_RADIX, self.objects, (1 << BIG_RADIX) - 1);

        ok(
            "inner CNode",
            try_retype(self.inner_memory, object::CNODE, INNER_RADIX, self.inner, 1),
        );
        fill(self.inner, INNER_RADIX, self.inner_memory, 1 << INNER_RADIX);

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

/// Retype `count` endpoints from `memory` into the CNode `table` of 2^`radix`
/// slots, from slot 0 on.
fn fill(table: usize, radix: usize, memory: usize, count: usize) {
    for first in (0..count).step_by(256) {
        let n = 256.min(count - first);
        let inside = SlotRef {
            root: table,
            index: first,
            depth: radix,
        };
        let made = untyped::retype(memory, object::ENDPOINT, 0, inside, n);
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
    closing(info);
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

/// How a waiting thread waits (`waiter`).
#[derive(Clone, Copy)]
#[repr(usize)]
enum Wait {
    Send,
    Call,
    Receive,
    Notification,
}

/// Threads waiting on one object in `closing`.
const WAITERS: usize = 8;

/// The thread bound to the notification in `closing`, after the waiters.
const BOUND: usize = WAITERS;

/// Each waiter's result, then the bound thread's: `NOT_YET` until its call
/// returns, then the error code it returned (0 for none).
const NOT_YET: usize = usize::MAX;
static RESULTS: [AtomicUsize; WAITERS + 1] = [const { AtomicUsize::new(NOT_YET) }; WAITERS + 1];

/// Priorities in `closing`: waiters run below this thread's usual 255, and
/// this thread drops below them to let them run.
const WAITER_PRIORITY: usize = 254;
const STEPPED_ASIDE: usize = 200;

/// Wait on the object at `cptr` as `how` says (both in `how_and_index`,
/// which also holds the waiter's index in `RESULTS`), record the error the
/// call ends with, and suspend itself (`me`).
extern "C" fn waiter(how_and_index: usize, cptr: usize, me: usize) -> ! {
    let index = how_and_index >> 8;
    let how = how_and_index & 0xff;

    // A call that reaches no endpoint is an invocation, which the kernel
    // answers with the error as the reply's label.
    let ended = if how == Wait::Send as usize {
        endpoint::send(cptr, 0, &[], &[]).map(|()| 0)
    } else if how == Wait::Call as usize {
        endpoint::call(cptr, 0, &[], &[], &mut []).map(|answer| answer.info.label())
    } else if how == Wait::Receive as usize {
        endpoint::recv(cptr, 0, &mut []).map(|_| 0)
    } else {
        notification::wait(cptr).map(|_| 0)
    };

    let code = ended.unwrap_or_else(|e| e.0);
    RESULTS[index].store(code, Ordering::Relaxed);
    loop {
        let _ = tcb::suspend(me);
    }
}

/// Let threads below this one's priority run until they block or stop.
fn step_aside() {
    ok("step aside", tcb::set_priority(TCB, TCB, STEPPED_ASIDE));
    ok("come back", tcb::set_priority(TCB, TCB, 255));
}

/// The memory and slots `closing` uses.
struct Closing {
    parent: usize,
    /// The waiters' threads; the objects they wait on (one region per
    /// object, so revoking one deletes only that object).
    threads: usize,
    objects: usize,
    /// The object waited on; a CNode to move it into; an endpoint the
    /// bound thread receives on.
    object: usize,
    holder: usize,
    bound_endpoint: usize,
    /// Six slots for each waiter, then for the bound thread.
    thread_slots: usize,
    reuse: usize,
}

/// Where the waiters' threads live in this address space: 1 GiB each.
const WAITER_VA: usize = 0x20_0000_0000;

impl Closing {
    fn new(info: &BootInfo) -> Closing {
        let base = info.empty.start + 970;
        Closing {
            parent: untyped_at_least(info, 21),
            threads: base,
            objects: base + 1,
            object: base + 2,
            holder: base + 3,
            bound_endpoint: base + 4,
            thread_slots: base + 16,
            reuse: base + 16 + 6 * (WAITERS + 1),
        }
    }

    fn carve(&self) {
        ok(
            "carve the threads' region",
            try_retype(self.parent, object::UNTYPED, 20, self.threads, 1),
        );
        ok(
            "carve the objects' region",
            try_retype(self.parent, object::UNTYPED, 12, self.objects, 1),
        );
    }

    /// The six slots of waiter `index` (or the bound thread), from the
    /// thread's own on.
    fn waiter_slots(&self, index: usize) -> usize {
        self.thread_slots + 6 * index
    }

    /// Start waiter `index` (or the bound thread, `BOUND`), waiting on
    /// `cptr` as `how` says; returns its thread's slot.
    fn spawn_waiter(&self, index: usize, how: Wait, cptr: usize) -> usize {
        RESULTS[index].store(NOT_YET, Ordering::Relaxed);
        let slots = self.waiter_slots(index);
        let va = WAITER_VA + (index << 30);
        let how_and_index = how as usize | index << 8;
        // The thread is its first slot.
        let args = [how_and_index, cptr, slots];
        let thread = spawn_with(self.threads, slots, va, waiter, args, false);
        ok(
            "waiter priority",
            tcb::set_priority(thread, TCB, WAITER_PRIORITY),
        );
        ok("start the waiter", tcb::resume(thread));
        thread
    }

    /// Start `WAITERS` waiters on `cptr`, waiting as `how` says for
    /// waiter `i`, and let them block.
    fn waiters(&self, cptr: usize, how: impl Fn(usize) -> Wait) {
        for index in 0..WAITERS {
            self.spawn_waiter(index, how(index), cptr);
        }
        step_aside();
        for (index, result) in RESULTS[..WAITERS].iter().enumerate() {
            let code = result.load(Ordering::Relaxed);
            assert_eq!(code, NOT_YET, "waiter {index} didn't block");
        }
    }

    /// Let the woken waiters run, then check that each one's call, run
    /// again, found the capability gone.
    fn woken(&self, what: &str) {
        step_aside();
        for (index, result) in RESULTS[..WAITERS].iter().enumerate() {
            let code = result.load(Ordering::Relaxed);
            assert_eq!(code, error::FAILED_LOOKUP, "{what}: waiter {index}");
        }
    }

    /// Delete the waiters' threads and check that both regions are free.
    fn nothing_left(&self, what: &str) {
        for index in 0..WAITERS {
            let thread = self.waiter_slots(index);
            ok("delete a waiter", slot(thread).delete());
        }
        reusable(what, self.threads, self.reuse, 20);
        reusable(what, self.objects, self.reuse, 12);
        ok("revoke the parent", slot(self.parent).revoke());
    }
}

/// Deleting the last capability to an endpoint or notification with
/// threads waiting on it wakes each one a step at a time, through each
/// path a deletion takes: deleting the capability itself (senders and
/// callers on an endpoint), deleting a CNode that holds it (receivers),
/// and revoking the object's memory (a notification's waiters, with a
/// thread bound to it, which is unbound).
fn closing(info: &BootInfo) {
    let s = Closing::new(info);
    s.carve();

    // Senders and callers; the capability deleted itself.
    let senders = |index: usize| [Wait::Send, Wait::Call][index % 2];
    make(s.objects, object::ENDPOINT, s.object);
    s.waiters(s.object, senders);
    ok("delete the endpoint", slot(s.object).delete());
    s.woken("deleting an endpoint");
    s.nothing_left("deleting an endpoint");

    // Receivers; the capability moved into a CNode, which is deleted.
    s.carve();
    let receivers = |_| Wait::Receive;
    make(s.objects, object::ENDPOINT, s.object);
    s.waiters(s.object, receivers);
    ok(
        "holder",
        try_retype(s.objects, object::CNODE, 2, s.holder, 1),
    );
    let held = SlotRef {
        root: s.holder,
        index: 3,
        depth: 2,
    };
    ok("hold the endpoint", held.move_from(slot(s.object)));
    ok("delete the holder", slot(s.holder).delete());
    s.woken("deleting a CNode holding an endpoint");
    s.nothing_left("deleting a CNode holding an endpoint");

    // A notification's waiters, and a thread bound to it receiving on an
    // endpoint; the notification's memory is revoked.
    s.carve();
    let waiting = |_| Wait::Notification;
    make(s.objects, object::NOTIFICATION, s.object);
    make(s.threads, object::ENDPOINT, s.bound_endpoint);
    let bound = s.spawn_waiter(BOUND, Wait::Receive, s.bound_endpoint);
    ok("bind", tcb::bind_notification(bound, s.object));
    s.waiters(s.object, waiting);
    ok("revoke the notification's memory", slot(s.objects).revoke());
    s.woken("revoking a notification");

    // The bound thread still receives on its endpoint, unbound: binding it
    // again works.
    let still = RESULTS[BOUND].load(Ordering::Relaxed);
    assert_eq!(still, NOT_YET, "the bound thread stopped receiving");
    make(s.objects, object::NOTIFICATION, s.object);
    ok("bind again", tcb::bind_notification(bound, s.object));
    ok("delete the bound thread", slot(bound).delete());
    ok("delete its endpoint", slot(s.bound_endpoint).delete());
    s.nothing_left("revoking a notification");

    println!("deletion: closing an endpoint or notification wakes every waiter");
}
