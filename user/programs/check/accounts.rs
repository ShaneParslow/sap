//! Memory accounts, from the memory manager (`interfaces/system/memory.capnp`):
//! reservations and limits, chunks and what is made from them, revoking
//! and ending an account.

use crate::{Env, slot};
use sap_process::process_slot;
use sap_rt::abi::{error, identify, object};
use sap_rt::account::{self, Error, Status, Usage};
use sap_rt::cnode::SlotRef;
use sap_rt::{println, slots, untyped};

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;

fn refused(status: Status) -> Error {
    Error::Refused(status)
}

/// Whether slot `s` is empty.
fn empty(s: usize) -> bool {
    slot(s).identify().map_err(|e| e.0) == Err(error::FAILED_LOOKUP)
}

/// What check's account has in use, and how much of its reservation it could
/// still give a child. An account that was never ended shows only in the second.
pub fn used_and_unreserved(info: &Env) -> (u64, u64) {
    const PAGE: u64 = 4 * KIB;
    let Usage {
        used,
        reservation,
        limit,
    } = account::usage(info.account).expect("check's own account");

    let caps = slots::alloc_range(2).expect("slots");
    let can_give = |pages: u64| {
        let child = account::child(info.account, pages * PAGE, limit, process_slot::CNODE, caps);
        if child.is_ok() {
            account::destroy(caps + 1).expect("destroy");
        }
        child.is_ok()
    };

    // The most it can give is at least `least`, and less than `too_many`.
    let mut least = 0;
    let mut too_many = reservation / PAGE + 1;
    while too_many - least > 1 {
        let middle = (least + too_many) / 2;
        if can_give(middle) {
            least = middle;
        } else {
            too_many = middle;
        }
    }
    slots::free_range(caps, 2);
    (used, least * PAGE)
}

pub fn check_accounts(info: &Env) {
    let base = info.empty.start;
    let cnode = process_slot::CNODE;
    let in_root = SlotRef {
        root: cnode,
        index: 0,
        depth: 0,
    };
    let before = account::usage(info.account).expect("check's own account");

    // A child with 512 KiB reserved and a 2 MiB limit.
    let (child, control) = (base, base + 1);
    assert_eq!(
        account::child(info.account, 512 * KIB, 2 * MIB, cnode, child),
        Ok(())
    );
    assert_eq!(
        account::usage(child),
        Ok(Usage {
            used: 0,
            reservation: 512 * KIB,
            limit: 2 * MIB
        })
    );
    assert_eq!(
        account::usage(info.account).map(|u| u.used),
        Ok(before.used),
        "a child's reservation isn't usage"
    );

    // Chunks up to the limit, beyond the reservation from the pool.
    let a = account::allocate(child, 20, cnode, base + 2).expect("a chunk within the limit");
    let chunk = slot(base + 2).identify().map(|i| {
        (
            i.object_type,
            i.size_bits,
            i.paddr as u64,
            i.flags & identify::DEVICE,
        )
    });
    assert_eq!(
        chunk,
        Ok((object::UNTYPED, 20, a.paddr, 0)),
        "a chunk is untyped RAM of its size, where allocate said"
    );
    assert_eq!(
        untyped::retype(base + 2, object::FRAME_4K, 0, in_root, base + 3, 1),
        Ok(())
    );
    let b = account::allocate(child, 20, cnode, base + 4).expect("a chunk beyond the reservation");
    assert_ne!(a.paddr, b.paddr);
    assert_eq!(
        account::allocate(child, 12, cnode, base + 5).map(drop),
        Err(refused(Status::OverLimit)),
        "past the limit"
    );
    assert_eq!(account::usage(child).map(|u| u.used), Ok(2 * MIB));
    assert_eq!(
        account::usage(info.account).map(|u| u.used),
        Ok(before.used + 2 * MIB),
        "a child's usage counts for its parent"
    );
    assert_eq!(
        account::allocate(child, 11, cnode, base + 5).map(drop),
        Err(refused(Status::BadRequest)),
        "too small a chunk"
    );

    // Releasing a chunk destroys what was made from it.
    assert_eq!(account::release(child, a.id), Ok(()));
    assert!(
        empty(base + 2) && empty(base + 3),
        "a released chunk and its frame are gone"
    );
    assert_eq!(
        account::release(child, a.id),
        Err(refused(Status::NoSuchChunk))
    );
    assert_eq!(
        account::release(info.account, b.id),
        Err(refused(Status::NoSuchChunk)),
        "a parent can't release a child's chunk"
    );

    // A limit below usage refuses allocation until enough is released.
    assert_eq!(account::set_limit(control, 512 * KIB), Ok(()));
    assert_eq!(
        account::allocate(child, 12, cnode, base + 5).map(drop),
        Err(refused(Status::OverLimit)),
        "over a lowered limit"
    );
    assert_eq!(account::release(child, b.id), Ok(()));
    let c = account::allocate(child, 12, cnode, base + 5).expect("under the limit again");
    assert_eq!(
        account::set_limit(control, 256 * KIB),
        Err(refused(Status::BadRequest)),
        "below the reservation"
    );
    assert_eq!(
        account::set_limit(control, 1 << 40),
        Err(refused(Status::OverLimit)),
        "above the parent's limit"
    );

    // A grandchild's reservation comes from the child's.
    assert_eq!(
        account::child(child, MIB, MIB, cnode, base + 6),
        Err(refused(Status::OverLimit)),
        "more than the parent has reserved"
    );
    assert_eq!(
        account::child(child, 256 * KIB, 128 * KIB, cnode, base + 6),
        Err(refused(Status::BadRequest)),
        "a limit below the reservation"
    );
    assert_eq!(
        account::child(child, 256 * KIB, 512 * KIB, cnode, base + 6),
        Ok(())
    );
    account::allocate(base + 6, 12, cnode, base + 8).expect("a grandchild's chunk");

    // Revoking empties the account and ends its children.
    assert_eq!(account::revoke(control), Ok(()));
    assert!(
        empty(base + 5) && empty(base + 8),
        "revoked chunks are gone"
    );
    assert!(empty(base + 6), "a revoked child's capability is gone");
    assert_eq!(
        account::usage(base + 6),
        Err(Error::Call(sap_rt::sys::Error(error::FAILED_LOOKUP)))
    );
    assert_eq!(account::usage(child).map(|u| u.used), Ok(0));
    let d = account::allocate(child, 12, cnode, base + 5).expect("a revoked account still works");
    let _ = (c, d);

    // Destroying ends it, and gives its reservation back.
    assert_eq!(account::destroy(control), Ok(()));
    assert!(empty(base + 5), "a destroyed account's chunks are gone");
    assert!(
        empty(child) && empty(control),
        "a destroyed account's capabilities are gone"
    );
    assert_eq!(account::usage(info.account), Ok(before));
    for s in [child, control, base + 6, base + 7] {
        let _ = slot(s).delete();
    }
    println!("memory accounts: reservations, limits, chunks, release, revoke and destroy behave");
    check_controllers_children(info);
    check_deep_accounts(info);
}

