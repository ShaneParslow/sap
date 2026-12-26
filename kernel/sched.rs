//! The scheduler, one for each CPU (`crate::cpu`): fixed priorities, round robin
//! within a priority, as in seL4 without MCS. Every runnable thread is in the
//! ready queue of its priority, including the one on the CPU; the thread that runs
//! is the head of the highest non-empty queue. Preemption and yielding move the
//! current thread to the tail of its queue.
//!
//! A thread belongs to one CPU, and only that one runs it. Another CPU that wakes it, or
//! changes it so that something else should run there, interrupts that CPU
//! (`Scheduler::look_again`), which chooses anew on its way out of the kernel.
//!
//! The ready queues have a lock, the last in the order (`crate::lock`), as any CPU
//! may make a thread runnable. A thread's `activity` changes from and to running
//! only with it, and so does its priority.
//!
//! Threads are reached only through raw pointers, a field at a time, never
//! through a reference to a whole `Tcb`: the current thread's registers are
//! in its TCB, and the trap entry may hold a reference to them while the
//! kernel runs.
//!
//! TODO: scheduling contexts (CPU time as a capability, donation on Call),
//! following seL4's MCS configuration (design/kernel.md in sap-docs).

use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use crate::cpu::Cpu;
use crate::lock::{self, Locked, rank};
use crate::thread::{self, Tcb, ThreadState, VSPACE_ROOT_SLOT};
use crate::{arch, cpu, slots, vspace};

const PRIORITIES: usize = 256;

/// Timer ticks a thread runs before others at its priority get a turn.
const TIME_SLICE: u32 = 5;

/// What one CPU runs.
pub struct Scheduler {
    /// The thread on the CPU, or null when idle.
    current: AtomicPtr<Tcb>,
    /// How many ticks that has left. Only its own CPU uses it.
    slice_left: AtomicU32,
    ready: Locked<ReadyQueues, { rank::SCHEDULER }>,
}

impl Scheduler {
    /// With no threads.
    pub const fn new() -> Self {
        Scheduler {
            current: AtomicPtr::new(ptr::null_mut()),
            slice_left: AtomicU32::new(TIME_SLICE),
            ready: Locked::new(ReadyQueues {
                queues: [EMPTY; PRIORITIES],
                bitmap: [0; PRIORITIES / 64],
            }),
        }
    }

    /// Make the head of the highest non-empty ready queue the current thread, and
    /// return it: null if no thread is runnable.
    fn choose(&self) -> *mut Tcb {
        let ready = self.ready.lock();
        let next = ready.highest();
        if self.current.load(Ordering::Relaxed) != next {
            // Released: another CPU may wait to have the one before (`wait_until_off`).
            self.current.store(next, Ordering::Release);
            self.slice_left.store(TIME_SLICE, Ordering::Relaxed);
        }
        next
    }

    /// If this is the scheduler of `cpu`, another one than this runs on, and that runs
    /// something else than it should by the queues `ready`, which are its own: have it
    /// choose again.
    fn look_again(&self, ready: &ReadyQueues, cpu: &Cpu) {
        let is_other = !ptr::eq(cpu, cpu::this());
        if is_other && ready.highest() != self.current.load(Ordering::Relaxed) {
            cpu::nudge(cpu);
        }
    }

    /// Let other threads of the current one's priority run first.
    fn rotate(&self) {
        self.slice_left.store(TIME_SLICE, Ordering::Relaxed);
        let current = self.current.load(Ordering::Relaxed);
        if current.is_null() {
            return;
        }

        let mut ready = self.ready.lock();
        // SAFETY: the current thread is live while it is set; one field.
        let running = unsafe { (*current).activity.state() } == ThreadState::Running;
        if running {
            // SAFETY: a live runnable thread is in its priority's ready queue;
            // after dequeue it is in none.
            unsafe {
                ready.dequeue(current);
                ready.enqueue(current);
            }
        }
    }
}

/// This CPU's scheduler.
fn own() -> &'static Scheduler {
    &cpu::this().scheduler
}

/// The CPU that `tcb` belongs to.
///
/// # Safety
/// `tcb` must point at a live TCB.
unsafe fn cpu_of(tcb: *mut Tcb) -> &'static Cpu {
    // SAFETY: tcb is live (caller's guarantee); one field. It has the address of a `Cpu` from
    // the start, and those are there for good.
    unsafe { &*(*tcb).cpu.load(Ordering::Relaxed) }
}

