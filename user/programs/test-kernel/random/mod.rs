//! Random operations: sequences of kernel calls nobody would write by hand,
//! from a seeded generator, on a pool of slots and an untyped region.
//! `operations` is one of the kernel's tests (`crate::sap_main`).
//!
//! This thread retypes, copies, mints, moves, deletes and revokes
//! capabilities, also inside CNodes the pool holds (`caps`; a CNode may hold
//! its own capability); maps frames and page tables; signals, and sends and
//! receives without blocking; arms timers (`timers`); and configures, resumes,
//! suspends and moves threads between CPUs (`threads`). Workers, threads at
//! priorities above this one's, do the IPC that blocks (`workers`).
//!
//! Each operation's result is checked where it is cheap to know: a slot a
//! copy or retype filled holds the right type, a move empties its source, a
//! delete empties its slot, a revoke keeps its own capability. Run under
//! the audit (`cargo run --profile audit --features audit`), the kernel must
//! also stay consistent after each. Every capability in the pool derives
//! from the region, so after revoking it every pool slot must be empty,
//! every worker must be back waiting for its turn (nothing it blocked on is
//! left), and the whole region must be reusable: the leak check
//! (`Pool::reuse`).
//!
//! The seeds are fixed, and as long as all threads are on one CPU, which one
//! runs never depends on the timer (priorities are distinct), so a failure
//! reproduces. `SAP_SEED=<number>` at build time runs that seed alone, for
//! longer. If there are other CPUs, each seed runs once more with the workers
//! on those (`workers::are_beside`), and what happens then differs each time.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_rt::abi::object;
use sap_rt::abi::root_task::BootInfo;
use sap_rt::{notification, println, tcb};

use crate::support::{TCB, ok};

/// The current seed and step, for failure messages.
static SEED: AtomicUsize = AtomicUsize::new(0);
static STEP: AtomicUsize = AtomicUsize::new(0);

/// Check `condition`, naming the seed and step if it fails.
macro_rules! check {
    ($condition:expr, $($message:tt)+) => {
        assert!(
            $condition,
            "random: seed {:#x}, step {}: {}",
            $crate::random::SEED.load(core::sync::atomic::Ordering::Relaxed),
            $crate::random::STEP.load(core::sync::atomic::Ordering::Relaxed),
            format_args!($($message)+)
        )
    };
}

// After `check!`, which they use.
mod caps;
mod pool;
mod rng;
mod threads;
mod timers;
mod workers;

use pool::{Kinds, Pool};
use rng::Rng;
use workers::WORKERS;

/// The seeds run, and how many operations each makes.
const SEEDS: [u64; 4] = [1, 2, 0x5a9_cafe, 0xdead_beef];
const STEPS: usize = 2500;

/// This thread's priority while the operations run: below the workers' and
/// running pool threads', so they run first.
const MAIN_PRIORITY: usize = 100;

/// Something a seed's operations did, counted for its report.
struct Counter(AtomicUsize);

impl Counter {
    const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    fn add(&self, n: usize) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    /// The count, which starts again from 0.
    fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }
}

/// Run every seed's operations, each from a fresh region.
pub fn operations(info: &BootInfo) {
    let pool = Pool::new(info);
    let lowered = tcb::set_priority(TCB, TCB, MAIN_PRIORITY);
    ok("lower this thread", lowered);

    let (seeds, steps): (&[u64], usize) = match chosen_seed() {
        Some(seed) => (&[seed], 10 * STEPS),
        None => (&SEEDS, STEPS),
    };
    for &seed in seeds {
        run(&pool, seed, steps);
    }
    if info.cpus > 1 {
        workers::put_beside();
        for &seed in seeds {
            run(&pool, seed, steps);
        }
    }

    ok("restore this thread", tcb::set_priority(TCB, TCB, 255));
}

/// Run `steps` operations picked from `seed`, then check nothing is left,
/// and report.
fn run(pool: &Pool, seed: u64, steps: usize) {
    SEED.store(seed as usize, Ordering::Relaxed);
    pool.carve();
    workers::start(pool, seed);

    let mut rng = Rng(seed.max(1));
    for index in 0..steps {
        STEP.store(index, Ordering::Relaxed);
        step(&mut rng, pool);
    }

    pool.reuse();
    pool.end();

    let taken = workers::STEPS_TAKEN.take();
    let completed = workers::COMPLETED.take();
    let received = workers::RECEIVED.take();
    let resumed = threads::RESUMED.take();
    let others = workers::WITHOUT_BLOCKING.take();
    let place = if workers::are_beside() {
        "on other CPUs, "
    } else {
        ""
    };
    println!(
        "random: {place}seed {seed:#x}, {steps} operations ({taken} worker steps, {completed} \
         completed, {received} capabilities received; {others} steps without blocking; \
         {resumed} resumes), then nothing left"
    );
}

/// One random operation.
fn step(rng: &mut Rng, pool: &Pool) {
    let kinds = Kinds::scan(pool.first);
    let any = pool.slot(rng);
    // Copies, moves and retypes need an empty slot to put their result in.
    let empty = kinds.empty(rng);

    match rng.below(24) {
        0 | 1 => caps::retype(rng, pool, any, empty),
        2 | 3 => caps::copy(rng, any, empty),
        4 => caps::mint(rng, any, empty),
        5 => caps::relocate(any, empty),
        6 | 7 => caps::delete(any),
        8 => caps::revoke(any),
        9 => caps::inside(rng, any, empty),

        10 => {
            let _ = notification::signal(kinds.of_type(rng, object::NOTIFICATION));
            let _ = notification::poll(kinds.of_type(rng, object::NOTIFICATION));
        }

        11 => workers::without_blocking(rng, &kinds, None),
        12 => caps::frame(rng, any, empty),
        13 => caps::page_table(rng, any, empty),
        14 => threads::change(rng, pool, &kinds),

        15..=18 => {
            let turn = pool.turns + rng.below(WORKERS);
            ok("a worker's turn", notification::signal(turn));
        }

        // Rarer: each takes about 16 KiB of the region until it is reused.
        19 => {
            if rng.chance(4) {
                threads::launch(rng, pool, &kinds);
            }
        }

        20 | 21 => timers::change(rng, &kinds),

        22 => {
            if workers::are_beside() {
                workers::disturb(rng, pool, empty);
            }
        }

        _ => {
            if rng.chance(40) {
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
