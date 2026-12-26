//! The scheduler, one for each CPU (`crate::cpu`): fixed priorities, round
//! robin within a priority, as in seL4 without MCS. Every runnable thread is in the ready queue of its
//! priority, including the one on the CPU; the thread that runs is the head
//! of the highest non-empty queue. Preemption and yielding move the current
//! thread to the tail of its queue.
//!
//! Threads are reached only through raw pointers, a field at a time, never
//! through a reference to a whole `Tcb`: the current thread's registers are
//! in its TCB, and the trap entry may hold a reference to them while the
//! kernel runs.
//!
//! TODO: scheduling contexts (CPU time as a capability, donation on Call),
//! following seL4's MCS configuration (design/kernel.md in sap-docs).

use core::ptr;

use crate::cpu;
use crate::thread::{Tcb, ThreadState, VSPACE_ROOT_SLOT};

const PRIORITIES: usize = 256;

/// Timer ticks a thread runs before others at its priority get a turn.
const TIME_SLICE: u32 = 5;

#[derive(Clone, Copy)]
struct Queue {
    head: *mut Tcb,
    tail: *mut Tcb,
}

/// One CPU's threads: those that are ready to run there, and the one that does.
pub struct Scheduler {
    queues: [Queue; PRIORITIES],
    /// Bit `p` is set when queue `p` is non-empty.
    bitmap: [u64; PRIORITIES / 64],
    /// The thread on the CPU, or null when idle.
    current: *mut Tcb,
    slice_left: u32,
}

const EMPTY: Queue = Queue {
    head: ptr::null_mut(),
    tail: ptr::null_mut(),
};

impl Scheduler {
    /// With no threads.
    pub const fn new() -> Self {
        Scheduler {
            queues: [EMPTY; PRIORITIES],
            bitmap: [0; PRIORITIES / 64],
            current: ptr::null_mut(),
            slice_left: TIME_SLICE,
        }
    }
}

/// The state of this CPU's scheduler.
///
/// # Safety
/// The reference must not be used after the next call to `sched`, including
/// calls made by functions it is passed to or that run while it is held
/// (this module's own: every caller uses it in a stretch that calls nothing
/// here).
unsafe fn sched() -> &'static mut Scheduler {
    // SAFETY: the caller uses no earlier reference from here again, so this
    // is the only one in use (global.rs: one hart, no re-entry).
    unsafe { cpu::this().scheduler.get() }
}

/// Make `tcb` runnable and append it to its ready queue.
///
/// # Safety
/// `tcb` must point at a live TCB that is not blocked on any object.
pub unsafe fn make_runnable(tcb: *mut Tcb) {
    // SAFETY: tcb is live (caller's guarantee); one field.
    let state = unsafe { (*tcb).state };
    if state == ThreadState::Running {
        return;
    }

    // SAFETY: as above.
    let blocked_on = unsafe { (*tcb).blocked_on };
    debug_assert!(
        blocked_on == 0,
        "making a thread runnable while it is still queued on an object"
    );
    // SAFETY: as above.
    unsafe { (*tcb).state = ThreadState::Running };
    // SAFETY: as above; not runnable until now, so in no ready queue.
    unsafe { enqueue(tcb) };
}

/// Block `tcb` in `state` on the object at `on`: off the CPU and out of the
/// ready queue until something makes it runnable.
///
/// # Safety
/// `tcb` must point at a live, runnable TCB.
pub unsafe fn block(tcb: *mut Tcb, state: ThreadState, on: usize) {
    // SAFETY: tcb is live and runnable (caller's guarantee), so it is in
    // the ready queue of its priority.
    unsafe {
        debug_assert_eq!((*tcb).state, ThreadState::Running);
        dequeue(tcb);
    }

    // SAFETY: tcb is live; two fields.
    unsafe {
        (*tcb).state = state;
        (*tcb).blocked_on = on;
    }
}

/// Take `tcb` off the CPU and out of its queue.
///
/// # Safety
/// `tcb` must point at a live TCB that is runnable or inactive.
pub unsafe fn make_inactive(tcb: *mut Tcb) {
    // SAFETY: tcb is live (caller's guarantee); one field.
    let state = unsafe { (*tcb).state };
    debug_assert!(
        matches!(state, ThreadState::Running | ThreadState::Inactive),
        "inactivating a blocked thread"
    );
    if state == ThreadState::Running {
        // SAFETY: a live runnable thread is in its priority's ready queue.
        unsafe { dequeue(tcb) };
    }

    // SAFETY: as above; one field.
    unsafe { (*tcb).state = ThreadState::Inactive };
    // SAFETY: no other scheduler reference is in use here.
    let s = unsafe { sched() };
    if s.current == tcb {
        s.current = ptr::null_mut();
    }
}

