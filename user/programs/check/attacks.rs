//! What a component that may start others could do to stop the supervisor or
//! the resolver, which everything depends on. Each of these did, once. After
//! each, the supervisor still answers and has its memory back.

use alloc::format;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::methods::compositions;
use sap_interfaces::supervisor_capnp::compositions::add_params;
use sap_interfaces::supervisor_capnp::{OnEnd, Status};
use sap_interfaces::{resolver_capnp, words};
use sap_process::process_slot;
use sap_ring::as_bytes_mut;
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::cnode::SlotRef;
use sap_rt::{account, endpoint, println, slots, untyped};

use crate::accounts::used_and_unreserved;
use crate::processes::{
    Component, Ended, Mode, To, add, compose, enact, fill, peer_bootstrap, start, stop, wait,
};
use crate::resolver::resolve_nothing;
use crate::{Env, slot, untyped_at_least};

/// More than the supervisor keeps of anything.
const MANY: usize = 100;

/// Try them all.
pub fn check_attacks(info: &Env) {
    let before = used_and_unreserved(info);

    pass_own_endpoint(info);
    take_back_endpoints(info);
    start_many(info);
    add_many(info);
    // The first is small enough to read, but too large to keep.
    send_shared_lists(info, 2);
    send_shared_lists(info, 6);

    let (_, handle) = compose(info, &[]).expect("the supervisor still composes");
    end(handle);
    let after = used_and_unreserved(info);
    assert_eq!(after, before, "the attacks cost nothing afterwards");
    println!("a component that starts others can't stop the supervisor or the resolver");
}

/// Stop the composition `handle` is to.
fn end(handle: usize) {
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
}

/// An endpoint of its own where the resolver expects a composition: a call on
/// it would never be answered.
fn pass_own_endpoint(info: &Env) {
    let region = untyped_at_least(info, 16);
    let own = slots::alloc().expect("slot");
    // Depth 0 names the CNode itself as the destination.
    let cnode = SlotRef {
        root: process_slot::CNODE,
        index: 0,
        depth: 0,
    };
    untyped::retype(region, object::ENDPOINT, 0, cnode, own, 1).expect("an endpoint");

    let bad = resolver_capnp::Status::BadRequest as usize;
    assert_eq!(resolve_nothing(info, own), bad, "its own endpoint");
    assert_eq!(
        resolve_nothing(info, info.supervisor),
        bad,
        "another object"
    );
    slot(region).revoke().expect("revoke");
    slots::free(own);

    let (compositions, handle) = compose(info, &[]).expect("compose");
    let ok = resolver_capnp::Status::Ok as usize;
    assert_eq!(resolve_nothing(info, compositions), ok, "a composition");
    end(handle);
}

/// Releasing, by its number, the memory the supervisor made the endpoints of a
/// composition's members from.
fn take_back_endpoints(info: &Env) {
    let (bootstrap, length) = peer_bootstrap(Mode::Restartable, 0);
    let server = Component {
        routes: &[To::Serve("service")],
        exports: &["service"],
        ..Component::new("server", &info.peer_hash, &bootstrap[..length])
    };
    let (bootstrap, length) = peer_bootstrap(Mode::Exit(0), 0);
    let client = Component {
        routes: &[To::Client("server", "service")],
        on_end: OnEnd::EndComposition,
        ..Component::new("client", &info.peer_hash, &bootstrap[..length])
    };
    let (cap, handle) = compose(info, &[]).expect("compose");
    let ok = Status::Ok as usize;
    assert_eq!((add(cap, &client), add(cap, &server)), (ok, ok), "add");

    // Chunks are numbered in order, whoever they are for.
    let chunk = slots::alloc().expect("slot");
    let next = account::allocate(info.account, 12, process_slot::CNODE, chunk).expect("a chunk");
    let taken = account::release(info.account, next.id - 1);
    let none = Err(account::Error::Refused(account::Status::NoSuchChunk));
    assert_eq!(taken, none, "memory it pays for isn't its own to release");
    account::release(info.account, next.id).expect("release");
    slots::free(chunk);

    assert_eq!(enact(cap), ok, "the endpoints are still there");
    assert_eq!(wait(handle), Ok(Ended::Exited(0)));
}

/// More instances than the supervisor runs at once: beside those of the boot
/// request, there is room for `RUNNING`.
fn start_many(info: &Env) {
    const RUNNING: usize = 11;
    let (bootstrap, length) = peer_bootstrap(Mode::Restartable, 0);
    let mut handles = Vec::new();
    let refused = (0..MANY).find_map(|index| {
        let name = format!("many{index}");
        let component = Component {
            routes: &[To::Serve("service")],
            exports: &["service"],
            on_end: OnEnd::Restart,
            reservation: 0,
            ..Component::new(&name, &info.peer_hash, &bootstrap[..length])
        };
        match start(info, &component, &[]) {
            Ok((handle, _)) => {
                handles.push(handle);
                None
            }
            Err(status) => Some(status),
        }
    });
    assert_eq!(refused, Some(Status::Full as usize), "too many instances");
    assert_eq!(handles.len(), RUNNING, "as many as it says it runs");
    for handle in handles {
        end(handle);
    }
}

/// Components added and never started, which the supervisor keeps in its own
/// memory.
fn add_many(info: &Env) {
    let (cap, handle) = compose(info, &[]).expect("compose");
    let refused = (0..MANY).find_map(|index| {
        let name = format!("many{index}");
        let component = Component::new(&name, &info.peer_hash, &[0; 512]);
        Some(add(cap, &component)).filter(|&status| status != 0)
    });
    assert_eq!(refused, Some(Status::Full as usize), "too many members");
    end(handle);
}

/// A short message that describes a huge component: `lists` lists of pointers in
/// which every pointer leads to the next list, so following them all reads each
/// list as often as there are ways to it.
fn send_shared_lists(info: &Env, lists: usize) {
    const LENGTH: usize = 12;

    let mut scratch = [0u64; 128];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let params = message.init_root::<add_params::Builder>();
    let plain = Component::new("shared", &info.peer_hash, &[]);
    fill(params.init_component(), &plain);
    let mut words = [0usize; MAX_MESSAGE_LENGTH];
    let mut end_of_message = words::pack(&message, &mut words).expect("the component fits");

    // A pointer's low half has, from bit 2, how far after itself its struct
    // or list is; a struct pointer's high half starts with the words of data
    // the struct has before its pointers. The bootstrap is the third.
    let target = |words: &[usize], at: usize| at + 1 + (words[at] as u32 >> 2) as usize;
    let params = target(&words, 0);
    let component = target(&words, params);
    let data = words[params] >> 32 & 0xffff;
    let bootstrap = component + data + 2;

    let to_list = |from: usize, list: usize| {
        const OF_POINTERS: usize = 6;
        1 | (list - from - 1) << 2 | OF_POINTERS << 32 | LENGTH << 35
    };
    words[bootstrap] = to_list(bootstrap, end_of_message);
    for list in 0..lists {
        let next = end_of_message + LENGTH;
        // The last list's pointers are null.
        if list + 1 < lists {
            for at in end_of_message..next {
                words[at] = to_list(at, next);
            }
        }
        end_of_message = next;
    }

    let (cap, handle) = compose(info, &[]).expect("compose");
    let message = &words[..end_of_message];
    let reply = endpoint::call(cap, compositions::ADD, message, &[], &mut []).expect("add: call");
    assert_eq!(
        reply.info.label(),
        Status::BadRequest as usize,
        "a component larger than its message"
    );
    end(handle);
}
