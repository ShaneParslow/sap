//! Workers: threads that do the random IPC that blocks, each at a priority
//! of its own above the main thread's.
//!
//! A worker waits for its turn, takes one IPC step on the pool when the
//! main thread signals it (send, receive, call, reply, reply-and-receive or
//! wait, carrying capabilities into a receive window in the pool), and waits
//! again. A step may block until another worker, or the main thread, which
//! never blocks (`without_blocking`), completes it, or until what it waits
//! on is deleted.
//!
//! Or they run on other CPUs, at the same time as the main thread
//! (`are_beside`). Then nothing says when they are done with a step, and what
//! they do to the pool can happen at any time. So that the main thread can
//! still tell what it invokes, they only take capabilities out of the pool:
//! what they receive goes to slots of their own, from where the main thread
//! puts it in the pool (`disturb`). They take many steps a turn, most of them
//! such that don't block, so that they are busy while the main thread is.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use sap_rt::abi::object;
use sap_rt::endpoint::{self, Give};
use sap_rt::{notification, sys, tcb};

use super::Counter;
use super::pool::{Kinds, POOL, Pool, kind};
use super::rng::Rng;
use crate::support::{SPAWN_SLOTS, TCB, addresses, make, ok, slot, spawn_with, try_retype};

pub const WORKERS: usize = 3;

/// The first worker's priority; each next worker's is one more.
const WORKER_PRIORITY: usize = 200;

/// The workers' memory, in bits.
const WORKER_BITS: usize = 17;

/// What a message carries: one of these labels, and at most this many words
/// (more than fit in registers) and capabilities.
const LABELS: [usize; 4] = [0, 1, 2, 7];
const MAX_WORDS: usize = 6;
pub const MAX_GIVES: usize = 3;

/// How long to wait for a worker on another CPU to end a step that nothing keeps
/// it from ending, in the machine's time: seconds, on every machine there is.
const LONGEST_STEP: u64 = 100_000_000;

/// How many steps a worker on another CPU takes a turn.
const STEPS_BESIDE: usize = 32;

/// The names of a worker's steps, by the number `take_step` picks.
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

/// The first pool slot, and the first of those for what they receive on other
/// CPUs, for the workers.
static FIRST: AtomicUsize = AtomicUsize::new(0);
static ARRIVALS: AtomicUsize = AtomicUsize::new(0);

/// Whether they run on other CPUs.
static ARE_BESIDE: AtomicBool = AtomicBool::new(false);

/// For a seed's report: steps that used an object, how many of them
/// completed, and the capabilities they received.
pub static STEPS_TAKEN: Counter = Counter::new();
pub static COMPLETED: Counter = Counter::new();
pub static RECEIVED: Counter = Counter::new();

/// The same, of steps on other CPUs that couldn't block.
pub static WITHOUT_BLOCKING: Counter = Counter::new();

/// From the next `start` on, have the workers run on other CPUs.
pub fn put_beside() {
    ARE_BESIDE.store(true, Ordering::Relaxed);
}

/// Whether the workers run on other CPUs than the main thread, at any time.
pub fn are_beside() -> bool {
    ARE_BESIDE.load(Ordering::Relaxed)
}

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

/// Whether worker `index` is waiting for its turn, or, on another CPU, soon will
/// be.
fn becomes_idle(index: usize) -> bool {
    let end = sys::time() + LONGEST_STEP;
    while are_beside() && !idle(index) && sys::time() < end {
        core::hint::spin_loop();
    }
    idle(index)
}

/// Make the workers, from memory outside the pool's region, each with its
/// own generator seeded from `seed`, and let each reach its first wait.
pub fn start(pool: &Pool, seed: u64) {
    FIRST.store(pool.first, Ordering::Relaxed);
    ARRIVALS.store(pool.arrivals, Ordering::Relaxed);
    let carve = try_retype(pool.parent, object::UNTYPED, WORKER_BITS, pool.workers, 1);
    ok("carve the workers' memory", carve);

    for (index, activity) in ACTIVITY.iter().enumerate() {
        let turn = pool.turns + index;
        make(pool.workers, object::NOTIFICATION, turn);

        let args = [index, seed as usize, turn];
        let slots = pool.worker_slots + SPAWN_SLOTS * index;
        let thread = spawn_with(pool.workers, slots, addresses(index), worker, args, false);

        let priority = tcb::set_priority(thread, TCB, WORKER_PRIORITY + index);
        ok("worker priority", priority);
        if are_beside() {
            let cpu = 1 + index % (pool.cpus - 1);
            ok("place a worker", tcb::set_cpu(thread, cpu));
        }
        activity.idle.store(false, Ordering::Relaxed);
        ok("start a worker", tcb::resume(thread));
        let has_started = becomes_idle(index);
        check!(has_started, "worker {index} didn't reach its first wait");
    }
}

