//! How many threads there are to load. A source that never answers keeps a thread waiting
//! until the component it is for is stopped, so there are always some that don't wait for
//! one: whoever is about to wait has another started if there are too few. They are
//! never ended, as the next sources that are slow need them again.

use alloc::boxed::Box;
use alloc::sync::Arc;

use sap_rt::println;
use sap_rt::threads::Threads;

use crate::source;
use crate::worker::{Shared, Worker};

/// How many threads there are that don't wait for a source.
/// TODO: one for each core, once the kernel runs on several and says how many.
const READY: usize = 2;

/// Where the stacks of the threads are, and how large each is.
const STACKS: usize = 0x3c_0000_0000;
const STACK_PAGES: usize = 8;
/// The priority that all threads have, which the root task gave the first.
const PRIORITY: usize = 255;

/// Where the threads fill pages, one page each.
pub const SCRATCH: usize = 0x38_0000_0000;
const PAGE: usize = 4096;

/// Where the threads read images, `source::ADDRESSES` for each.
const SOURCES: usize = 0x10_0000_0000;
/// As many threads as there are addresses for. If all of them wait, what is to be loaded
/// next waits too.
const MOST: usize = (SCRATCH - SOURCES) / source::ADDRESSES;

/// The loader's threads.
pub struct Pool {
    threads: Threads,
    /// How many there are, with the one the loader starts with, and how many of them wait
    /// for a source.
    count: usize,
    waiting: usize,
}

impl Pool {
    pub const fn new() -> Pool {
        Pool {
            threads: Threads::new(STACKS, STACK_PAGES, PRIORITY),
            count: 0,
            waiting: 0,
        }
    }
}

/// The worker for one more thread.
fn worker(pool: &mut Pool, shared: &Arc<Shared>) -> Worker {
    let number = pool.count;
    pool.count += 1;
    Worker::new(
        shared.clone(),
        SCRATCH + number * PAGE,
        SOURCES + number * source::ADDRESSES,
    )
}

/// Start the threads that the loader begins with but for this one: what this one does.
pub fn start(shared: &Arc<Shared>) -> Worker {
    let pool = &mut *shared.pool.lock();
    let first = worker(pool, shared);
    keep_ready(pool, shared);
    first
}

/// Have `wait` wait for a source.
pub fn while_waiting<R>(shared: &Arc<Shared>, wait: impl FnOnce() -> R) -> R {
    {
        let pool = &mut *shared.pool.lock();
        pool.waiting += 1;
        keep_ready(pool, shared);
    }
    let done = wait();
    shared.pool.lock().waiting -= 1;
    done
}

/// Start threads until enough of them don't wait for a source, if that is possible.
fn keep_ready(pool: &mut Pool, shared: &Arc<Shared>) {
    while pool.count - pool.waiting < READY && pool.count < MOST {
        let another = worker(pool, shared);
        let started = pool.threads.start(Box::new(move || another.run()));
        if let Err(error) = started {
            pool.count -= 1;
            println!("loader: no other thread: {error:?}");
            return;
        }
    }
}
