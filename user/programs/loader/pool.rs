//! How many threads there are to load. A source that never answers keeps a thread waiting
//! until the component it is for is stopped, so there are always some that don't wait for
//! one: whoever is about to wait has another started if there are too few. They are
//! never ended, as the next sources that are slow need them again.

use alloc::boxed::Box;
use alloc::sync::Arc;

use sap_rt::println;
use sap_rt::threads::Threads;

use crate::worker::{Shared, Worker};

/// How many threads there are that don't wait for a source.
/// TODO: one for each core, once the kernel runs on several and says how many.
const READY: usize = 2;

/// How large the stacks of the threads are.
const STACK_PAGES: usize = 8;
/// The priority that all threads have, which the root task gave the first.
const PRIORITY: usize = 255;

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
            threads: Threads::new(STACK_PAGES, PRIORITY),
            count: 0,
            waiting: 0,
        }
    }
}

/// Start the threads that the loader begins with but for this one: what this one does.
pub fn start(shared: &Arc<Shared>) -> Worker {
    let pool = &mut *shared.pool.lock();
    let first = Worker::new(shared.clone()).expect("loader: a slot and an address");
    pool.count += 1;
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

/// Start threads until enough of them don't wait for a source, if the loader has what they
/// take. If all of them wait, what is to be loaded next waits too.
fn keep_ready(pool: &mut Pool, shared: &Arc<Shared>) {
    while pool.count - pool.waiting < READY {
        let Some(another) = Worker::new(shared.clone()) else {
            println!("loader: no slot or address for another thread");
            return;
        };
        let started = pool.threads.start(Box::new(move || another.run()));
        if let Err(error) = started {
            println!("loader: no other thread: {error:?}");
            return;
        }
        pool.count += 1;
    }
}
