//! What the random operations work on: a pool of slots, and the untyped
//! region everything put in them is made from; and picking slots by what
//! they hold.

use sap_rt::abi::object;
use sap_rt::abi::root_task::BootInfo;

use super::rng::Rng;
use super::workers::{self, MAX_GIVES, WORKERS};
use crate::support::{SPAWN_SLOTS, ok, slot, try_retype, untyped_at_least};

/// Slots the operations use.
pub const POOL: usize = 48;

/// The region's size, in bits, and in pages.
const REGION_BITS: usize = 20;
const REGION_PAGES: usize = 1 << (REGION_BITS - 12);

/// Where everything is: slots of the root CNode, in the order laid out.
pub struct Pool {
    /// Untyped memory the region and the workers' memory are carved from.
    pub parent: usize,
    /// The region, untyped memory.
    pub region: usize,
    /// The pool's first slot.
    pub first: usize,
    /// Where reusing the region puts its frames.
    reuse: usize,
    /// The workers' memory, their turn notifications (one each), and their
    /// threads' slots (`SPAWN_SLOTS` each).
    pub workers: usize,
    pub turns: usize,
    pub worker_slots: usize,
    /// Where workers on other CPUs receive capabilities (`MAX_GIVES` slots
    /// each): the pool's own slots only this thread fills then.
    pub arrivals: usize,
    /// How many CPUs there are.
    pub cpus: usize,
}

impl Pool {
    /// Lay the pool out in the root CNode's empty slots, past those the
    /// tests before this one used.
    pub fn new(info: &BootInfo) -> Pool {
        let region = info.empty.start + 500;
        let first = region + 1;
        let reuse = first + POOL;
        let workers = reuse + REGION_PAGES;
        let turns = workers + 1;
        let worker_slots = turns + WORKERS;

        let arrivals = worker_slots + WORKERS * SPAWN_SLOTS;

        let end = arrivals + WORKERS * MAX_GIVES;
        assert!(end <= info.empty.end, "random: too few empty slots");

        Pool {
            parent: untyped_at_least(info, (REGION_BITS + 1) as u8),
            region,
            first,
            reuse,
            workers,
            turns,
            worker_slots,
            arrivals,
            cpus: info.cpus,
        }
    }

    /// Any of the pool's slots.
    pub fn slot(&self, rng: &mut Rng) -> usize {
        self.first + rng.below(POOL)
    }

    /// Make the region, from the parent.
    pub fn carve(&self) {
        let carve = try_retype(self.parent, object::UNTYPED, REGION_BITS, self.region, 1);
        ok("carve the region", carve);
    }

    /// The leak check: revoke the region, check every pool slot is empty and
    /// every worker idle, and fill the region with frames, which the kernel
    /// refuses if anything made from it still lives; then revoke the frames.
    pub fn reuse(&self) {
        ok("revoke the region", slot(self.region).revoke());
        let pool = self.first..self.first + POOL;
        let arrivals = self.arrivals..self.arrivals + WORKERS * MAX_GIVES;
        for index in pool.chain(arrivals) {
            let left = kind(index);
            check!(
                left.is_none(),
                "slot {index} holds type {left:?} after revoking the region"
            );
        }
        workers::check_idle();

        let frames = try_retype(self.region, object::FRAME_4K, 0, self.reuse, REGION_PAGES);
        ok("reuse the region", frames);
        ok("revoke the reused region", slot(self.region).revoke());
    }

    /// Give the region and the workers' memory back to the parent.
    pub fn end(&self) {
        ok("delete the region", slot(self.region).delete());
        ok("revoke the parent", slot(self.parent).revoke());
    }
}

/// The type of the capability in slot `index`, if there is one.
pub fn kind(index: usize) -> Option<usize> {
    slot(index)
        .identify()
        .ok()
        .map(|identity| identity.object_type)
}

/// Whether invoking the capability in slot `index` is a kernel invocation.
/// Invoking an endpoint is an IPC call instead, which would wait forever.
pub fn invocable(index: usize) -> bool {
    kind(index) != Some(object::ENDPOINT)
}

/// The pool's contents as of one scan, for picking slots: a slot of a
/// type, a filled one or an empty one, or now and then any slot, so the
/// wrong type is tried too. By the time a pick is used it can be stale,
/// which only makes the pick less apt: where a slot's type matters for
/// what an operation does, it is checked again.
pub struct Kinds {
    /// The pool's first slot.
    pub first: usize,
    /// The type of the capability in each slot, if there is one.
    types: [Option<usize>; POOL],
}

impl Kinds {
    /// Look at every slot of the pool that starts at `first`.
    pub fn scan(first: usize) -> Kinds {
        let mut types = [None; POOL];
        for (offset, entry) in types.iter_mut().enumerate() {
            *entry = kind(first + offset);
        }
        Kinds { first, types }
    }

    /// The slots that were empty, first to last.
    pub fn all_empty(&self) -> impl Iterator<Item = usize> {
        let empty = |&offset: &usize| self.types[offset].is_none();
        (0..POOL).filter(empty).map(|offset| self.first + offset)
    }

    /// Probably a slot holding a capability of type `object_type`.
    pub fn of_type(&self, rng: &mut Rng, object_type: usize) -> usize {
        self.pick_where(rng, |entry| entry == Some(object_type))
    }

    /// Probably a slot holding some capability.
    pub fn filled(&self, rng: &mut Rng) -> usize {
        self.pick_where(rng, |entry| entry.is_some())
    }

    /// Probably an empty slot.
    pub fn empty(&self, rng: &mut Rng) -> usize {
        self.pick_where(rng, |entry| entry.is_none())
    }

    /// One of the slots whose type is `wanted`; one time in eight, or if
    /// there are none, any slot.
    fn pick_where(&self, rng: &mut Rng, wanted: impl Fn(Option<usize>) -> bool) -> usize {
        let any = self.first + rng.below(POOL);
        if rng.chance(8) {
            return any;
        }

        let mut found = [0; POOL];
        let mut count = 0;
        for (offset, &entry) in self.types.iter().enumerate() {
            if wanted(entry) {
                found[count] = self.first + offset;
                count += 1;
            }
        }

        if count == 0 {
            return any;
        }
        found[rng.below(count)]
    }
}