/// Change a thread's priority, moving it to the new priority's queue if it
/// is runnable.
///
/// # Safety
/// `tcb` must point at a live TCB.
pub unsafe fn set_priority(tcb: *mut Tcb, priority: u8) {
    // SAFETY: tcb is live (caller's guarantee); one field.
    let running = unsafe { (*tcb).state } == ThreadState::Running;
    if running {
        // SAFETY: a live runnable thread is in its priority's ready queue.
        unsafe { dequeue(tcb) };
    }

    // SAFETY: as above; one field.
    unsafe { (*tcb).priority = priority };
    if running {
        // SAFETY: dequeued above, so in no ready queue.
        unsafe { enqueue(tcb) };
    }
}

/// The thread on the CPU, or null when idle.
pub fn current() -> *mut Tcb {
    // SAFETY: one field read; no other scheduler reference is in use.
    unsafe { sched().current }
}

/// Called on every timer tick.
pub fn tick() {
    // SAFETY: used only before `rotate_current` takes its own.
    let s = unsafe { sched() };
    if s.current.is_null() {
        return;
    }

    s.slice_left -= 1;
    if s.slice_left == 0 {
        rotate_current();
    }
}

/// Let other threads of the same priority run first.
pub fn yield_current() {
    rotate_current();
}

fn rotate_current() {
    // SAFETY: used only before `dequeue` and `enqueue` take their own.
    let s = unsafe { sched() };
    s.slice_left = TIME_SLICE;
    let current = s.current;
    if current.is_null() {
        return;
    }

    // SAFETY: the current thread is live while it is set; one field.
    let running = unsafe { (*current).state } == ThreadState::Running;
    if running {
        // SAFETY: a live runnable thread is in its priority's ready queue;
        // after dequeue it is in none.
        unsafe {
            dequeue(current);
            enqueue(current);
        }
    }
}

/// Run the highest-priority runnable thread, waiting for an interrupt while
/// there is none. Called at the end of every entry from user mode.
pub fn run() -> ! {
    loop {
        let Some(next) = highest() else {
            // SAFETY: one field write; no other scheduler reference is in
            // use.
            unsafe { sched().current = ptr::null_mut() };
            crate::arch::idle_once();
            continue;
        };

        // SAFETY: used only in this stretch, which calls nothing here.
        let s = unsafe { sched() };
        if s.current != next {
            s.current = next;
            s.slice_left = TIME_SLICE;
        }

        // SAFETY: queued TCBs are live; one field.
        let vspace = unsafe { (*next).slots[VSPACE_ROOT_SLOT].cap };
        if crate::vspace::activate(vspace) {
            // SAFETY: next is live, and this is the only reference to its
            // registers: the trap entry holds the current thread's by raw
            // pointer, and `return_to_user` restores them and leaves the
            // kernel, ending this entry.
            let context = unsafe { &mut (*next).context };
            crate::arch::return_to_user(context);
        }

        // TODO: deliver a fault to the thread's handler instead, as
        // `fault.rs` does for exceptions (needs a fault kind for it),
        // before untrusted programs run: a silent suspension hides a
        // launcher's mistake.
        crate::warn!("sched: thread {next:p} has no valid address space; suspending it");
        // SAFETY: next is live and runnable.
        unsafe { make_inactive(next) };
    }
}

/// The head of the highest non-empty ready queue.
fn highest() -> Option<*mut Tcb> {
    // SAFETY: used only in this function, which calls nothing here.
    let s = unsafe { sched() };
    let (word, bits) = s.bitmap.iter().enumerate().rev().find(|(_, b)| **b != 0)?;
    let priority = word * 64 + (63 - bits.leading_zeros() as usize);
    Some(s.queues[priority].head)
}

