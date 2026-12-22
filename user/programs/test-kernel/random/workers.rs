//! Workers: threads that do the random IPC that blocks, each at a priority
//! of its own above the main thread's.
//!
//! A worker waits for its turn, takes one IPC step on the pool when the
//! main thread signals it (send, receive, call, reply, reply-and-receive or
//! wait, carrying capabilities into a receive window in the pool), and waits
//! again. A step may block until another worker, or the main thread, which
//! never blocks (`without_blocking`), completes it, or until what it waits
//! on is deleted.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use sap_rt::abi::object;
use sap_rt::endpoint::{self, Give};
use sap_rt::{notification, sys, tcb};

use super::Counter;
use super::pool::{Kinds, POOL, Pool, kind};
use super::rng::Rng;
use crate::support::{CNODE, TCB, make, ok, spawn_with, try_retype};

pub const WORKERS: usize = 3;

/// The slots of a worker's thread: what `spawn_with` uses.
pub const WORKER_SLOTS: usize = 6;

/// The first worker's priority; each next worker's is one more.
const WORKER_PRIORITY: usize = 200;

/// The workers' memory, in bits, and where the first one's stack and IPC
/// buffer go in this address space (each next one's, 1 GiB further).
const WORKER_BITS: usize = 17;
const WORKER_VA: usize = 0x28_0000_0000;
const WORKER_VA_STEP: usize = 0x4000_0000;

/// What a message carries: one of these labels, and at most this many words
/// (more than fit in registers) and capabilities.
const LABELS: [usize; 4] = [0, 1, 2, 7];
const MAX_WORDS: usize = 6;
const MAX_GIVES: usize = 3;

/// The names of a worker's steps, by the number `take_turn` picks.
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

/// What a worker is doing, for the main thread to check and report.
struct Activity {
    /// Whether it is waiting for its turn, not blocked in a step.
    idle: AtomicBool,
    /// Its last step, by number (`STEP_NAMES`), and the slot of the object
    /// the step used.
    step: AtomicUsize,
    using: AtomicUsize,
}

static ACTIVITY: [Activity; WORKERS] = [const {
    Activity {
        idle: AtomicBool::new(false),
        step: AtomicUsize::new(0),
        using: AtomicUsize::new(0),
    }
}; WORKERS];

/// Every return to a worker from a system call, counted so the main thread
/// can tell whether a worker ran during one of its operations.
static RUNS: AtomicUsize = AtomicUsize::new(0);

/// The first pool slot, for the workers.
static FIRST: AtomicUsize = AtomicUsize::new(0);

/// For a seed's report: steps that used an object, how many of them
/// completed, and the capabilities they received.
pub static STEPS_TAKEN: Counter = Counter::new();
pub static COMPLETED: Counter = Counter::new();
pub static RECEIVED: Counter = Counter::new();

/// How often workers have run so far, for `undisturbed`.
pub fn runs() -> usize {
    RUNS.load(Ordering::Relaxed)
}

/// Whether no worker has run since `runs` returned `before`. Deleting and
/// revoking can wake a worker, which runs at once and may fill or empty the
/// very slot whose result is about to be checked.
pub fn undisturbed(before: usize) -> bool {
    runs() == before
}

/// Whether worker `index` is waiting for its turn.
fn idle(index: usize) -> bool {
    ACTIVITY[index].idle.load(Ordering::Relaxed)
}

/// Make the workers, from memory outside the pool's region, each with its
/// own generator seeded from `seed`, and let each reach its first wait.
pub fn start(pool: &Pool, seed: u64) {
    FIRST.store(pool.first, Ordering::Relaxed);
    let carve = try_retype(pool.parent, object::UNTYPED, WORKER_BITS, pool.workers, 1);
    ok("carve the workers' memory", carve);

    for (index, activity) in ACTIVITY.iter().enumerate() {
        let turn = pool.turns + index;
        make(pool.workers, object::NOTIFICATION, turn);

        let args = [index, seed as usize, turn];
        let va = WORKER_VA + index * WORKER_VA_STEP;
        let slots = pool.worker_slots + WORKER_SLOTS * index;
        let thread = spawn_with(pool.workers, slots, va, worker, args, false);

        let priority = tcb::set_priority(thread, TCB, WORKER_PRIORITY + index);
        ok("worker priority", priority);
        activity.idle.store(false, Ordering::Relaxed);
        ok("start a worker", tcb::resume(thread));
        check!(idle(index), "worker {index} didn't reach its first wait");
    }
}

/// Check that every worker is waiting for its turn again, after the region
/// was revoked: one blocked on something made from the region had its call
/// restarted, and ran before the main thread did.
pub fn check_idle() {
    for (index, activity) in ACTIVITY.iter().enumerate() {
        check!(
            idle(index),
            "worker {index} is still blocked after revoking the region, in {} on slot {}",
            STEP_NAMES[activity.step.load(Ordering::Relaxed)],
            activity.using.load(Ordering::Relaxed)
        );
    }
}

