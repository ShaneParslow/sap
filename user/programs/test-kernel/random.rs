//! Random operations: sequences nobody would write by hand, from a seeded
//! generator, on a pool of slots and an untyped region: retyping, copying,
//! minting, moving, deleting and revoking capabilities, capabilities inside
//! CNodes the pool holds (a CNode may hold its own capability), signals and
//! non-blocking IPC, mapping frames and page tables, ASIDs, and threads
//! configured, bound, given fault handlers, resumed and suspended. A thread
//! resumed at a priority above this one's runs at once and faults, so its
//! faults go to whatever handler it was given.
//!
//! Workers, threads outside the pool at priorities above this one's, block:
//! each takes one IPC step on the pool when this thread signals its turn
//! (send, receive, call, reply, reply-and-receive or wait, carrying
//! capabilities into a receive window in the pool) and stays blocked until
//! the step completes. The priorities are distinct, so which thread runs
//! never depends on the timer and a seed still reproduces.
//!
//! Each operation's result is checked where it is cheap to know: a slot a
//! copy or retype filled holds the right type, a move empties its source, a
//! delete empties its slot, a revoke keeps its own capability. Run under
//! the audit (`cargo run --profile audit --features audit`), the kernel must
//! also stay consistent after each. Every capability in the pool derives
//! from the region, so after revoking it every pool slot must be empty,
//! every worker must be back waiting for its turn (nothing it blocked on is
//! left), and the whole region must be reusable: the leak check.
//!
//! The seeds are fixed, so a failure reproduces. `SAP_SEED=<number>` at
//! build time runs that seed alone, for longer.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{object, rights, root_task};
use sap_rt::cnode::SlotRef;
use sap_rt::endpoint::Give;
use sap_rt::{endpoint, notification, println, sys, tcb, vspace};

use crate::support::{CNODE, RW, TCB, make, ok, slot, spawn_with, try_retype, untyped_at_least};

/// Slots the operations use.
const POOL: usize = 48;

/// The region's size, in bits, and in pages.
const REGION_BITS: usize = 20;
const REGION_PAGES: usize = 1 << (REGION_BITS - 12);

const SEEDS: [u64; 4] = [1, 2, 0x5a9_cafe, 0xdead_beef];
const STEPS: usize = 2500;

/// What retyping makes: object types, with size bits.
const KINDS: [(usize, usize); 13] = [
    (object::ENDPOINT, 0),
    (object::ENDPOINT, 0),
    (object::NOTIFICATION, 0),
    (object::REPLY, 0),
    (object::REPLY, 0),
    (object::TCB, 0),
    (object::FRAME_4K, 0),
    (object::PAGE_TABLE, 0),
    (object::PAGE_TABLE, 0),
    (object::CNODE, INNER_RADIX),
    (object::UNTYPED, 12),
    (object::UNTYPED, 14),
    (object::UNTYPED, 16),
];

/// The radix of every CNode made here, so slots inside one can be named
/// without asking its size.
const INNER_RADIX: usize = 2;

const RIGHTS: [usize; 5] = [
    rights::ALL,
    rights::READ,
    rights::WRITE,
    rights::READ | rights::WRITE,
    rights::WRITE | rights::GRANT,
];

const BADGES: [usize; 4] = [1, 2, 3, 0x40];

/// Where frames and page tables are mapped, in address spaces made here.
const VA: usize = 0x7_0000_0000;
const VAS: [usize; 4] = [VA, VA + 0x1000, VA + 0x20_0000, VA + 0x4000_0000];

/// This thread's priority while the operations run, a pool thread's when
/// it should run, and the first worker's (each next worker's is one more).
const MAIN_PRIORITY: usize = 100;
const RUNNING_PRIORITY: usize = 150;
const WORKER_PRIORITY: usize = 200;

const WORKERS: usize = 3;

