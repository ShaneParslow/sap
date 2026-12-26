//! Threads: the thread control block (TCB), the kernel object a thread
//! capability names.
//!
//! A TCB holds a thread's saved user registers, its scheduling state, and,
//! as in seL4, a few slots of its own for the capabilities the kernel needs
//! to run it: the root CNode of its capability space, the root page table
//! of its address space, the frame holding its IPC buffer, and the endpoint
//! its faults go to. Holding copies (rather than pointers) means deleting
//! the address space or capability space also takes the thread's reference
//! away.
//!
//! These slots are not part of any capability space: no thread can name
//! them. The thread's capability space is the tree of CNodes reachable from
//! the root CNode in `CSPACE_ROOT_SLOT` (`crate::cspace`); a thread that
//! wants to invoke its own CNode or address space needs a capability to
//! them there too, as the root task gets (`sap_abi::root_task::slot`).
//!
//! A TCB occupies a block of `1 << TCB_BITS` bytes, from untyped memory or,
//! for the root task, boot memory.

use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use sap_abi::message::IpcBuffer;

use crate::arch::UserContext;
use crate::cap::Cap;
use crate::cpu::{self, Cpu};
use crate::slots::{self, Slot};
use crate::{endpoint, notification, sched, vspace};

/// log2 of a TCB's size in memory, as in seL4 on RISC-V.
pub const TCB_BITS: usize = 10;

pub const MAX_PRIORITY: u8 = 255;

// Indices of the TCB's own slots (see the module comment).

/// The root CNode of the thread's capability space.
pub const CSPACE_ROOT_SLOT: usize = 0;
/// The root page table of its address space.
pub const VSPACE_ROOT_SLOT: usize = 1;
/// The frame holding its IPC buffer.
pub const IPC_BUFFER_SLOT: usize = 2;
/// The endpoint its faults are delivered to.
pub const FAULT_SLOT: usize = 3;
pub const TCB_SLOTS: usize = 4;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadState {
    /// Not runnable: never started, or suspended. Zero, so a zeroed TCB is
    /// inactive.
    Inactive = 0,
    /// Runnable, and in the scheduler's ready queue (whether or not it is
    /// the thread currently on the CPU).
    Running,
    /// Waiting on a notification.
    BlockedOnNotification,
    /// Waiting to send on an endpoint; the message is in its registers and
    /// IPC buffer.
    BlockedOnSend,
    /// Waiting to receive on an endpoint.
    BlockedOnReceive,
    /// Waiting for an answer through a reply object.
    BlockedOnReply,
}

/// A thread's state and the kernel address of the object it waits on, 0 if it
/// waits on none. Both are in one word, so that a CPU that looks without a lock
/// doesn't take one kind of object for another: the state is in the low bits,
/// which are 0 in an object's address. All zero, the thread is inactive.
///
/// It changes from or to waiting only with the lock of the object, and from or to
/// running only with that of the thread's scheduler (`crate::sched`). To do
/// something with a thread that waits: look on what, take that object's lock, and
/// look again whether it still does.
pub struct Activity(AtomicUsize);

impl Activity {
    /// The bits that have the state.
    const STATE: usize = 0b111;

    /// The state, and the address of the object waited on.
    pub fn get(&self) -> (ThreadState, usize) {
        let word = self.0.load(Ordering::Relaxed);
        let state = match word & Self::STATE {
            0 => ThreadState::Inactive,
            1 => ThreadState::Running,
            2 => ThreadState::BlockedOnNotification,
            3 => ThreadState::BlockedOnSend,
            4 => ThreadState::BlockedOnReceive,
            5 => ThreadState::BlockedOnReply,
            other => unreachable!("thread: no state has the number {other}"),
        };
        (state, word & !Self::STATE)
    }

    /// The state alone.
    pub fn state(&self) -> ThreadState {
        self.get().0
    }

    /// Set both; `on` is 0 if the thread doesn't wait.
    pub fn set(&self, state: ThreadState, on: usize) {
        debug_assert!(on & Self::STATE == 0, "thread: waiting on no object");
        self.0.store(on | state as usize, Ordering::Relaxed);
    }
}

