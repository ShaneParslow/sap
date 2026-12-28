//! The runtime (sap-rt): its heap and mutexes.

use crate::{Env, expect, slot, untyped_at_least};
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::sync::atomic::{AtomicUsize, Ordering};
use sap_process::process_slot;
use sap_rt::abi::{object, reg, rights};
use sap_rt::addresses::Addresses;
use sap_rt::{
    account, heap, mapping, notification, println, slots, startup, sync, sys, tcb, untyped,
};

/// How many slots `spawn` uses.
pub const SPAWN_SLOTS: usize = 3;

/// Start a thread in this address space at `entry(args)`, with a 4 KiB stack and an IPC
/// buffer. Uses `SPAWN_SLOTS` slots from `slots` and memory from `untyped`. Returns where
/// the stack and the buffer are mapped, to be kept for as long as they are.
pub fn spawn(
    untyped: usize,
    slots: usize,
    entry: extern "C" fn(usize, usize, usize) -> !,
    args: [usize; 3],
) -> Addresses {
    let (thread, frames) = (slots, slots + 1);
    let rw = rights::READ | rights::WRITE;
    let made = untyped::retype(untyped, object::TCB, 0, slot(thread), 1);
    expect("spawn: tcb", made, Ok(()));
    let made = untyped::retype(untyped, object::FRAME_4K, 0, slot(frames), 2);
    expect("spawn: frames", made, Ok(()));

    // An address that nothing is mapped at is below each.
    let place = Addresses::new(4).expect("spawn: addresses");
    let (stack, stack_top, buffer) = (place.page(1), place.page(2), place.page(3));
    expect("spawn: stack", mapping::map(frames, stack, rw), Ok(()));
    expect(
        "spawn: buffer",
        mapping::map(frames + 1, buffer, rw),
        Ok(()),
    );

    let me = process_slot::VSPACE;
    expect(
        "spawn: configure",
        tcb::configure(thread, process_slot::CNODE, me, Some((frames + 1, buffer))),
        Ok(()),
    );
    expect(
        "spawn: priority",
        tcb::set_priority(thread, process_slot::TCB, startup::priority()),
        Ok(()),
    );

    let mut regs = [0; reg::COUNT];
    regs[reg::PC] = (entry as *const ()).addr();
    regs[reg::SP] = stack_top;
    regs[reg::TP] = buffer;
    regs[reg::A0..reg::A0 + 3].copy_from_slice(&args);
    expect(
        "spawn: registers",
        tcb::write_registers(thread, true, &regs),
        Ok(()),
    );
    place
}

const HEAP_ROUNDS: usize = 40_000;
static HEAP_SUMS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// Allocate and free vectors of varying length, and record their total.
extern "C" fn heap_worker(which: usize, done: usize, me: usize) -> ! {
    let mut total = 0;
    for i in 0..HEAP_ROUNDS {
        let v: Vec<usize> = core::hint::black_box((0..i % 64 + 1).map(|k| k + which).collect());
        total += v.iter().sum::<usize>();
    }
    HEAP_SUMS[which].store(total, Ordering::Relaxed);
    let _ = notification::signal(done);
    loop {
        let _ = tcb::suspend(me);
    }
}

static HANDOFF: sync::Mutex<usize> = sync::Mutex::new(0);

/// Take `HANDOFF` (sleeping while the main thread holds it), set it, and say so.
extern "C" fn handoff_worker(done: usize, me: usize, _: usize) -> ! {
    *HANDOFF.lock() = 7;
    let _ = notification::signal(done);
    loop {
        let _ = tcb::suspend(me);
    }
}