/// Append `tcb` to the ready queue of its priority.
///
/// # Safety
/// `tcb` must point at a live TCB in no ready queue.
unsafe fn enqueue(tcb: *mut Tcb) {
    // SAFETY: used only in this function, which calls nothing here.
    let s = unsafe { sched() };
    // SAFETY: tcb is live (caller's guarantee); one field.
    let p = unsafe { (*tcb).priority } as usize;
    let q = &mut s.queues[p];

    // SAFETY: tcb is live; its two links.
    unsafe {
        (*tcb).queue_next = ptr::null_mut();
        (*tcb).queue_prev = q.tail;
    }
    if q.tail.is_null() {
        q.head = tcb;
    } else {
        // SAFETY: the tail of a ready queue is a live TCB, and not `tcb`,
        // which is in no queue.
        unsafe { (*q.tail).queue_next = tcb };
    }
    q.tail = tcb;
    s.bitmap[p / 64] |= 1 << (p % 64);
}

/// Take `tcb` out of the ready queue of its priority.
///
/// # Safety
/// `tcb` must point at a live TCB in the ready queue of its priority.
unsafe fn dequeue(tcb: *mut Tcb) {
    // SAFETY: used only in this function, which calls nothing here.
    let s = unsafe { sched() };
    // SAFETY: tcb is live (caller's guarantee); one field each.
    let p = unsafe { (*tcb).priority } as usize;
    // SAFETY: as above.
    let prev = unsafe { (*tcb).queue_prev };
    // SAFETY: as above.
    let next = unsafe { (*tcb).queue_next };
    let q = &mut s.queues[p];

    if prev.is_null() {
        q.head = next;
    } else {
        // SAFETY: neighbours in a ready queue are live TCBs other than tcb.
        unsafe { (*prev).queue_next = next };
    }
    if next.is_null() {
        q.tail = prev;
    } else {
        // SAFETY: as above.
        unsafe { (*next).queue_prev = prev };
    }

    // SAFETY: tcb is live; its two links.
    unsafe {
        (*tcb).queue_next = ptr::null_mut();
        (*tcb).queue_prev = ptr::null_mut();
    }
    if q.head.is_null() {
        s.bitmap[p / 64] &= !(1 << (p % 64));
    }
}

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of the ready queues (`crate::audit`).

    use core::ptr;

    use sap_abi::object;

    use super::{PRIORITIES, ThreadState, sched};
    use crate::audit::ledger::{Identity, Ledger};

    /// The longest queue walked before calling it a cycle.
    const MAX_QUEUE: usize = 1 << 16;

    /// Check every ready queue: its bitmap bit set exactly when it has
    /// threads, each a live thread, runnable, at the queue's priority and
    /// linked both ways, ending at the tail. Counts each thread's queues.
    pub fn queues(ledger: &mut Ledger) {
        // SAFETY: used only in this function, which calls nothing in sched.
        let s = unsafe { sched() };
        for priority in 0..PRIORITIES {
            let queue = s.queues[priority];
            let marked = s.bitmap[priority / 64] & (1 << (priority % 64)) != 0;
            let occupied = !queue.head.is_null();
            assert!(
                marked == occupied,
                "audit: ready queue {priority}'s bitmap bit is wrong"
            );

            let mut previous = ptr::null_mut();
            let mut thread = queue.head;
            let mut length = 0;
            while !thread.is_null() {
                let at = "audit: ready queue";
                let identity = Identity::at(thread as usize, object::TCB);
                let Some(index) = ledger.live(identity) else {
                    panic!("{at} {priority} holds {thread:p}, which isn't a live thread");
                };
                ledger.entries()[index].queued += 1;

                // SAFETY: a live thread (the ledger says so). Fields, one at a
                // time, so no reference covers the thread's registers.
                let state = unsafe { (*thread).state };
                // SAFETY: as above.
                let thread_priority = unsafe { (*thread).priority } as usize;
                // SAFETY: as above.
                let prev = unsafe { (*thread).queue_prev };
                // SAFETY: as above.
                let next = unsafe { (*thread).queue_next };
                assert!(
                    state == ThreadState::Running,
                    "{at} {priority}: {thread:p} isn't runnable"
                );
                assert!(
                    thread_priority == priority,
                    "{at} {priority}: {thread:p}'s priority"
                );
                assert!(
                    prev == previous,
                    "{at} {priority}: {thread:p} doesn't link back"
                );

                length += 1;
                assert!(
                    length <= MAX_QUEUE,
                    "{at} {priority} is a cycle or too long"
                );
                previous = thread;
                thread = next;
            }

            assert!(
                queue.tail == previous,
                "audit: ready queue {priority}'s tail is wrong"
            );
        }
    }
}