#[repr(C)]
pub struct Tcb {
    /// Saved user registers. First, so the trap entry code can find them at
    /// the TCB's address.
    pub context: UserContext,
    pub slots: [Slot; TCB_SLOTS],
    /// What it does: running, or waiting on what.
    pub(crate) activity: Activity,
    /// The CPU it runs on: at first that of the thread that made it. Changed only with the
    /// locks on capabilities and on that CPU's ready queues.
    pub(crate) cpu: AtomicPtr<Cpu>,
    /// Changed with the lock of its scheduler.
    pub priority: u8,
    /// Maximum controlled priority: the highest priority this thread may
    /// give itself or another thread when used as the authority, as in
    /// seL4. 0 for new threads; 255 for the root task.
    pub mcp: u8,
    /// User address of the IPC buffer, inside the frame in `IPC_BUFFER_SLOT`.
    pub ipc_buffer: usize,
    /// Links in the scheduler's ready queue.
    pub(crate) queue_next: *mut Tcb,
    pub(crate) queue_prev: *mut Tcb,
    /// Links in the queue of the object it waits on.
    pub(crate) ipc_next: *mut Tcb,
    pub(crate) ipc_prev: *mut Tcb,
    /// The notification bound to this thread, if any. Changed with that one's
    /// lock.
    pub(crate) bound_notification: AtomicPtr<notification::Notification>,
    /// While blocked on send: the badge the message carries and whether it
    /// is a CALL.
    pub(crate) ipc_badge: u64,
    pub(crate) ipc_call: bool,
    /// While blocked on send: whether the capability used may send
    /// capabilities (GRANT) and whether a reply may (GRANT_REPLY).
    pub(crate) ipc_grant: bool,
    pub(crate) ipc_grant_reply: bool,
    /// While blocked on receive: the reply object lent for a CALL. Changed with
    /// that one's lock.
    pub(crate) ipc_reply: AtomicPtr<endpoint::Reply>,
    /// The fault being delivered, while the thread waits for its handler
    /// (kind 0 when none, so a zeroed TCB has none).
    pub(crate) fault: crate::fault::Fault,
}

const _: () = assert!(core::mem::size_of::<Tcb>() <= 1 << TCB_BITS);

impl Tcb {
    /// Zero `1 << TCB_BITS` bytes at kernel address `at`, which makes an
    /// inactive TCB with empty slots, and have it belong to this CPU.
    ///
    /// # Safety
    /// `at` must be valid for writes of that many bytes and not otherwise in
    /// use.
    pub unsafe fn init(at: usize) -> *mut Tcb {
        // SAFETY: `at` is valid for these writes and unused (caller's
        // guarantee); all-zero is a valid Tcb (Cap::Null, null links,
        // Inactive, zeroed registers).
        unsafe { core::ptr::write_bytes(at as *mut u8, 0, 1 << TCB_BITS) };

        let tcb = at as *mut Tcb;
        let cpu = core::ptr::from_ref(cpu::this()).cast_mut();
        // SAFETY: the TCB just made; one field.
        unsafe { (*tcb).cpu.store(cpu, Ordering::Relaxed) };
        tcb
    }
}

// Threads are reached through raw pointers, a field at a time, never
// through a reference to a whole `Tcb`: the thread's registers are inside
// it, and a system call's handlers write them through the TCB while the
// trap entry is still under way.

/// The root of the thread's capability space.
///
/// # Safety
/// `tcb` must point at a live TCB.
pub unsafe fn cspace(tcb: *const Tcb) -> Cap {
    // SAFETY: tcb is live (caller's guarantee); one field.
    unsafe { slots::cap_in(&raw const (*tcb).slots[CSPACE_ROOT_SLOT]) }
}