/// The workers' memory, in bits, and where each one's stack and IPC buffer
/// go in this address space (a 1 GiB region each).
const WORKER_BITS: usize = 17;
const WORKER_VA: usize = 0x28_0000_0000;

/// What a worker sends: labels, and at most this many words and
/// capabilities (more words than fit in registers).
const LABELS: [usize; 4] = [0, 1, 2, 7];
const MAX_WORDS: usize = 6;
const MAX_GIVES: usize = 3;

/// Whether each worker is waiting for its turn, not blocked in a step.
static IDLE: [AtomicBool; WORKERS] = [const { AtomicBool::new(false) }; WORKERS];

/// What each worker is doing, for failure messages: the step's name and
/// the slot of the object it uses.
static DOING: [AtomicUsize; WORKERS] = [const { AtomicUsize::new(0) }; WORKERS];
static USING: [AtomicUsize; WORKERS] = [const { AtomicUsize::new(0) }; WORKERS];

const STEP_NAMES: [&str; 8] = [
    "send",
    "receive",
    "call",
    "reply and receive",
    "reply",
    "wait",
    "signal",
    "yield",
];

/// Counts every return to a worker from a system call, so the main thread
/// can tell whether a worker ran during one of its operations.
static WORKER_RUNS: AtomicUsize = AtomicUsize::new(0);

/// The first pool slot, for the workers.
static FIRST: AtomicUsize = AtomicUsize::new(0);

/// What a seed's operations did, for its report: worker steps that used an
/// object, how many of them completed, capabilities the workers received,
/// and threads resumed.
static STEPS_TAKEN: AtomicUsize = AtomicUsize::new(0);
static COMPLETED: AtomicUsize = AtomicUsize::new(0);
static RECEIVED: AtomicUsize = AtomicUsize::new(0);
static RESUMED: AtomicUsize = AtomicUsize::new(0);

fn count(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, Ordering::Relaxed);
}

fn take_count(counter: &AtomicUsize) -> usize {
    counter.swap(0, Ordering::Relaxed)
}

/// The current seed and step, for failure messages.
static SEED: AtomicUsize = AtomicUsize::new(0);
static STEP: AtomicUsize = AtomicUsize::new(0);

/// Check `condition`, naming the seed and step if it fails.
macro_rules! check {
    ($condition:expr, $($message:tt)+) => {
        assert!(
            $condition,
            "random: seed {:#x}, step {}: {}",
            SEED.load(Ordering::Relaxed),
            STEP.load(Ordering::Relaxed),
            format_args!($($message)+)
        )
    };
}

/// xorshift64*: small, and good enough to pick operations.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy, const N: usize>(&mut self, items: [T; N]) -> T {
        items[self.below(N)]
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

/// The slots and memory the operations use.
struct Pool {
    parent: usize,
    region: usize,
    first: usize,
    /// Where reusing the region puts its frames.
    reuse: usize,
    /// The workers' memory, their turn notifications (one each), and their
    /// threads' slots (six each).
    workers: usize,
    turns: usize,
    worker_slots: usize,
}

impl Pool {
    fn slot(&self, rng: &mut Rng) -> usize {
        self.first + rng.below(POOL)
    }

    /// Make the workers, from memory outside the region, each with its own
    /// seed taken from `seed`, and let each reach its first wait.
    fn start_workers(&self, seed: u64) {
        let carve = try_retype(self.parent, object::UNTYPED, WORKER_BITS, self.workers, 1);
        ok("carve the workers' memory", carve);

        for (index, waiting) in IDLE.iter().enumerate() {
            let turn = self.turns + index;
            make(self.workers, object::NOTIFICATION, turn);

            let args = [index, seed as usize, turn];
            let va = WORKER_VA + index * 0x4000_0000;
            let slots = self.worker_slots + 6 * index;
            let thread = spawn_with(self.workers, slots, va, worker, args, false);

            let priority = tcb::set_priority(thread, TCB, WORKER_PRIORITY + index);
            ok("worker priority", priority);
            waiting.store(false, Ordering::Relaxed);
            ok("start a worker", tcb::resume(thread));
            check!(idle(index), "worker {index} didn't reach its first wait");
        }
    }

