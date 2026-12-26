//! The audit: a check of the kernel's own data structures, run before every
//! return to user mode in kernels built with the `audit` feature
//! (`cargo run --profile audit --features audit`: the `audit` profile is
//! optimized, with debug assertions and overflow checks). A broken
//! invariant panics, naming it, at
//! the first return to user mode after the operation that broke it. Built
//! without the feature, none of this exists.
//!
//! The ledger (`ledger`) records every object, so the audit checks all of
//! them, reachable or not, and checks each pointer it follows against the
//! ledger before following it. Each module checks its own structures, in
//! an `audit` submodule beside them: slots and derivation lists (`cspace`),
//! the ready queues (`sched`), threads (`thread`), endpoint queues and reply
//! objects (`endpoint`), notifications (`notification`), timers (`timer`), and
//! address spaces (`arch`). This module runs them and checks what they counted:
//! - every live object is named by at least one capability, and its
//!   capabilities are adjacent on their derivation list;
//! - every capability names a live object;
//! - a page table is mapped in at most one place, and every page-table entry
//!   that maps a frame has a frame capability recording it.
//!
//! An audit visits every slot of every CNode, so it costs about as much as
//! the CNodes are big: fine for `test-kernel` (1.3 s against 0.5 s without,
//! QEMU, `audit` profile), too slow for a full boot.
//! `SAP_AUDIT_INTERVAL=N` at build time audits every Nth return to user mode
//! instead, which is faster but reports a broken invariant up to N returns
//! after the operation that broke it.

pub mod ledger;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use sap_abi::object;

use crate::cap::Cap;
use crate::cpu;
use crate::slots::{self, SLOT_BITS, Slot};
use crate::thread::{TCB_SLOTS, Tcb};
use ledger::{Entry, Identity, Ledger};

/// Audit every this many returns to user mode (`SAP_AUDIT_INTERVAL`).
const INTERVAL: usize = parse_count(env!("SAP_AUDIT_INTERVAL"));

/// A count from a build setting (`SAP_AUDIT_INTERVAL`, `SAP_INJECT_EVERY`):
/// a decimal number, at least 1. Checked at compile time.
pub(crate) const fn parse_count(text: &str) -> usize {
    let digits = text.as_bytes();
    let mut value = 0;
    let mut i = 0;
    while i < digits.len() {
        assert!(
            digits[i].is_ascii_digit(),
            "a SAP_ count setting must be a number"
        );
        value = value * 10 + (digits[i] - b'0') as usize;
        i += 1;
    }
    assert!(value > 0, "a SAP_ count setting must be at least 1");
    value
}

/// Returns to user mode since the last audit.
static SINCE_LAST: AtomicUsize = AtomicUsize::new(0);

/// Check every object, every `INTERVAL` calls. Called before every return
/// to user mode. The other CPUs stay outside the kernel meanwhile.
pub fn run() {
    let since_last = SINCE_LAST.load(Ordering::Relaxed) + 1;
    if since_last < INTERVAL {
        SINCE_LAST.store(since_last, Ordering::Relaxed);
        return;
    }
    SINCE_LAST.store(0, Ordering::Relaxed);

    let Some(_writer) = slots::Writer::begin_after_call() else {
        return;
    };
    IS_UNDER_WAY.store(true, Ordering::Relaxed);
    cpu::wait_for_others();

    // SAFETY: no hook runs during the audit, so this is the only reference
    // to the ledger until `run` returns.
    let ledger = unsafe { ledger::get() };
    ledger.clear_counters();

    slots(ledger);
    crate::sched::audit::queues(ledger);
    waiting(ledger);
    threads(ledger);
    crate::vspace::audit::address_spaces(ledger);
    counts(ledger);
    IS_UNDER_WAY.store(false, Ordering::Release);
}

/// Whether a CPU looks at everything. Others wait until it is done before they come into
/// the kernel (`cpu::enter`).
static IS_UNDER_WAY: AtomicBool = AtomicBool::new(false);

/// Whether a CPU looks at everything, so that others must stay outside the kernel.
pub fn is_under_way() -> bool {
    IS_UNDER_WAY.load(Ordering::Acquire)
}

/// Record the root task's objects, which the kernel makes at boot: those
/// its CNode (`cnode`) and thread (`tcb`) hold capabilities to.
pub fn register_root_task(cnode: Cap, tcb: *mut Tcb) {
    // SAFETY: at boot, nothing else uses the ledger.
    let ledger = unsafe { ledger::get() };
    let Cap::CNode { ptr, radix, .. } = cnode else {
        panic!("audit: the root task's CNode isn't a CNode");
    };

    let register = |ledger: &mut Ledger, slot: *mut Slot| {
        // SAFETY: the slot is in the root task's live CNode or thread; this
        // copies its capability out, keeping no reference.
        let cap = unsafe { slots::cap_in(slot) };
        if let Some(identity) = Identity::of(&cap) {
            ledger.register(identity);
        }
    };
    for i in 0..1usize << radix {
        register(ledger, (ptr + (i << SLOT_BITS)) as *mut Slot);
    }
    for i in 0..TCB_SLOTS {
        // SAFETY: the root task's thread is live; this only takes a slot's
        // address.
        let slot = unsafe { &raw mut (*tcb).slots[i] };
        register(ledger, slot);
    }
}