/// The thread's IPC buffer, if it has a valid one. A raw pointer, never a
/// reference: the buffer is user memory, which another thread's buffer may
/// share, so callers read and write it a field at a time.
///
/// # Safety
/// `tcb` must point at a live TCB.
pub unsafe fn ipc_buffer_ptr(tcb: *const Tcb) -> Option<*mut IpcBuffer> {
    // SAFETY: tcb is live (caller's guarantee); one field.
    let frame = unsafe { slots::cap_in(&raw const (*tcb).slots[IPC_BUFFER_SLOT]) };
    // SAFETY: as above.
    let va = unsafe { (*tcb).ipc_buffer };

    // The frame capability in the TCB keeps the frame from being reused
    // while the thread exists, and `ipc_buffer_address` checks that a whole
    // IpcBuffer fits inside it.
    let address = vspace::ipc_buffer_address(frame, va).ok()?;
    Some(address as *mut IpcBuffer)
}

/// Take a blocked thread off whatever it is blocked on, which leaves it
/// inactive. Returns whether it was blocked.
///
/// # Safety
/// `tcb` must point at a live TCB.
unsafe fn cancel_blocking(tcb: *mut Tcb) -> bool {
    loop {
        // SAFETY: tcb is live (caller's guarantee); one field.
        let (state, on) = unsafe { (*tcb).activity.get() };

        // SAFETY: each cancel gets a live thread and the object it was found
        // blocked on, which was live then, and isn't reused while this CPU is in
        // the kernel.
        let cancelled = unsafe {
            match state {
                ThreadState::BlockedOnNotification => notification::cancel(tcb, on as *mut _),
                ThreadState::BlockedOnSend | ThreadState::BlockedOnReceive => {
                    endpoint::cancel(tcb, state, on as *mut _)
                }
                ThreadState::BlockedOnReply => endpoint::reply::cancel(tcb, on as *mut _),
                ThreadState::Inactive | ThreadState::Running => return false,
            }
        };
        // If not, another CPU woke it, or a call it made was received.
        if cancelled {
            return true;
        }
    }
}

/// Make a thread inactive, whether it runs or waits. Returns whether it waited.
///
/// # Safety
/// `tcb` must point at a live TCB.
unsafe fn halt(tcb: *mut Tcb) -> bool {
    loop {
        // SAFETY: tcb is live (caller's guarantee).
        if unsafe { cancel_blocking(tcb) } {
            return true;
        }
        // It may begin to wait in between, on another CPU.
        // SAFETY: as above.
        if unsafe { sched::make_inactive(tcb) } {
            return false;
        }
    }
}

/// Have `tcb` do again what brought it into the kernel, when it runs next: its
/// system call, or, if it was delivering a fault, which is dropped, the
/// instruction that faulted.
///
/// # Safety
/// `tcb` must point at a live TCB that is in a system call or delivers a fault,
/// with no reference to its registers live.
pub unsafe fn start_over(tcb: *mut Tcb) {
    // SAFETY: tcb is live (caller's guarantee); one field.
    let faulted = unsafe { (*tcb).fault.take() };
    if !faulted {
        // SAFETY: as above; one write of its registers.
        unsafe { (*tcb).context.restart_syscall() };
    }
}

/// Stop a thread. One blocked in a system call has the call restarted, so
/// resuming it repeats the call, as in seL4. Afterwards no CPU runs it.
///
/// # Safety
/// `tcb` must point at a live TCB, and this CPU have the lock on capabilities
/// (`slots::Writer`) and no other.
pub unsafe fn suspend(tcb: *mut Tcb) {
    // SAFETY: tcb is live and the lock held (caller's guarantee); halted, it isn't
    // runnable.
    let was_blocked = unsafe {
        let was_blocked = halt(tcb);
        sched::wait_until_off(tcb);
        was_blocked
    };
    if was_blocked {
        // SAFETY: tcb is live. It was blocked, so it isn't the one running, and
        // nothing else is using its registers.
        unsafe { start_over(tcb) };
    }
}

/// Do `work` with the registers of `tcb`, which doesn't run meanwhile, but goes on
/// afterwards if it did.
///
/// If it waits for a message or a signal, that may still arrive in its registers
/// meanwhile, on another CPU: what the two leave there is any mix of both.
///
/// # Safety
/// `tcb` must point at a live TCB, not of the running thread, with no reference to its
/// registers live. This CPU must have the lock on capabilities and no other.
pub unsafe fn with_registers(tcb: *mut Tcb, work: impl FnOnce(*mut UserContext)) {
    // SAFETY: tcb is live and the lock held (caller's guarantee). A thread of this CPU
    // doesn't run now, as another does.
    let ran = unsafe {
        let ran = sched::is_elsewhere(tcb) && sched::pause(tcb);
        sched::wait_until_off(tcb);
        ran
    };

    // SAFETY: as above; this only takes the address of its registers.
    work(unsafe { &raw mut (*tcb).context });
    if ran {
        // SAFETY: as above. It was stopped here, so it waits on nothing.
        unsafe { sched::make_runnable(tcb) };
    }
}