/// Make `tcb` runnable and append it to its ready queue. Nothing happens if it is
/// already.
///
/// # Safety
/// `tcb` must point at a live TCB that is in no object's queue. If it was waiting
/// on an object, that one's lock must be held.
pub unsafe fn make_runnable(tcb: *mut Tcb) {
    let (cpu, mut ready) = loop {
        // SAFETY: tcb is live (caller's guarantee).
        let cpu = unsafe { cpu_of(tcb) };
        let ready = cpu.scheduler.ready.lock();
        // Unless it was moved to another CPU before the lock was taken (`set_cpu`).
        // SAFETY: as above.
        if ptr::eq(cpu, unsafe { cpu_of(tcb) }) {
            break (cpu, ready);
        }
    };
    // SAFETY: tcb is live; one field.
    let activity = unsafe { &(*tcb).activity };
    if activity.state() == ThreadState::Running {
        return;
    }

    activity.set(ThreadState::Running, 0);
    // SAFETY: tcb is live; not runnable until now, so in no ready queue.
    unsafe { ready.enqueue(tcb) };
    cpu.scheduler.look_again(&ready, cpu);
}

/// Block `tcb` in `state` on the object at `on`: off the CPU and out of the
/// ready queue until something makes it runnable. Returns false if it was stopped
/// meanwhile, by another CPU: then it doesn't wait, and starts its system call over
/// when it is resumed.
///
/// # Safety
/// `tcb` must point at the live TCB of the running thread, with no reference to its
/// registers live, and the lock of the object at `on` must be held.
#[must_use]
pub unsafe fn block(tcb: *mut Tcb, state: ThreadState, on: usize) -> bool {
    let mut ready = own().ready.lock();
    // SAFETY: tcb is live (caller's guarantee), and runs here; one field.
    let activity = unsafe { &(*tcb).activity };
    if activity.state() != ThreadState::Running {
        // SAFETY: as above, and in a system call or delivering a fault.
        unsafe { thread::start_over(tcb) };
        return false;
    }

    // SAFETY: a live runnable thread is in its priority's ready queue.
    unsafe { ready.dequeue(tcb) };
    activity.set(state, on);
    true
}

/// Take `tcb` off the CPU and out of its queue, and leave it inactive. Returns false,
/// with nothing done, if it waits on an object.
///
/// If it runs on another CPU, that one may still be at it afterwards (`wait_until_off`).
///
/// # Safety
/// `tcb` must point at a live TCB, and be the running thread, or this CPU have the lock on
/// capabilities (`slots::Writer`).
pub unsafe fn make_inactive(tcb: *mut Tcb) -> bool {
    // SAFETY: tcb is live (caller's guarantee).
    let cpu = unsafe { cpu_of(tcb) };
    let scheduler = &cpu.scheduler;
    let mut ready = scheduler.ready.lock();
    // SAFETY: tcb is live (caller's guarantee); one field.
    let activity = unsafe { &(*tcb).activity };
    match activity.state() {
        // SAFETY: a live runnable thread is in its priority's ready queue.
        ThreadState::Running => unsafe { ready.dequeue(tcb) },
        ThreadState::Inactive => {}
        _ => return false,
    }

    activity.set(ThreadState::Inactive, 0);
    let is_own = ptr::eq(cpu, cpu::this());
    if is_own && scheduler.current.load(Ordering::Relaxed) == tcb {
        scheduler.current.store(ptr::null_mut(), Ordering::Relaxed);
    }
    scheduler.look_again(&ready, cpu);
    true
}

/// Wait until no other CPU runs `tcb`, or still carries out its last system call. From then
/// on its registers are this CPU's to use, and it may be deleted.
///
/// # Safety
/// `tcb` must point at a live TCB that isn't runnable. This CPU must have the lock on
/// capabilities, and no other.
pub unsafe fn wait_until_off(tcb: *mut Tcb) {
    lock::assert_held(rank::CAPABILITIES);
    lock::assert_none_above(rank::CAPABILITIES);

    // SAFETY: tcb is live (caller's guarantee).
    let cpu = unsafe { cpu_of(tcb) };
    if ptr::eq(cpu, cpu::this()) {
        return;
    }
    // That CPU was interrupted if it ran the thread (`make_inactive`). If it waits for the
    // lock that this one has, it gives the thread up (`give_up_if_stopped`).
    while cpu.scheduler.current.load(Ordering::Acquire) == tcb {
        core::hint::spin_loop();
    }
}

