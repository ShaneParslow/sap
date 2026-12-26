//! Random operations on capabilities: retyping, copying, minting, moving,
//! deleting and revoking, in the pool and inside CNodes it holds, and
//! mapping frames and page tables. When one succeeds, what it did to the
//! slots is checked; it may as well fail, since its arguments are random.

use sap_rt::abi::{object, rights, root_task};
use sap_rt::cnode::SlotRef;
use sap_rt::vspace;

use super::pool::{POOL, Pool, invocable, kind};
use super::rng::Rng;
use super::workers::{self, runs, undisturbed};
use crate::support::{RW, addresses, slot, try_retype};

/// What retyping makes: object types, with size bits. Types listed twice
/// are made twice as often.
const KINDS: [(usize, usize); 15] = [
    (object::ENDPOINT, 0),
    (object::ENDPOINT, 0),
    (object::NOTIFICATION, 0),
    (object::REPLY, 0),
    (object::REPLY, 0),
    (object::TIMER, 0),
    (object::TIMER, 0),
    (object::TCB, 0),
    (object::FRAME_4K, 0),
    (object::PAGE_TABLE, 0),
    (object::PAGE_TABLE, 0),
    (object::CNODE, INNER_RADIX),
    (object::UNTYPED, 12),
    (object::UNTYPED, 14),
    (object::UNTYPED, 16),
];

/// The radix of every CNode made here, so slots inside one can be named
/// without asking its size.
pub const INNER_RADIX: usize = 2;

/// The rights copies are given, and the badges mints are.
const RIGHTS: [usize; 5] = [
    rights::ALL,
    rights::READ,
    rights::WRITE,
    rights::READ | rights::WRITE,
    rights::WRITE | rights::GRANT,
];
const BADGES: [u64; 4] = [1, 2, 3, 0x40];

/// Where frames and page tables are mapped, in address spaces made here:
/// two pages in one table, and two that need other tables.
const VA: usize = addresses(0);
const VAS: [usize; 4] = [VA, VA + 0x1000, addresses(1), VA + 0x4000_0000];

/// Whether finding `kind` in a slot of the pool that was just filled only means
/// that a worker on another CPU has already moved the capability away.
fn is_taken(kind: Option<usize>) -> bool {
    kind.is_none() && workers::are_beside()
}

/// Make up to three objects of a random type in the slots from `dest` on,
/// from the capability in `source` or, one time in four, from the region.
pub fn retype(rng: &mut Rng, pool: &Pool, source: usize, dest: usize) {
    let source = if rng.chance(4) { pool.region } else { source };
    if !invocable(source) {
        return;
    }

    let (object_type, size_bits) = rng.pick(KINDS);
    let room = pool.first + POOL - dest;
    let count = (1 + rng.below(3)).min(room);
    if try_retype(source, object_type, size_bits, dest, count).is_err() {
        return;
    }

    for index in dest..dest + count {
        let made = kind(index);
        check!(
            made == Some(object_type) || is_taken(made),
            "retyped type {object_type} into {index}, found {made:?}"
        );
    }
}

/// Copy the capability in `source` to `dest`, with random rights.
pub fn copy(rng: &mut Rng, source: usize, dest: usize) {
    let copy = slot(dest).copy_from(slot(source), rng.pick(RIGHTS));
    if copy.is_ok() {
        check_copied(source, dest);
    }
}

/// Copy the capability in `source` to `dest`, with a random badge.
pub fn mint(rng: &mut Rng, source: usize, dest: usize) {
    let mint = slot(dest).mint_from(slot(source), rights::ALL, rng.pick(BADGES));
    if mint.is_ok() {
        check_copied(source, dest);
    }
}

/// Check that `dest` holds a capability of the type `source` does.
fn check_copied(source: usize, dest: usize) {
    let from = kind(source);
    let to = kind(dest);
    check!(
        from == to || is_taken(from) || is_taken(to),
        "copied type {from:?} from {source}, found {to:?} in {dest}"
    );
}

/// Move the capability in `source` to `dest`.
pub fn relocate(source: usize, dest: usize) {
    let before = kind(source);
    if slot(dest).move_from(slot(source)).is_err() {
        return;
    }

    let from = kind(source);
    let to = kind(dest);
    check!(
        to == before || is_taken(to),
        "moved type {before:?} into {dest}, found {to:?}"
    );
    check!(
        from.is_none(),
        "moved out of {source}, which still holds type {from:?}"
    );
}

/// Delete the capability in slot `index`.
pub fn delete(index: usize) {
    let before = runs();
    if slot(index).delete().is_ok() {
        let left = kind(index);
        check!(
            left.is_none() || !undisturbed(before),
            "deleted {index}, which still holds type {left:?}"
        );
    }
}

/// Revoke the capability in slot `index`: its descendants go, it stays.
pub fn revoke(index: usize) {
    let runs_before = runs();
    let before = kind(index);
    if slot(index).revoke().is_ok() {
        let after = kind(index);
        check!(
            after == before || !undisturbed(runs_before) || is_taken(after),
            "revoking {index} changed it from type {before:?} to {after:?}"
        );
    }
}

/// Copy the capability in `source` into a slot inside the CNode in `cnode`,
/// or delete what that slot holds.
pub fn inside(rng: &mut Rng, cnode: usize, source: usize) {
    if kind(cnode) != Some(object::CNODE) {
        return;
    }

    let inner = SlotRef {
        root: cnode,
        index: rng.below(1 << INNER_RADIX),
        depth: INNER_RADIX,
    };
    let _ = if rng.chance(2) {
        inner.copy_from(slot(source), rights::ALL)
    } else {
        inner.delete()
    };
}

/// Map the frame in `frame` in the address space in `space`, unmap it, or
/// ask its address.
pub fn frame(rng: &mut Rng, frame: usize, space: usize) {
    if !invocable(frame) {
        return;
    }

    let _ = match rng.below(3) {
        0 => vspace::map_frame(frame, space, rng.pick(VAS), RW, 0),
        1 => vspace::unmap_frame(frame),
        _ => vspace::frame_address(frame).map(drop),
    };
}

/// Map the page table in `table` in the address space in `space`, unmap it,
/// or make it an address space itself.
pub fn page_table(rng: &mut Rng, table: usize, space: usize) {
    if !invocable(table) {
        return;
    }

    let _ = match rng.below(3) {
        0 => vspace::map_page_table(table, space, rng.pick(VAS)),
        1 => vspace::unmap_page_table(table),
        _ => vspace::assign_asid(root_task::slot::ASID_POOL, table),
    };
}