/// Make an inactive thread runnable. A thread that is runnable or blocked
/// is left as it is, as in seL4.
///
/// # Safety
/// `tcb` must point at a live TCB.
pub unsafe fn resume(tcb: *mut Tcb) {
    // SAFETY: tcb is live (caller's guarantee); one field.
    let inactive = unsafe { (*tcb).activity.state() } == ThreadState::Inactive;
    if inactive {
        // SAFETY: tcb is live, and an inactive thread is blocked on nothing.
        unsafe { sched::make_runnable(tcb) };
    }
}

/// Stop a thread whose last capability is being deleted: cancel what it
/// waits for, take it off the CPU and unbind its notification. Deleting its
/// capabilities is `slots::delete`'s part. Afterwards no CPU runs it.
///
/// # Safety
/// As for `suspend`.
pub unsafe fn stop(tcb: *mut Tcb) {
    // SAFETY: tcb is live and the lock held (caller's guarantee); halted, it isn't
    // runnable.
    unsafe {
        halt(tcb);
        sched::wait_until_off(tcb);
        notification::unbind(tcb);
    }
}

#[cfg(feature = "audit")]
pub(crate) mod audit {
    //! The audit's checks of threads (`crate::audit`).

    use core::sync::atomic::Ordering;

    use sap_abi::object;

    use super::{
        CSPACE_ROOT_SLOT, FAULT_SLOT, IPC_BUFFER_SLOT, Tcb, ThreadState, VSPACE_ROOT_SLOT,
    };
    use crate::audit::ledger::{Entry, Identity, Ledger};
    use crate::cap::Cap;
    use crate::slots;
    use crate::vspace::VspaceCap;