/// This CPU waits for the lock on capabilities, to carry out a system call of the current
/// thread. If another CPU stopped that meanwhile, and so may wait until this one is done
/// with it (`wait_until_off`), have no current thread any more. The thread starts its system
/// call over, if `starts_over`, when it is resumed.
pub fn give_up_if_stopped(starts_over: bool) {
    let scheduler = own();
    let current = scheduler.current.load(Ordering::Relaxed);
    // SAFETY: the current thread is live while it is set; one field.
    if current.is_null() || unsafe { (*current).activity.state() } == ThreadState::Running {
        return;
    }

    if starts_over {
        // SAFETY: as above, in a system call; whoever stopped it doesn't use its registers
        // before it is given up.
        unsafe { thread::start_over(current) };
    }
    scheduler.current.store(ptr::null_mut(), Ordering::Release);
}

/// Have `tcb` run on `cpu` from now on. If it runs on another, that one stops first.
///
/// # Safety
/// `tcb` must point at a live TCB, not of the running thread. This CPU must have the lock on
/// capabilities, and no other.
pub unsafe fn set_cpu(tcb: *mut Tcb, cpu: &'static Cpu) {
    // SAFETY: tcb is live (caller's guarantee).
    let old = unsafe { cpu_of(tcb) };
    if ptr::eq(old, cpu) {
        return;
    }

    let mut ran = false;
    loop {
        // SAFETY: as above.
        unsafe {
            ran |= pause(tcb);
            wait_until_off(tcb);
        }

        // It may have waited, and been woken since.
        let _ready = old.scheduler.ready.lock();
        // SAFETY: as above; two fields.
        unsafe {
            if (*tcb).activity.state() != ThreadState::Running {
                let cpu = ptr::from_ref(cpu).cast_mut();
                (*tcb).cpu.store(cpu, Ordering::Relaxed);
                break;
            }
        }
    }

    if ran {
        // SAFETY: as above. It was stopped here, so it waits on nothing.
        unsafe { make_runnable(tcb) };
    }
}

/// Make `tcb` inactive if it is runnable, for a moment. Returns whether it was; then the
/// caller makes it runnable again.
///
/// # Safety
/// `tcb` must point at a live TCB, and this CPU have the lock on capabilities.
pub unsafe fn pause(tcb: *mut Tcb) -> bool {
    // SAFETY: tcb is live (caller's guarantee); one field. If it begins to wait in between,
    // it isn't runnable any more either.
    unsafe { (*tcb).activity.state() == ThreadState::Running && make_inactive(tcb) }
}

/// Whether `tcb` belongs to another CPU than this one.
///
/// # Safety
/// `tcb` must point at a live TCB.
pub unsafe fn is_elsewhere(tcb: *mut Tcb) -> bool {
    // SAFETY: per the caller's guarantee.
    !ptr::eq(unsafe { cpu_of(tcb) }, cpu::this())
}

/// Change a thread's priority, moving it to the new priority's queue if it
/// is runnable.
///
/// # Safety
/// `tcb` must point at a live TCB, and this CPU have the lock on capabilities.
pub unsafe fn set_priority(tcb: *mut Tcb, priority: u8) {
    // SAFETY: tcb is live (caller's guarantee).
    let cpu = unsafe { cpu_of(tcb) };
    let mut ready = cpu.scheduler.ready.lock();
    // SAFETY: tcb is live; one field.
    let running = unsafe { (*tcb).activity.state() } == ThreadState::Running;
    if running {
        // SAFETY: a live runnable thread is in its priority's ready queue.
        unsafe { ready.dequeue(tcb) };
    }

    // SAFETY: as above; one field.
    unsafe { (*tcb).priority = priority };
    if running {
        // SAFETY: dequeued above, so in no ready queue.
        unsafe { ready.enqueue(tcb) };
        cpu.scheduler.look_again(&ready, cpu);
    }
}

/// The thread on this CPU, or null when idle.
pub fn current() -> *mut Tcb {
    own().current.load(Ordering::Relaxed)
}

/// Called on every timer tick.
pub fn tick() {
    if current().is_null() {
        return;
    }

    let left = own().slice_left.load(Ordering::Relaxed) - 1;
    own().slice_left.store(left, Ordering::Relaxed);
    if left == 0 {
        own().rotate();
    }
}

/// Let other threads of the same priority run first.
pub fn yield_current() {
    own().rotate();
}