    /// Revoke the region, check every pool slot is empty, and fill the
    /// region with frames, which the ledger refuses if anything made from
    /// it still lives; then revoke the frames.
    fn reuse(&self) {
        ok("revoke the region", slot(self.region).revoke());
        for index in self.first..self.first + POOL {
            let left = kind(index);
            check!(
                left.is_none(),
                "slot {index} holds type {left:?} after revoking the region"
            );
        }

        // A worker blocked on something made from the region had its call
        // restarted, and ran before this thread did.
        for index in 0..WORKERS {
            check!(
                idle(index),
                "worker {index} is still blocked after revoking the region, in {} on slot {}",
                STEP_NAMES[DOING[index].load(Ordering::Relaxed)],
                USING[index].load(Ordering::Relaxed)
            );
        }

        let frames = try_retype(self.region, object::FRAME_4K, 0, self.reuse, REGION_PAGES);
        ok("reuse the region", frames);
        ok("revoke the reused region", slot(self.region).revoke());
    }
}

/// The type of the capability in slot `index`, if there is one.
fn kind(index: usize) -> Option<usize> {
    slot(index)
        .identify()
        .ok()
        .map(|identity| identity.object_type)
}

/// The pool's contents as of one scan, for picking slots: a slot of a
/// type, a filled one or an empty one, or now and then any slot, so the
/// wrong type is tried too. By the time a pick is used it can be stale,
/// which only makes the pick less apt: where a slot's type matters for
/// what an operation does, it is checked again.
struct Kinds {
    first: usize,
    of: [Option<usize>; POOL],
}

impl Kinds {
    fn scan(first: usize) -> Kinds {
        let mut of = [None; POOL];
        for (offset, entry) in of.iter_mut().enumerate() {
            *entry = kind(first + offset);
        }
        Kinds { first, of }
    }

    fn of_type(&self, rng: &mut Rng, object_type: usize) -> usize {
        self.pick_where(rng, |entry| entry == Some(object_type))
    }

    fn filled(&self, rng: &mut Rng) -> usize {
        self.pick_where(rng, |entry| entry.is_some())
    }

    fn empty(&self, rng: &mut Rng) -> usize {
        self.pick_where(rng, |entry| entry.is_none())
    }

    fn pick_where(&self, rng: &mut Rng, wanted: impl Fn(Option<usize>) -> bool) -> usize {
        let any = self.first + rng.below(POOL);
        if rng.chance(8) {
            return any;
        }

        let mut found = [0; POOL];
        let mut count = 0;
        for (offset, &entry) in self.of.iter().enumerate() {
            if wanted(entry) {
                found[count] = self.first + offset;
                count += 1;
            }
        }

        if count == 0 {
            return any;
        }
        found[rng.below(count)]
    }
}

/// Whether invoking the capability in slot `index` is a kernel invocation.
/// Invoking an endpoint is an IPC call instead, which would wait forever.
fn invocable(index: usize) -> bool {
    kind(index) != Some(object::ENDPOINT)
}

fn retype(rng: &mut Rng, pool: &Pool, source: usize, dest: usize) {
    let source = if rng.below(4) == 0 {
        pool.region
    } else {
        source
    };
    if !invocable(source) {
        return;
    }

    let (object_type, size_bits) = rng.pick(KINDS);
    let room = pool.first + POOL - dest;
    let count = (1 + rng.below(3)).min(room);
    if try_retype(source, object_type, size_bits, dest, count).is_ok() {
        for index in dest..dest + count {
            let made = kind(index);
            check!(
                made == Some(object_type),
                "retyped type {object_type} into {index}, found {made:?}"
            );
        }
    }
}