    /// Check `tcb`, whose ledger entry is `entry`, after the ready queues
    /// and wait queues have counted it: in a ready queue exactly when
    /// runnable, in a wait queue exactly when waiting there, blocked on a
    /// live object of the right type, linked back by the reply object and
    /// notification it uses, and holding the right kinds of capability in
    /// its slots.
    ///
    /// # Safety
    /// `tcb` must be a live thread.
    pub unsafe fn thread(tcb: *mut Tcb, entry: Entry, ledger: &Ledger) {
        // Fields, one at a time, so no reference covers the registers of the
        // current thread, which the trap entry may be using.
        // SAFETY: tcb is live (caller's guarantee); one field each.
        let (state, blocked_on) = unsafe { (*tcb).activity.get() };
        // SAFETY: as above.
        let ipc_prev = unsafe { (*tcb).ipc_prev };
        // SAFETY: as above.
        let ipc_next = unsafe { (*tcb).ipc_next };
        // SAFETY: as above.
        let reply = unsafe { (*tcb).ipc_reply.load(Ordering::Relaxed) };
        // SAFETY: as above.
        let bound = unsafe { (*tcb).bound_notification.load(Ordering::Relaxed) };
        // SAFETY: as above.
        let slot_cap = |index: usize| unsafe { slots::cap_in(&raw const (*tcb).slots[index]) };
        let at = "audit: thread";

        let runnable = state == ThreadState::Running;
        let queued = entry.queued;
        assert!(
            queued == runnable as u32,
            "{at} {tcb:p} ({state:?}) is in {queued} ready queue(s)"
        );

        let waiting = matches!(
            state,
            ThreadState::BlockedOnSend
                | ThreadState::BlockedOnReceive
                | ThreadState::BlockedOnNotification
        );
        let waits = entry.waits;
        assert!(
            waits == waiting as u32,
            "{at} {tcb:p} ({state:?}) is in {waits} wait queue(s)"
        );

        let linked = !ipc_prev.is_null() || !ipc_next.is_null();
        let blocked_on_live = |object_type| {
            let identity = Identity::at(blocked_on, object_type);
            blocked_on != 0 && ledger.live(identity).is_some()
        };

        match state {
            ThreadState::Inactive | ThreadState::Running => {
                assert!(
                    blocked_on == 0,
                    "{at} {tcb:p} ({state:?}) is blocked on something"
                );
                assert!(
                    !linked,
                    "{at} {tcb:p} ({state:?}) is linked into a wait queue"
                );
            }

            ThreadState::BlockedOnSend | ThreadState::BlockedOnReceive => {
                let live = blocked_on_live(object::ENDPOINT);
                assert!(
                    live,
                    "{at} {tcb:p} waits on {blocked_on:#x}, not a live endpoint"
                );
            }

            ThreadState::BlockedOnNotification => {
                let live = blocked_on_live(object::NOTIFICATION);
                assert!(
                    live,
                    "{at} {tcb:p} waits on {blocked_on:#x}, not a live notification"
                );
            }

            ThreadState::BlockedOnReply => {
                let live = blocked_on_live(object::REPLY);
                assert!(
                    live,
                    "{at} {tcb:p} waits on {blocked_on:#x}, not a live reply object"
                );
                assert!(
                    !linked,
                    "{at} {tcb:p} waits for a reply but is linked into a wait queue"
                );
                // SAFETY: a live reply object.
                let caller = unsafe { crate::endpoint::audit::caller(blocked_on as *mut _) };
                assert!(
                    caller == tcb,
                    "{at} {tcb:p}'s reply object doesn't name it as caller"
                );
            }
        }

        if !reply.is_null() {
            let receiving = state == ThreadState::BlockedOnReceive;
            assert!(
                receiving,
                "{at} {tcb:p} holds a lent reply object but isn't receiving"
            );
            let live = ledger
                .live(Identity::at(reply as usize, object::REPLY))
                .is_some();
            assert!(
                live,
                "{at} {tcb:p} holds {reply:p}, which isn't a live reply object"
            );
            // SAFETY: a live reply object.
            let receiver = unsafe { crate::endpoint::audit::receiver(reply) };
            assert!(
                receiver == tcb,
                "{at} {tcb:p}'s lent reply object is lent elsewhere"
            );
        }

        if !bound.is_null() {
            let live = ledger
                .live(Identity::at(bound as usize, object::NOTIFICATION))
                .is_some();
            assert!(
                live,
                "{at} {tcb:p} is bound to {bound:p}, which isn't a live notification"
            );
            // SAFETY: a live notification.
            let back = unsafe { crate::notification::audit::bound(bound) };
            assert!(back == tcb, "{at} {tcb:p}'s notification isn't bound to it");
        }

        let fault_handler = slot_cap(FAULT_SLOT);
        let kinds = [
            (
                CSPACE_ROOT_SLOT,
                // A zombie: the thread is being deleted (a member) or its
                // old space is (a top, when configuring was preempted).
                matches!(
                    slot_cap(CSPACE_ROOT_SLOT),
                    Cap::Null | Cap::CNode { .. } | Cap::Zombie { .. }
                ),
            ),
            (
                VSPACE_ROOT_SLOT,
                matches!(
                    slot_cap(VSPACE_ROOT_SLOT),
                    Cap::Null | Cap::Vspace(VspaceCap::PageTable { .. })
                ),
            ),
            (
                IPC_BUFFER_SLOT,
                matches!(
                    slot_cap(IPC_BUFFER_SLOT),
                    Cap::Null | Cap::Vspace(VspaceCap::Frame { .. })
                ),
            ),
            (
                FAULT_SLOT,
                // An endpoint, or the closing last capability to one (the
                // handler's, being deleted), names an endpoint.
                fault_handler.is_null() || matches!(fault_handler.named(), Cap::Endpoint { .. }),
            ),
        ];
        for (slot, right_kind) in kinds {
            assert!(
                right_kind,
                "{at} {tcb:p}'s slot {slot} holds the wrong kind of capability"
            );
        }
    }
}