/// A worker's thread: wait for a turn on the notification in `turn`, take
/// one step, and wait again. Its generator is seeded from `seed` and its
/// `index`.
extern "C" fn worker(index: usize, seed: usize, turn: usize) -> ! {
    let mixed = (seed as u64) ^ (index as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut rng = Rng(mixed.max(1));
    let first = FIRST.load(Ordering::Relaxed);
    let idle = &ACTIVITY[index].idle;

    loop {
        idle.store(true, Ordering::Relaxed);
        let _ = notification::wait(turn);
        idle.store(false, Ordering::Relaxed);
        RUNS.fetch_add(1, Ordering::Relaxed);

        take_turn(&mut rng, first, index);
    }
}

/// One step of worker `index`, on the pool from slot `first`: an endpoint
/// operation only on an endpoint (sending to another kind of capability is
/// a kernel invocation), and a wait only on a notification.
fn take_turn(rng: &mut Rng, first: usize, index: usize) {
    let kinds = Kinds::scan(first);
    let ep = kinds.of_type(rng, object::ENDPOINT);
    let reply = kinds.of_type(rng, object::REPLY);
    let ntfn = kinds.of_type(rng, object::NOTIFICATION);

    open_window(rng, &kinds);
    let message = Message::random(rng, &kinds);
    let (label, words, gives) = message.parts();
    let mut out = [0; MAX_WORDS];

    let is_endpoint = kind(ep) == Some(object::ENDPOINT);
    let is_notification = kind(ntfn) == Some(object::NOTIFICATION);

    let step = rng.below(STEP_NAMES.len());
    let using = match step {
        0..=3 => ep,
        4 => reply,
        _ => ntfn,
    };
    ACTIVITY[index].step.store(step, Ordering::Relaxed);
    ACTIVITY[index].using.store(using, Ordering::Relaxed);

    // How many capabilities a step received.
    let received = |result: Result<endpoint::Received, _>| result.map(|m| m.info.extra_caps());

    let result = match step {
        0 if is_endpoint => endpoint::send(ep, label, words, gives).map(|()| 0),
        1 if is_endpoint => received(endpoint::recv(ep, reply, &mut out)),
        2 if is_endpoint => received(endpoint::call(ep, label, words, gives, &mut out)),

        3 if is_endpoint => {
            let answered = endpoint::reply_recv(ep, reply, label, words, gives, &mut out);
            received(answered)
        }

        4 => endpoint::reply(reply, label, words, gives).map(|()| 0),
        5 if is_notification => notification::wait(ntfn).map(|_| 0),
        6 => notification::signal(ntfn).map(|()| 0),

        _ => {
            sys::yield_now();
            return;
        }
    };

    RUNS.fetch_add(1, Ordering::Relaxed);
    STEPS_TAKEN.add(1);
    if let Ok(caps) = result {
        COMPLETED.add(1);
        RECEIVED.add(caps);
    }
}

/// IPC by the main thread that never blocks it, so it can complete the
/// workers' steps: send to a waiting receiver, receive from a waiting sender
/// or caller (holding its reply object), or answer a caller.
pub fn without_blocking(rng: &mut Rng, kinds: &Kinds) {
    let ep = kinds.of_type(rng, object::ENDPOINT);
    let reply = kinds.of_type(rng, object::REPLY);
    if kind(ep) != Some(object::ENDPOINT) {
        return;
    }

    open_window(rng, kinds);
    let message = Message::random(rng, kinds);
    let (label, words, gives) = message.parts();

    let _ = match rng.below(3) {
        0 => endpoint::nb_send(ep, label, words, gives),
        1 => endpoint::nb_recv(ep, reply, &mut []).map(drop),
        _ => endpoint::reply(reply, label, words, gives),
    };
}

/// Let this thread's next receives put capabilities in up to three pool
/// slots, from one that is probably empty.
fn open_window(rng: &mut Rng, kinds: &Kinds) {
    let start = kinds.empty(rng);
    let room = kinds.first + POOL - start;
    let count = (1 + rng.below(3)).min(room);
    endpoint::set_receive_window(CNODE, start, count);
}

/// A message to send: a label, words, and pool capabilities, each copied or
/// moved.
struct Message {
    label: usize,
    words: [usize; MAX_WORDS],
    word_count: usize,
    gives: [Give; MAX_GIVES],
    give_count: usize,
}

impl Message {
    fn random(rng: &mut Rng, kinds: &Kinds) -> Message {
        let mut words = [0; MAX_WORDS];
        let word_count = rng.below(MAX_WORDS + 1);
        for word in &mut words[..word_count] {
            *word = rng.next() as usize;
        }

        let mut gives = [Give::copy(0); MAX_GIVES];
        let give_count = rng.below(MAX_GIVES + 1);
        for give in &mut gives[..give_count] {
            let cptr = kinds.filled(rng);
            *give = if rng.chance(2) {
                Give::moved(cptr)
            } else {
                Give::copy(cptr)
            };
        }

        Message {
            label: rng.pick(LABELS),
            words,
            word_count,
            gives,
            give_count,
        }
    }

    /// Its label, words and capabilities, as the endpoint calls take them.
    fn parts(&self) -> (usize, &[usize], &[Give]) {
        let words = &self.words[..self.word_count];
        let gives = &self.gives[..self.give_count];
        (self.label, words, gives)
    }
}