/// Check every slot of every CNode, thread and timer, and count what the
/// capabilities in them name.
fn slots(ledger: &mut Ledger) {
    for i in 0..ledger.entries().len() {
        let container = ledger.entries()[i];
        let Some(address) = container.identity.address() else {
            continue;
        };

        match container.identity.object_type {
            object::CNODE => {
                let count = 1usize << (container.identity.bits as usize - SLOT_BITS);
                for index in 0..count {
                    let slot = (address + (index << SLOT_BITS)) as *mut Slot;
                    check_contained(ledger, slot, container);
                }
            }

            object::TCB => {
                let tcb = address as *mut Tcb;
                for index in 0..TCB_SLOTS {
                    // SAFETY: the ledger holds the thread, so its memory hasn't
                    // been reused; this only takes a slot's address.
                    let slot = unsafe { &raw mut (*tcb).slots[index] };
                    check_contained(ledger, slot, container);
                }
            }

            object::TIMER => {
                let slot = (address + crate::timer::audit::SLOT_OFFSET) as *mut Slot;
                check_contained(ledger, slot, container);
            }

            _ => {}
        }
    }

    for line in crate::interrupt::audit::numbers() {
        check_slot(ledger, crate::interrupt::audit::checked_slot(line));
    }
}

/// Check one slot of `container`, which must be empty if it is finalised.
fn check_contained(ledger: &mut Ledger, slot: *mut Slot, container: Entry) {
    // SAFETY: the slot is inside an object the ledger holds, so in memory not
    // reused since; this copies its capability out.
    let is_empty = unsafe { slots::cap_in(slot).is_null() };
    let holder = container.identity;
    assert!(
        container.live || is_empty,
        "audit: {slot:p} holds a capability inside finalised {holder:?}"
    );
    check_slot(ledger, slot);
}

/// Check one slot, of an object the ledger holds or of an interrupt line, and count what its
/// capability names.
fn check_slot(ledger: &mut Ledger, slot: *mut Slot) {
    // SAFETY: in memory not reused since (above); the audit only reads it.
    let cap = unsafe { crate::slots::audit::slot(slot, ledger) };
    if cap.is_null() {
        return;
    }
    if let Cap::InterruptHandler { line } = cap {
        let known = crate::interrupt::audit::has_handler(line);
        assert!(
            known,
            "audit: {slot:p} names line {line}, which has no handler"
        );
    }

    if matches!(cap, Cap::Untyped { .. }) {
        // SAFETY: as above; `slot` checked its list's slots are live.
        unsafe { crate::slots::audit::untyped(slot, ledger) };
        return;
    }

    let Some(identity) = Identity::of(&cap) else {
        return;
    };
    let Some(index) = ledger.live(identity) else {
        panic!("audit: {slot:p} names {identity:?}, which isn't live");
    };

    // SAFETY: the slot is live (as above), and `slots::audit::slot`
    // checked that its neighbours are live slots.
    let starts_run = unsafe { crate::slots::audit::starts_run(slot) };
    let present = crate::vspace::audit::mapping_in_place(&cap);

    let entry = &mut ledger.entries()[index];
    entry.caps += 1;
    entry.runs += starts_run as u32;
    entry.present += present as u32;
}

/// Check every live endpoint, notification, reply object and timer.
fn waiting(ledger: &mut Ledger) {
    crate::timer::audit::root(ledger);
    for i in 0..ledger.entries().len() {
        let entry = ledger.entries()[i];
        if !entry.live {
            continue;
        }
        let Some(address) = entry.identity.address() else {
            continue;
        };

        // SAFETY: the ledger says a live object of this type is at `address`,
        // so its memory holds it; the checks only read it.
        unsafe {
            match entry.identity.object_type {
                object::ENDPOINT => crate::endpoint::audit::queue(address as *mut _, ledger),
                object::REPLY => crate::endpoint::audit::reply(address as *mut _, ledger),
                object::NOTIFICATION => {
                    crate::notification::audit::notification(address as *mut _, ledger);
                }
                object::TIMER => crate::timer::audit::timer(address as *mut _, ledger),
                _ => {}
            }
        }
    }
}

/// Check every live thread. After `waiting` and the ready queues, whose
/// counts it checks.
fn threads(ledger: &mut Ledger) {
    for i in 0..ledger.entries().len() {
        let entry = ledger.entries()[i];
        if entry.live && entry.identity.object_type == object::TCB {
            let tcb = crate::arch::phys_to_virt(entry.identity.pa) as *mut Tcb;
            // SAFETY: the ledger holds a live thread at `tcb`; the check
            // only reads it.
            unsafe { crate::thread::audit::thread(tcb, entry, ledger) };
        }
    }
}

/// Check what was counted about each live object.
fn counts(ledger: &mut Ledger) {
    for entry in ledger.entries().iter() {
        if !entry.live {
            continue;
        }
        let identity = entry.identity;

        assert!(
            entry.caps > 0,
            "audit: {identity:?} is live, but no capability names it"
        );
        let runs = entry.runs;
        assert!(
            runs == 1,
            "audit: {identity:?}'s capabilities are in {runs} separate runs"
        );

        let refs = entry.refs;
        match identity.object_type {
            object::PAGE_TABLE => {
                assert!(refs <= 1, "audit: {identity:?} is mapped in {refs} places");
            }

            object::FRAME_4K | object::FRAME_2M | object::FRAME_1G => {
                let present = entry.present;
                assert!(
                    refs <= present,
                    "audit: {identity:?} is mapped {refs} times, but capabilities record {present}"
                );
            }

            _ => {}
        }
    }
}