/// Run the highest-priority runnable thread, waiting for an interrupt while
/// there is none. Called at the end of every entry from user mode.
pub fn run() -> ! {
    loop {
        lock::assert_none_held();
        let next = own().choose();
        if next.is_null() {
            // It counts as in the kernel only for the interrupts it takes.
            vspace::leave_if_dead();
            cpu::leave();
            arch::idle_once();
            cpu::enter();
            continue;
        }

        // SAFETY: the current thread is live; one field.
        let vspace = unsafe { slots::cap_in(&raw const (*next).slots[VSPACE_ROOT_SLOT]) };
        if vspace::activate(vspace) {
            // SAFETY: next is live, and this is the only reference to its
            // registers: the trap entry holds the current thread's by raw
            // pointer, and `return_to_user` restores them and leaves the
            // kernel, ending this entry.
            let context = unsafe { &mut (*next).context };
            cpu::leave();
            arch::return_to_user(context);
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

/// The threads that are ready to run on one CPU, a queue for each priority.
struct ReadyQueues {
    queues: [Queue; PRIORITIES],
    /// Bit `p` is set when queue `p` is non-empty.
    bitmap: [u64; PRIORITIES / 64],
}

#[derive(Clone, Copy)]
struct Queue {
    head: *mut Tcb,
    tail: *mut Tcb,
}

const EMPTY: Queue = Queue {
    head: ptr::null_mut(),
    tail: ptr::null_mut(),
};

// SAFETY: threads belong to no CPU's memory; what is done with those in the queues is
// done with their lock.
unsafe impl Send for ReadyQueues {}

impl ReadyQueues {
    /// The head of the highest non-empty queue, or null.
    fn highest(&self) -> *mut Tcb {
        let mut words = self.bitmap.iter().enumerate().rev();
        let Some((word, bits)) = words.find(|(_, bits)| **bits != 0) else {
            return ptr::null_mut();
        };
        let priority = word * 64 + (63 - bits.leading_zeros() as usize);
        self.queues[priority].head
    }

    /// Append `tcb` to the queue of its priority.
    ///
    /// # Safety
    /// `tcb` must point at a live TCB in no ready queue.
    unsafe fn enqueue(&mut self, tcb: *mut Tcb) {
        // SAFETY: tcb is live (caller's guarantee); one field.
        let p = unsafe { (*tcb).priority } as usize;
        let q = &mut self.queues[p];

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
        self.bitmap[p / 64] |= 1 << (p % 64);
    }

    /// Take `tcb` out of the queue of its priority.
    ///
    /// # Safety
    /// `tcb` must point at a live TCB in the queue of its priority.
    unsafe fn dequeue(&mut self, tcb: *mut Tcb) {
        // SAFETY: tcb is live (caller's guarantee); one field each.
        let p = unsafe { (*tcb).priority } as usize;
        // SAFETY: as above.
        let prev = unsafe { (*tcb).queue_prev };
        // SAFETY: as above.
        let next = unsafe { (*tcb).queue_next };
        let q = &mut self.queues[p];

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
            self.bitmap[p / 64] &= !(1 << (p % 64));
        }
    }
}

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of the ready queues (`crate::audit`).

    use core::ptr;
    use core::sync::atomic::Ordering;

    use sap_abi::object;

    use super::{PRIORITIES, ThreadState};
    use crate::audit::ledger::{Identity, Ledger};
    use crate::cpu::{self, Cpu};

    /// The longest queue walked before calling it a cycle.
    const MAX_QUEUE: usize = 1 << 16;

    /// Check every CPU's ready queues. Counts how many each thread is in.
    pub fn queues(ledger: &mut Ledger) {
        for cpu in cpu::all() {
            queues_of(cpu, ledger);
        }
    }

    /// Check the ready queues of `cpu`: a queue's bitmap bit set exactly when it has
    /// threads, each a live thread that belongs to `cpu`, runnable, at the queue's
    /// priority and linked both ways, ending at the tail.
    fn queues_of(cpu: &'static Cpu, ledger: &mut Ledger) {
        let ready = cpu.scheduler.ready.lock();
        for priority in 0..PRIORITIES {
            let queue = ready.queues[priority];
            let marked = ready.bitmap[priority / 64] & (1 << (priority % 64)) != 0;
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
                let state = unsafe { (*thread).activity.state() };
                // SAFETY: as above.
                let thread_priority = unsafe { (*thread).priority } as usize;
                // SAFETY: as above.
                let of_cpu = unsafe { (*thread).cpu.load(Ordering::Relaxed) };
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
                    ptr::eq(of_cpu, cpu),
                    "{at} {priority}: {thread:p} belongs to another CPU"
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