/// Check that every worker is waiting for its turn again, after the region
/// was revoked: one blocked on something made from the region had its call
/// restarted, and ran before the main thread did.
pub fn check_idle() {
    for (index, activity) in ACTIVITY.iter().enumerate() {
        check!(
            becomes_idle(index),
            "worker {index} is still blocked after revoking the region, in {} on slot {}",
            STEP_NAMES[activity.step.load(Ordering::Relaxed)],
            activity.using.load(Ordering::Relaxed)
        );
    }
}

/// While the workers run on other CPUs: move one of them to any CPU, whatever it
/// is doing, or something that one received to `dest` in the pool.
pub fn disturb(rng: &mut Rng, pool: &Pool, dest: usize) {
    if rng.chance(2) {
        let thread = pool.worker_slots + SPAWN_SLOTS * rng.below(WORKERS);
        let moved = tcb::set_cpu(thread, rng.below(pool.cpus));
        ok("move a worker", moved);
    } else {
        let arrival = pool.arrivals + rng.below(WORKERS * MAX_GIVES);
        let _ = slot(dest).move_from(slot(arrival));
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

        if !are_beside() {
            take_step(&mut rng, first, index);
            continue;
        }
        for _ in 0..STEPS_BESIDE {
            if rng.chance(8) {
                take_step(&mut rng, first, index);
            } else {
                without_blocking(&mut rng, &Kinds::scan(first), Some(index));
                WITHOUT_BLOCKING.add(1);
            }
        }
    }
}

/// One step of worker `index`, on the pool from slot `first`: an endpoint
/// operation only on an endpoint (sending to another kind of capability is
/// a kernel invocation), and a wait only on a notification.
fn take_step(rng: &mut Rng, first: usize, index: usize) {
    let kinds = Kinds::scan(first);
    let ep = kinds.of_type(rng, object::ENDPOINT);
    let reply = kinds.of_type(rng, object::REPLY);
    let ntfn = kinds.of_type(rng, object::NOTIFICATION);

    open_window(rng, &kinds, Some(index));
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

/// IPC that never blocks, by worker `worker` or, if none, the main thread, so
/// that it can complete the workers' steps: send to a waiting receiver, receive from a waiting sender
/// or caller (holding its reply object), or answer a caller.
pub fn without_blocking(rng: &mut Rng, kinds: &Kinds, worker: Option<usize>) {
    let ep = kinds.of_type(rng, object::ENDPOINT);
    let reply = kinds.of_type(rng, object::REPLY);
    if kind(ep) != Some(object::ENDPOINT) {
        return;
    }

    open_window(rng, kinds, worker);
    let message = Message::random(rng, kinds);
    let (label, words, gives) = message.parts();

    let _ = match rng.below(3) {
        0 => endpoint::nb_send(ep, label, words, gives),
        1 => endpoint::nb_recv(ep, reply, &mut []).map(drop),
        _ => endpoint::reply(reply, label, words, gives),
    };
}

/// Let the next receives of this thread, worker `worker` or, if none, the main
/// one, put capabilities in up to three pool slots, from one that is probably
/// empty; or in the worker's own slots, if it is on another CPU.
fn open_window(rng: &mut Rng, kinds: &Kinds, worker: Option<usize>) {
    if let Some(index) = worker
        && are_beside()
    {
        let own = ARRIVALS.load(Ordering::Relaxed) + index * MAX_GIVES;
        endpoint::set_receive_window(slot(own), MAX_GIVES);
        return;
    }

    let start = kinds.empty(rng);
    let room = kinds.first + POOL - start;
    let count = (1 + rng.below(3)).min(room);
    endpoint::set_receive_window(slot(start), count);
}

/// A message to send: a label, words, and pool capabilities, each copied or
/// moved.
struct Message {
    label: usize,
    words: [u64; MAX_WORDS],
    word_count: usize,
    gives: [Give; MAX_GIVES],
    give_count: usize,
}

impl Message {
    fn random(rng: &mut Rng, kinds: &Kinds) -> Message {
        let mut words = [0; MAX_WORDS];
        let word_count = rng.below(MAX_WORDS + 1);
        for word in &mut words[..word_count] {
            *word = rng.next();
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
    fn parts(&self) -> (usize, &[u64], &[Give]) {
        let words = &self.words[..self.word_count];
        let gives = &self.gives[..self.give_count];
        (self.label, words, gives)
    }
}