/// Children made through an account's control: they outlive the account being
/// emptied and ended, still charged above it. What the holder makes doesn't,
/// however it is made.
fn check_controllers_children(info: &Env) {
    let base = info.empty.start;
    let cnode = process_slot::CNODE;
    let usage = || account::usage(info.account).expect("check's own account");
    let before = usage();

    let (parent, control) = (base, base + 1);
    let made = account::child(info.account, MIB, MIB, cnode, parent);
    assert_eq!(made, Ok(()), "an account");
    let (kept, kept_control) = (base + 2, base + 3);
    let made = account::child_by_control(control, 64 * KIB, 128 * KIB, cnode, kept);
    assert_eq!(made, Ok(()), "a controller's child");
    account::allocate(kept, 12, cnode, base + 4).expect("a chunk of it");

    // The holder's child, and one made through that child's control.
    let made = account::child(parent, 256 * KIB, 256 * KIB, cnode, base + 5);
    assert_eq!(made, Ok(()), "the holder's child");
    let made = account::child_by_control(base + 6, 64 * KIB, 64 * KIB, cnode, base + 7);
    assert_eq!(made, Ok(()), "a child made through its control");
    account::allocate(base + 7, 12, cnode, base + 9).expect("a chunk of it");

    assert_eq!(account::revoke(control), Ok(()));
    assert!(empty(base + 5) && empty(base + 7), "the holder's go");
    assert!(empty(base + 9), "with their chunks");
    assert!(!empty(kept) && !empty(base + 4), "the controller's stays");
    assert_eq!(account::usage(parent).map(|u| u.used), Ok(4 * KIB));

    // Ending the holder's child first doesn't make what is under it the
    // controller's.
    let made = account::child(parent, 256 * KIB, 256 * KIB, cnode, base + 5);
    assert_eq!(made, Ok(()), "the holder's child again");
    let made = account::child_by_control(base + 6, 64 * KIB, 64 * KIB, cnode, base + 7);
    assert_eq!(made, Ok(()), "a child made through its control again");
    assert_eq!(account::destroy(base + 6), Ok(()));
    assert!(!empty(base + 7), "moved up to the holder's account");
    assert_eq!(account::revoke(control), Ok(()));
    assert!(empty(base + 7), "and gone with what it holds");

    // Ended, the account leaves its controller's child to the one above.
    assert_eq!(account::destroy(control), Ok(()));
    assert!(empty(parent) && !empty(base + 4), "the child outlives it");
    assert_eq!(usage().used, before.used + 4 * KIB, "still charged above");
    let taken = account::child(info.account, 0, MIB, cnode, base + 5);
    assert_eq!(taken, Ok(()), "the account above works on");
    assert_eq!(account::destroy(base + 6), Ok(()));

    assert_eq!(account::destroy(kept_control), Ok(()));
    assert!(empty(base + 4), "until it is ended itself");
    assert_eq!(usage(), before, "nothing is left");
    for index in 0..10 {
        let _ = slot(base + index).delete();
    }
    println!("accounts made through an account's control outlive it, charged to the one above");
}

/// A long chain of accounts, each a child of the last, ended from the top: the
/// memory manager takes no more of its stack for it than for one.
fn check_deep_accounts(info: &Env) {
    const DEPTH: usize = 1000;
    let cnode = process_slot::CNODE;
    let before = account::usage(info.account);
    let (top, control) = (info.empty.start, info.empty.start + 1);
    assert_eq!(account::child(info.account, 0, MIB, cnode, top), Ok(()));

    // Only the last one's capabilities are kept, in either of two places.
    let places = [info.empty.start + 2, info.empty.start + 4];
    let mut last = top;
    for level in 0..DEPTH {
        let next = places[level % 2];
        for index in [next, next + 1] {
            let _ = slot(index).delete();
        }
        assert_eq!(account::child(last, 0, MIB, cnode, next), Ok(()));
        last = next;
    }

    assert_eq!(account::destroy(control), Ok(()));
    assert!(empty(last), "the last account goes with the first");
    assert_eq!(account::usage(info.account), before);
    for index in 0..6 {
        let _ = slot(info.empty.start + index).delete();
    }
    println!("a chain of {DEPTH} accounts ends with its first");
}