/// The heap: nothing mapped before the first allocation, growth across page
/// tables and chunks of the account, charged to it, alignment, reuse of
/// freed memory, and two threads allocating at once through the heap's
/// lock.
pub fn check_heap(info: &Env) {
    assert_eq!(
        heap::mapped(),
        0,
        "nothing should be mapped before the first allocation"
    );
    let before = account::usage(info.account).expect("check's account").used;
    // black_box: the compiler may otherwise remove an allocation it sees
    // freed unused.
    let boxed = core::hint::black_box(Box::new(41usize));
    assert_eq!(*boxed + 1, 42);
    let first = heap::mapped();
    assert!(
        first >= 32 * 1024 && first % 4096 == 0,
        "the first growth should map what the runtime's first chunk has left"
    );
    let slots_in_use = slots::in_use();

    // About 2.3 MiB: more than one level-0 page table covers.
    let big: Vec<u64> = core::hint::black_box((0..300_000).collect());
    assert_eq!(big.iter().sum::<u64>(), 300_000 * 299_999 / 2);
    assert!(
        heap::mapped() > 2 << 20,
        "the heap should have grown past 2 MiB"
    );
    // Its pages' capabilities are in CNodes of the heap's own, of which this
    // needed a few.
    let taken = slots::in_use() - slots_in_use;
    assert!(taken < 16, "the heap took {taken} of the program's slots");
    let charged = account::usage(info.account).expect("check's account").used - before;
    assert!(
        charged >= heap::mapped() as u64 - 64 * 1024,
        "the heap's growth is charged to the account ({charged} bytes)"
    );
    let layout = Layout::from_size_align(100, 4096).unwrap();
    // SAFETY: a non-zero size; freed with the same layout.
    let aligned = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
    assert!(
        !aligned.is_null() && aligned.addr() % 4096 == 0,
        "a page-aligned allocation"
    );
    // SAFETY: allocated above with this layout.
    unsafe { alloc::alloc::dealloc(aligned, layout) };
    assert_eq!(format!("{} and {}", "text", 2), "text and 2");
    let grown = heap::mapped();
    drop(big);
    let again: Vec<usize> = core::hint::black_box((0..300_000).collect());
    assert_eq!(heap::mapped(), grown, "freed memory should be reused");
    drop(again);

    // Growing often, a chunk of the account each time, takes no more slots than
    // growing once. What doesn't fit the account is refused, and costs nothing.
    let slots_in_use = slots::in_use();
    let blocks: Vec<Vec<u8>> = (0..60).map(|_| Vec::with_capacity(100 * 1024)).collect();
    core::hint::black_box(&blocks);
    assert!(heap::mapped() > grown + (2 << 20), "it grew many times");
    let taken = slots::in_use() - slots_in_use;
    assert!(taken <= 6, "growing took {taken} slots");
    let (mapped, used) = (heap::mapped(), account::usage(info.account));
    let used = used.expect("check's account").used;
    let mut too_large: Vec<u8> = Vec::new();
    let refused = core::hint::black_box(too_large.try_reserve_exact(100 << 20));
    assert!(refused.is_err(), "more than the account may have");
    assert_eq!(heap::mapped(), mapped, "nothing was mapped for it");
    let used_after = account::usage(info.account).expect("check's account").used;
    assert_eq!(used_after, used, "nor taken from the account");
    drop(blocks);

    // Two threads allocating at once: on two CPUs, or, if there is one, interleaved by the
    // timer, as they share the main thread's priority, sometimes while one holds the lock.
    let parent = untyped_at_least(info, 18);
    let done = slots::alloc_range(3).expect("slots");
    expect(
        "retype notification",
        untyped::retype(parent, object::NOTIFICATION, 0, slot(done), 1),
        Ok(()),
    );
    let mut stacks = Vec::new();
    for which in 0..2 {
        let badged = done + 1 + which;
        expect(
            "badge",
            slot(badged).mint_from(slot(done), rights::WRITE, 1 << which),
            Ok(()),
        );
        let thread_slots = slots::alloc_range(SPAWN_SLOTS).expect("slots");
        let args = [which, badged, thread_slots];
        stacks.push(spawn(parent, thread_slots, heap_worker, args));
        let placed = tcb::set_cpu(thread_slots, which % info.cpus);
        expect("a CPU for it", placed, Ok(()));
    }
    let mut finished = 0;
    while finished != 0b11 {
        finished |= notification::wait(done).expect("wait for the workers");
    }
    for which in 0..2 {
        let expected: usize = (0..HEAP_ROUNDS)
            .map(|i| (i % 64 + 1) * (i % 64) / 2 + (i % 64 + 1) * which)
            .sum();
        assert_eq!(
            HEAP_SUMS[which].load(Ordering::Relaxed),
            expected,
            "worker {which}'s total"
        );
    }

    // A thread that finds a mutex held sleeps on its notification, and the
    // unlock wakes it.
    let (lock_ntfn, handoff_done) = (slots::alloc().expect("slot"), slots::alloc().expect("slot"));
    expect(
        "retype notification",
        untyped::retype(parent, object::NOTIFICATION, 0, slot(lock_ntfn), 1),
        Ok(()),
    );
    expect(
        "retype notification",
        untyped::retype(parent, object::NOTIFICATION, 0, slot(handoff_done), 1),
        Ok(()),
    );
    HANDOFF.set_notification(lock_ntfn);
    let held = HANDOFF.lock();
    let before = sync::sleeps();
    let thread_slots = slots::alloc_range(SPAWN_SLOTS).expect("slots");
    let args = [handoff_done, thread_slots, 0];
    stacks.push(spawn(parent, thread_slots, handoff_worker, args));
    while sync::sleeps() == before {
        sys::yield_now();
    }
    assert_eq!(
        *held, 0,
        "the waiting thread got in while the main thread held the lock"
    );
    drop(held);
    expect(
        "handoff",
        notification::wait(handoff_done).map(drop),
        Ok(()),
    );
    assert_eq!(
        *HANDOFF.lock(),
        7,
        "the woken thread should have taken the lock"
    );
    // The threads and all else goes, and only then the addresses.
    expect("remove the threads", slot(parent).revoke(), Ok(()));
    drop(stacks);

    println!(
        "heap grows, aligns, reuses memory and serves two threads ({} KiB mapped); a mutex \
         sleeps and wakes",
        heap::mapped() / 1024
    );
}
