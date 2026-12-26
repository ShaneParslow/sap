//! Random operations on threads the pool holds: configured, bound, given
//! fault handlers, resumed and suspended. (The workers are other threads,
//! outside the pool: `super::workers`.)

use sap_rt::abi::{object, root_task};
use sap_rt::{tcb, vspace};

use super::Counter;
use super::caps::INNER_RADIX;
use super::pool::{Kinds, Pool, invocable};
use super::rng::Rng;
use super::workers;
use crate::support::{TCB, ok, try_retype};

/// A pool thread's priority when it should run: above the main thread's, so
/// it runs as soon as it is resumed.
const RUNNING_PRIORITY: usize = 150;

/// Threads resumed, for a seed's report.
pub static RESUMED: Counter = Counter::new();

/// One operation on a pool thread, mostly with objects of the right type,
/// so threads get address spaces and fault handlers. A thread given
/// `RUNNING_PRIORITY` and resumed runs before this one, from address 0
/// since nothing sets its registers, and faults (or is suspended, if it has
/// no valid address space).
pub fn change(rng: &mut Rng, pool: &Pool, kinds: &Kinds) {
    let thread = kinds.of_type(rng, object::TCB);
    if !invocable(thread) {
        return;
    }

    let _ = match rng.below(8) {
        0 => {
            // Only a page table with an ASID is an address space.
            let cspace = kinds.of_type(rng, object::CNODE);
            let vspace = kinds.of_type(rng, object::PAGE_TABLE);
            let _ = vspace::assign_asid(root_task::slot::ASID_POOL, vspace);
            tcb::configure(thread, cspace, vspace, None)
        }

        1 => tcb::bind_notification(thread, kinds.of_type(rng, object::NOTIFICATION)),
        2 => tcb::unbind_notification(thread),
        3 => tcb::set_fault_handler(thread, Some(kinds.of_type(rng, object::ENDPOINT))),

        4 => {
            let priority = rng.pick([0, RUNNING_PRIORITY, RUNNING_PRIORITY]);
            tcb::set_priority(thread, TCB, priority)
        }

        5 => {
            let resumed = tcb::resume(thread);
            RESUMED.add(resumed.is_ok() as usize);
            resumed
        }

        6 => tcb::set_cpu(thread, rng.below(pool.cpus)),

        _ => tcb::suspend(thread),
    };
}

/// Make a thread that runs: a thread, a CNode and an address space retyped
/// from the region into empty pool slots, configured, usually given a pool
/// endpoint as its fault handler, and resumed at `RUNNING_PRIORITY`. It
/// runs at once from address 0 and faults: to its handler, where a worker
/// may receive the fault and answer it, or, with none, it is suspended. A
/// worker on another CPU may move one of the three away before that.
pub fn launch(rng: &mut Rng, pool: &Pool, kinds: &Kinds) {
    let mut slots = kinds.all_empty();
    let (Some(thread), Some(cspace), Some(vspace)) = (slots.next(), slots.next(), slots.next())
    else {
        return;
    };

    let objects = [
        (object::TCB, 0, thread),
        (object::CNODE, INNER_RADIX, cspace),
        (object::PAGE_TABLE, 0, vspace),
    ];
    for (object_type, size_bits, dest) in objects {
        if try_retype(pool.region, object_type, size_bits, dest, 1).is_err() {
            return;
        }
    }

    let ready = vspace::assign_asid(root_task::slot::ASID_POOL, vspace)
        .and_then(|()| tcb::configure(thread, cspace, vspace, None));
    if ready.is_err() && workers::are_beside() {
        return;
    }
    ok("launch: configure", ready);
    if !rng.chance(4) {
        let handler = kinds.of_type(rng, object::ENDPOINT);
        let _ = tcb::set_fault_handler(thread, Some(handler));
    }

    let started =
        tcb::set_priority(thread, TCB, RUNNING_PRIORITY).and_then(|()| tcb::resume(thread));
    if started.is_err() && workers::are_beside() {
        return;
    }
    ok("launch: start", started);
    RESUMED.add(1);
}
