//! The runtime's threads, the queues between them, and its pools of kernel objects
//! (`sap_rt::{threads, queue, objects}`).

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use sap_rt::abi::object;
use sap_rt::objects::Pool;
use sap_rt::queue::Queue;
use sap_rt::threads::Threads;
use sap_rt::{notification, println};

/// Where the threads' stacks are, used for nothing else.
const STACKS: usize = 0x10_0000_0000;

/// More than one page has room for.
const OBJECTS: usize = 200;

const THREADS: usize = 3;
const ITEMS: usize = 1000;

/// Have several threads take numbers from one queue and put their squares in another.
pub fn check_threads() {
    let mut pool = Pool::new(object::NOTIFICATION);
    check_pool(&mut pool);

    let mut notification = || pool.take().expect("a notification");
    let (added, answered) = (notification(), notification());
    let numbers = Arc::new(Queue::new(added, notification()));
    let squares = Arc::new(Queue::new(answered, notification()));

    // It has the priority of the program, whose maximum is as high.
    let mut threads = Threads::new(STACKS, 4, 255);
    for _ in 0..THREADS {
        let (from, to) = (numbers.clone(), squares.clone());
        let work = move || -> ! {
            loop {
                let number: usize = from.take(added);
                to.add(number * number);
            }
        };
        threads.start(Box::new(work)).expect("a thread");
    }
    assert_eq!(threads.started(), THREADS);

    for number in 0..ITEMS {
        numbers.add(number);
    }
    let mut got: Vec<usize> = (0..ITEMS).map(|_| squares.take(answered)).collect();
    got.sort_unstable();
    assert!(got.into_iter().eq((0..ITEMS).map(|n| n * n)), "each once");
    assert_eq!(numbers.try_take(), None);
    assert_eq!(squares.try_take(), None);
    println!("{THREADS} threads took {ITEMS} numbers from a queue, each once");
}

/// Take many objects, each one of its own, and get the same again after giving them back.
fn check_pool(pool: &mut Pool) {
    let mut taken: Vec<usize> = (0..OBJECTS)
        .map(|_| pool.take().expect("an object"))
        .collect();
    for &one in &taken {
        assert_eq!(notification::poll(one), Ok(None), "nobody signalled it");
        notification::signal(one).expect("signal");
    }
    for &one in &taken {
        let is_signalled = notification::poll(one).expect("poll").is_some();
        assert!(is_signalled, "each has a signal of its own");
        pool.give_back(one);
    }

    let mut again: Vec<usize> = (0..OBJECTS)
        .map(|_| pool.take().expect("an object"))
        .collect();
    again.iter().for_each(|&one| pool.give_back(one));
    taken.sort_unstable();
    again.sort_unstable();
    assert_eq!(taken, again, "none was made while there were spare ones");
}