/// After a copy or mint from `source` into `dest`: if it succeeded, `dest`
/// holds a capability of the source's type.
fn copied(source: usize, dest: usize, succeeded: bool) {
    if succeeded {
        let (from, to) = (kind(source), kind(dest));
        check!(
            from == to,
            "copied type {from:?} from {source}, found {to:?} in {dest}"
        );
    }
}

fn moved(source: usize, dest: usize) {
    let before = kind(source);
    if slot(dest).move_from(slot(source)).is_ok() {
        let (from, to) = (kind(source), kind(dest));
        check!(
            to == before,
            "moved type {before:?} into {dest}, found {to:?}"
        );
        check!(
            from.is_none(),
            "moved out of {source}, which still holds type {from:?}"
        );
    }
}

/// Whether no worker has run since `WORKER_RUNS` was `before`. Deleting
/// and revoking can wake a worker, which runs at once and may fill or empty
/// the very slot whose result is about to be checked.
fn undisturbed(before: usize) -> bool {
    WORKER_RUNS.load(Ordering::Relaxed) == before
}

fn deleted(index: usize) {
    let runs = WORKER_RUNS.load(Ordering::Relaxed);
    if slot(index).delete().is_ok() {
        let left = kind(index);
        check!(
            left.is_none() || !undisturbed(runs),
            "deleted {index}, which still holds type {left:?}"
        );
    }
}

fn revoked(index: usize) {
    let runs = WORKER_RUNS.load(Ordering::Relaxed);
    let before = kind(index);
    if slot(index).revoke().is_ok() {
        let after = kind(index);
        check!(
            after == before || !undisturbed(runs),
            "revoking {index} changed it from type {before:?} to {after:?}"
        );
    }
}

/// Copy into, or delete from, a slot inside the CNode in `cnode`.
fn inside(rng: &mut Rng, cnode: usize, source: usize) {
    if kind(cnode) != Some(object::CNODE) {
        return;
    }

    let inner = SlotRef {
        root: cnode,
        index: rng.below(1 << INNER_RADIX),
        depth: INNER_RADIX,
    };
    if rng.below(2) == 0 {
        let _ = inner.copy_from(slot(source), rights::ALL);
    } else {
        let _ = inner.delete();
    }
}

fn frames(rng: &mut Rng, frame: usize, space: usize) {
    if !invocable(frame) {
        return;
    }

    let _ = match rng.below(3) {
        0 => vspace::map_frame(frame, space, rng.pick(VAS), RW, 0),
        1 => vspace::unmap_frame(frame),
        _ => vspace::frame_address(frame).map(drop),
    };
}

fn tables(rng: &mut Rng, table: usize, space: usize) {
    if !invocable(table) {
        return;
    }

    let _ = match rng.below(3) {
        0 => vspace::map_page_table(table, space, rng.pick(VAS)),
        1 => vspace::unmap_page_table(table),
        _ => vspace::assign_asid(root_task::slot::ASID_POOL, table),
    };
}

/// Thread operations on a pool thread, mostly with objects of the right
/// type, so threads get address spaces and fault handlers. A thread given
/// `RUNNING_PRIORITY` and resumed runs before this one, from address 0
/// since nothing sets its registers, and faults (or is suspended, if it has
/// no valid address space).
fn threads(rng: &mut Rng, kinds: &Kinds) {
    let thread = kinds.of_type(rng, object::TCB);
    if !invocable(thread) {
        return;
    }

    let _ = match rng.below(7) {
        0 => {
            // Only a page table with an ASID is an address space.
            let cspace = kinds.of_type(rng, object::CNODE);
            let vspace = kinds.of_type(rng, object::PAGE_TABLE);
            let _ = vspace::assign_asid(root_task::slot::ASID_POOL, vspace);
            tcb::configure(thread, cspace, vspace, None)
        }

        1 => tcb::bind_notification(thread, kinds.of_type(rng, object::NOTIFICATION)),
        2 => tcb::unbind_notification(thread),
        3 => tcb::set_fault_handler(thread, Some(kinds.of_type(rng, object::ENDPOINT))),
        4 => tcb::set_priority(
            thread,
            TCB,
            rng.pick([0, RUNNING_PRIORITY, RUNNING_PRIORITY]),
        ),

        5 => {
            let resumed = tcb::resume(thread);
            count(&RESUMED, resumed.is_ok() as usize);
            resumed
        }

        _ => tcb::suspend(thread),
    };
}

