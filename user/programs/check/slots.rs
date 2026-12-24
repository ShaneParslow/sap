//! The runtime's slot allocator (`sap_rt::slots`): more slots than the program
//! started with, in CNodes it adds and gives back.

use alloc::vec::Vec;

use sap_process::process_slot;
use sap_rt::abi::{object, rights};
use sap_rt::{account, endpoint, notification, println, slots, tcb, untyped};

use crate::rt::{SPAWN_SLOTS, spawn};
use crate::{Env, expect, slot, untyped_at_least};

/// More slots than a program's first CNode has, 4096, and than the first one
/// added.
const MANY: usize = 6000;

/// The addresses of a thread's stack and IPC buffer, used nowhere else.
const THREAD: usize = 0x0f_0000_0000;

/// Signal the notification in slot `signals`.
extern "C" fn signaller(signals: usize, me: usize, _: usize) -> ! {
    let _ = notification::signal(signals);
    loop {
        let _ = tcb::suspend(me);
    }
}

/// Take more slots than there are, use them in every way a slot is used, and
/// give them back, with the memory they took.
pub fn check_slots(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let region = untyped_at_least(info, 18);
    let event = slots::alloc().expect("slot");
    let made = untyped::retype(region, object::NOTIFICATION, 0, slot(event), 1);
    expect("a notification", made, Ok(()));

    // Room for the numbers first, so that the heap doesn't grow in between.
    let mut taken: Vec<usize> = Vec::with_capacity(MANY);
    let (before, slots_before) = (used(), slots::count());
    let in_use = slots::in_use();
    for _ in 0..MANY {
        let number = slots::alloc().expect("a program can have more slots");
        let copy = slot(number).copy_from(slot(event), rights::ALL);
        expect("fill it", copy, Ok(()));
        taken.push(number);
    }
    assert!(slots::count() > slots_before, "it has more slots");
    assert!(used() > before, "which its account pays for");
    let last = *taken.last().expect("many");
    assert!(last > slots_before, "the last is in a CNode that was added");

    // Every number has a slot of its own.
    let filled = taken.iter().all(|&number| slot(number).identify().is_ok());
    assert!(filled, "each still has what was put in it");
    let mut numbers = taken.clone();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), MANY, "each slot was handed out once");

    use_added(region, last, event);

    // All but one free: the CNode of that one stays, and it with it.
    for &number in &taken {
        if number != last {
            expect("empty it", slot(number).delete(), Ok(()));
            slots::free(number);
        }
    }
    assert!(slots::count() > slots_before, "one in use keeps its CNode");
    expect("signal by it", notification::signal(last), Ok(()));
    expect("it arrives", notification::wait(event).map(drop), Ok(()));
    expect("empty it", slot(last).delete(), Ok(()));
    slots::free(last);
    assert_eq!(slots::count(), slots_before, "the CNodes added are gone");
    assert_eq!(used(), before, "and their memory is back");

    // Again and again, across the point where one is added, and the most there
    // can be in a row.
    for count in [1, 256, 1000, 4096] {
        for _ in 0..20 {
            let first = slots::alloc_range(count).expect("a run of slots");
            let copy = slot(first + count - 1).copy_from(slot(event), rights::ALL);
            expect("fill the last", copy, Ok(()));
            expect("empty it", slot(first + count - 1).delete(), Ok(()));
            slots::free_range(first, count);
        }
    }
    assert_eq!(slots::alloc_range(4097), None, "longer than any CNode");
    assert_eq!(used(), before, "nothing is left");
    assert_eq!(slots::in_use(), in_use, "no slot is lost");

    take_nearly_all();
    assert_eq!(slots::count(), slots_before, "what it added is gone");

    expect("revoke", slot(region).revoke(), Ok(()));
    slots::free(event);
    println!("a program gets more slots as it needs them, and gives them back ({MANY} at once)");
}

/// Take a range that leaves one slot free, too few to add a CNode with, and more after it.
fn take_nearly_all() {
    /// How many are free before, enough that none is added yet.
    const FREE: usize = 20;

    let mut taken: Vec<usize> = Vec::with_capacity(slots::count());
    while slots::count() - slots::in_use() > FREE {
        taken.push(slots::alloc().expect("slot"));
    }
    let range = slots::alloc_range(FREE - 1).expect("a range");
    for _ in 0..FREE {
        taken.push(slots::alloc().expect("there are more after it"));
    }

    taken.into_iter().for_each(slots::free);
    slots::free_range(range, FREE - 1);
}

/// Use `number`, a slot in an added CNode that has a capability to the
/// notification `event`, and other slots there, as a program uses any slot: to
/// make objects in, to receive capabilities in, and from another thread.
fn use_added(region: usize, number: usize, event: usize) {
    let thread_slots = slots::alloc_range(SPAWN_SLOTS).expect("slots");
    assert!(thread_slots > 4096, "these are in an added CNode too");
    let args = [number, thread_slots, 0];
    spawn(region, thread_slots, THREAD, signaller, args);
    let signal = notification::wait(event);
    expect("another thread uses it", signal.map(drop), Ok(()));

    let received = slots::alloc().expect("slot");
    let page = account::allocate(process_slot::ACCOUNT, 12, slot(received));
    let page = page.expect("a chunk arrives in it");
    let released = account::release(process_slot::ACCOUNT, page.id);
    released.expect("and goes again");
    let (window, count) = endpoint::receive_window();
    assert_eq!((window.index, count), (0, 0), "the thread's own window");

    slots::free(received);
    for index in thread_slots..thread_slots + SPAWN_SLOTS {
        expect("empty it", slot(index).delete(), Ok(()));
    }
    slots::free_range(thread_slots, SPAWN_SLOTS);
}