/// Whether worker `index` is waiting for its turn.
fn idle(index: usize) -> bool {
    IDLE[index].load(Ordering::Relaxed)
}

/// A worker: wait for a turn on the notification in `turn`, take one step,
/// and wait again. Its generator is seeded from `seed` and its `index`.
extern "C" fn worker(index: usize, seed: usize, turn: usize) -> ! {
    let mixed = (seed as u64) ^ (index as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut rng = Rng(mixed.max(1));
    let first = FIRST.load(Ordering::Relaxed);

    loop {
        IDLE[index].store(true, Ordering::Relaxed);
        let _ = notification::wait(turn);
        IDLE[index].store(false, Ordering::Relaxed);
        count(&WORKER_RUNS, 1);

        take_turn(&mut rng, first, index);
    }
}

/// Up to `MAX_WORDS` words and `MAX_GIVES` pool capabilities, each copied
/// or moved, into `words` and `gives`; returns how many of each.
fn message(
    rng: &mut Rng,
    kinds: &Kinds,
    words: &mut [usize; MAX_WORDS],
    gives: &mut [Give; MAX_GIVES],
) -> (usize, usize) {
    let word_count = rng.below(MAX_WORDS + 1);
    for word in &mut words[..word_count] {
        *word = rng.next() as usize;
    }

    let give_count = rng.below(MAX_GIVES + 1);
    for give in &mut gives[..give_count] {
        let cptr = kinds.filled(rng);
        *give = if rng.chance(2) {
            Give::moved(cptr)
        } else {
            Give::copy(cptr)
        };
    }

    (word_count, give_count)
}

/// One worker step, on pool slots: an endpoint operation only on an
/// endpoint (sending to another kind of capability is a kernel invocation)
/// and a wait only on a notification. A step may block until another
/// thread completes it, or until what it waits on is deleted.
fn take_turn(rng: &mut Rng, first: usize, index: usize) {
    let kinds = Kinds::scan(first);
    let a = kinds.of_type(rng, object::ENDPOINT);
    let b = kinds.of_type(rng, object::REPLY);
    let n = kinds.of_type(rng, object::NOTIFICATION);

    let window = kinds.empty(rng);
    let window_count = (1 + rng.below(3)).min(first + POOL - window);
    endpoint::set_receive_window(CNODE, window, window_count);

    let mut words = [0; MAX_WORDS];
    let mut gives = [Give::copy(0); MAX_GIVES];
    let (word_count, give_count) = message(rng, &kinds, &mut words, &mut gives);
    let words = &words[..word_count];
    let gives = &gives[..give_count];

    let label = rng.pick(LABELS);
    let mut out = [0; MAX_WORDS];
    let is_endpoint = kind(a) == Some(object::ENDPOINT);
    let is_notification = kind(n) == Some(object::NOTIFICATION);

    // A received message's capabilities, or none.
    let received = |result: Result<endpoint::Received, _>| result.map(|m| m.info.extra_caps());

    let choice = rng.below(8);
    let using = match choice {
        0..=3 => a,
        4 => b,
        _ => n,
    };
    DOING[index].store(choice, Ordering::Relaxed);
    USING[index].store(using, Ordering::Relaxed);

    let result = match choice {
        0 if is_endpoint => endpoint::send(a, label, words, gives).map(|()| 0),
        1 if is_endpoint => received(endpoint::recv(a, b, &mut out)),
        2 if is_endpoint => received(endpoint::call(a, label, words, gives, &mut out)),

        3 if is_endpoint => {
            let answered = endpoint::reply_recv(a, b, label, words, gives, &mut out);
            received(answered)
        }

        4 => endpoint::reply(b, label, words, gives).map(|()| 0),
        5 if is_notification => notification::wait(n).map(|_| 0),
        6 => notification::signal(n).map(|()| 0),

        _ => {
            sys::yield_now();
            return;
        }
    };

    count(&WORKER_RUNS, 1);
    count(&STEPS_TAKEN, 1);
    if let Ok(caps) = result {
        count(&COMPLETED, 1);
        count(&RECEIVED, caps);
    }
}

/// Make a thread that runs: a thread, a CNode and an address space retyped
/// from the region into empty pool slots, configured, usually given a pool
/// endpoint as its fault handler, and resumed at `RUNNING_PRIORITY`. It
/// runs at once from address 0 and faults: to its handler, where a worker
/// may receive the fault and answer it, or, with none, it is suspended.
fn launch(rng: &mut Rng, pool: &Pool, kinds: &Kinds) {
    let empty = |&offset: &usize| kinds.of[offset].is_none();
    let mut slots = (0..POOL).filter(empty).map(|offset| pool.first + offset);
    let (Some(thread), Some(cspace), Some(vspace)) = (slots.next(), slots.next(), slots.next())
    else {
        return;
    };

    let made = [
        (object::TCB, 0, thread),
        (object::CNODE, INNER_RADIX, cspace),
        (object::PAGE_TABLE, 0, vspace),
    ];
    for (object_type, size_bits, dest) in made {
        if try_retype(pool.region, object_type, size_bits, dest, 1).is_err() {
            return;
        }
    }

    ok(
        "launch: ASID",
        vspace::assign_asid(root_task::slot::ASID_POOL, vspace),
    );
    ok(
        "launch: configure",
        tcb::configure(thread, cspace, vspace, None),
    );
    if !rng.chance(4) {
        let handler = kinds.of_type(rng, object::ENDPOINT);
        let _ = tcb::set_fault_handler(thread, Some(handler));
    }

    let priority = tcb::set_priority(thread, TCB, RUNNING_PRIORITY);
    ok("launch: priority", priority);
    ok("launch: resume", tcb::resume(thread));
    count(&RESUMED, 1);
}

/// IPC that never blocks this thread, so it can complete the workers'
/// steps: send to a waiting receiver, receive from a waiting sender or
/// caller (holding its reply object), or answer a caller.
fn without_blocking(rng: &mut Rng, kinds: &Kinds) {
    let first = kinds.first;
    let ep = kinds.of_type(rng, object::ENDPOINT);
    let reply = kinds.of_type(rng, object::REPLY);
    if kind(ep) != Some(object::ENDPOINT) {
        return;
    }

    let window = kinds.empty(rng);
    let window_count = (1 + rng.below(3)).min(first + POOL - window);
    endpoint::set_receive_window(CNODE, window, window_count);

    let mut words = [0; MAX_WORDS];
    let mut gives = [Give::copy(0); MAX_GIVES];
    let (word_count, give_count) = message(rng, kinds, &mut words, &mut gives);
    let words = &words[..word_count];
    let gives = &gives[..give_count];
    let label = rng.pick(LABELS);

    let _ = match rng.below(3) {
        0 => endpoint::nb_send(ep, label, words, gives),
        1 => endpoint::nb_recv(ep, reply, &mut []).map(drop),
        _ => endpoint::reply(reply, label, words, gives),
    };
}

/// One random operation.
fn step(rng: &mut Rng, pool: &Pool) {
    // A source, and a destination, which copies, moves and retypes need
    // empty.
    let kinds = Kinds::scan(pool.first);
    let a = pool.slot(rng);
    let b = kinds.empty(rng);

    match rng.below(21) {
        0 | 1 => retype(rng, pool, a, b),

        2 | 3 => {
            let copy = slot(b).copy_from(slot(a), rng.pick(RIGHTS));
            copied(a, b, copy.is_ok());
        }

        4 => {
            let mint = slot(b).mint_from(slot(a), rights::ALL, rng.pick(BADGES));
            copied(a, b, mint.is_ok());
        }

        5 => moved(a, b),
        6 | 7 => deleted(a),
        8 => revoked(a),
        9 => inside(rng, a, b),

        10 => {
            let _ = notification::signal(kinds.of_type(rng, object::NOTIFICATION));
            let _ = notification::poll(kinds.of_type(rng, object::NOTIFICATION));
        }

        11 => without_blocking(rng, &kinds),

        12 => frames(rng, a, b),
        13 => tables(rng, a, b),
        14 => threads(rng, &kinds),

        15..=18 => {
            let turn = pool.turns + rng.below(WORKERS);
            ok("a worker's turn", notification::signal(turn));
        }

        // Rarer: each takes about 16 KiB of the region until it is reused.
        19 => {
            if rng.chance(4) {
                launch(rng, pool, &kinds);
            }
        }

        _ => {
            if rng.below(40) == 0 {
                pool.reuse();
            }
        }
    }
}

/// `SAP_SEED`, if it was set at build time.
const fn chosen_seed() -> Option<u64> {
    let Some(text) = option_env!("SAP_SEED") else {
        return None;
    };
    let digits = text.as_bytes();
    let mut value: u64 = 0;
    let mut i = 0;
    while i < digits.len() {
        assert!(
            digits[i].is_ascii_digit(),
            "SAP_SEED must be a decimal number"
        );
        value = value * 10 + (digits[i] - b'0') as u64;
        i += 1;
    }
    Some(value)
}

/// Run every seed's operations, each from a fresh region.
pub fn operations(info: &BootInfo) {
    let base = info.empty.start + 500;
    let workers = base + 1 + POOL + REGION_PAGES;
    let pool = Pool {
        parent: untyped_at_least(info, (REGION_BITS + 1) as u8),
        region: base,
        first: base + 1,
        reuse: base + 1 + POOL,
        workers,
        turns: workers + 1,
        worker_slots: workers + 1 + WORKERS,
    };
    FIRST.store(pool.first, Ordering::Relaxed);

    // Below the workers and running pool threads, so they run first.
    ok(
        "lower this thread",
        tcb::set_priority(TCB, TCB, MAIN_PRIORITY),
    );

    let (seeds, steps): (&[u64], usize) = match chosen_seed() {
        Some(seed) => (&[seed], 10 * STEPS),
        None => (&SEEDS, STEPS),
    };

    for &seed in seeds {
        let carve = try_retype(pool.parent, object::UNTYPED, REGION_BITS, pool.region, 1);
        ok("carve the region", carve);
        SEED.store(seed as usize, Ordering::Relaxed);
        pool.start_workers(seed);

        let mut rng = Rng(seed.max(1));
        for index in 0..steps {
            STEP.store(index, Ordering::Relaxed);
            step(&mut rng, &pool);
        }

        pool.reuse();
        ok("delete the region", slot(pool.region).delete());
        ok("revoke the parent", slot(pool.parent).revoke());
        let taken = take_count(&STEPS_TAKEN);
        let completed = take_count(&COMPLETED);
        let received = take_count(&RECEIVED);
        let resumed = take_count(&RESUMED);
        println!(
            "random: seed {seed:#x}, {steps} operations ({taken} worker steps, {completed} \
             completed, {received} capabilities received; {resumed} resumes), then nothing left"
        );
    }

    ok("restore this thread", tcb::set_priority(TCB, TCB, 255));
}
