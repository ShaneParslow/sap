//! What a component that may start others could do to stop the supervisor or
//! the resolver, which everything depends on. Each of these did, once. After
//! each, the supervisor still answers and has its memory back.

use alloc::format;
use alloc::vec::Vec;

use sap_interfaces::supervisor_capnp::OnEnd;
use sap_rpc::{CALL_WORDS, Exception, label};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::{account, endpoint, println, slots, untyped};

use crate::accounts::used_and_unreserved;
use crate::channels::{is_exception, record};
use crate::processes::{
    Component, Ended, Mode, To, add, add_to, compose, enact, over_limit, peer_bootstrap, start,
    stop, wait,
};
use crate::resolver::resolve_nothing;
use crate::{Env, slot, untyped_at_least};

/// More than the supervisor once kept of anything.
const MANY: usize = 20;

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
    untyped::retype(region, object::ENDPOINT, 0, slot(own), 1).expect("an endpoint");

    let foreign = "what it passed isn't a composition of this supervisor's";
    let bad = Err(Exception::failed(foreign));
    assert_eq!(resolve_nothing(info, own), bad, "its own endpoint");
    assert_eq!(
        resolve_nothing(info, info.supervisor),
        bad,
        "another object"
    );
    slot(region).revoke().expect("revoke");
    slots::free(own);

    let (compositions, handle) = compose(info, &[]).expect("compose");
    let resolved = resolve_nothing(info, compositions);
    assert_eq!(resolved, Ok(()), "a composition");
    end(handle);
}

/// Releasing, by its number, the memory the supervisor made the endpoints of a
/// composition's members from.
fn take_back_endpoints(info: &Env) {
    let (bootstrap, length) = peer_bootstrap(Mode::Restartable, 0);
    let server = Component {
        routes: &[To::Serve],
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
    let ok = Ok(());
    assert_eq!((add(cap, &client), add(cap, &server)), (ok, ok), "add");

    // Chunks are numbered in order, whoever they are for.
    let chunk = slots::alloc().expect("slot");
    let next = account::allocate(info.account, 12, slot(chunk)).expect("a chunk");
    let taken = account::release(info.account, next.id - 1);
    let none = Err(account::Error::Refused(account::Status::NoSuchChunk));
    assert_eq!(taken, none, "memory it pays for isn't its own to release");
    account::release(info.account, next.id).expect("release");
    slots::free(chunk);

    assert_eq!(enact(cap), ok, "the endpoints are still there");
    assert_eq!(wait(handle), Ok(Ended::Exited(0)));
}

/// Many instances and compositions at once: the supervisor has no number of them at
/// which it is full.
fn start_many(info: &Env) {
    let (bootstrap, length) = peer_bootstrap(Mode::Restartable, 0);
    let instances = (0..MANY).map(|index| {
        let name = format!("many{index}");
        let component = Component {
            routes: &[To::Serve],
            exports: &["service"],
            on_end: OnEnd::Restart,
            reservation: 0,
            ..Component::new(&name, &info.peer_hash, &bootstrap[..length])
        };
        let (handle, _) = start(info, &component, &[]).expect("one more instance");
        handle
    });
    let compositions = (0..MANY).map(|_| compose(info, &[]).expect("one more composition").1);

    let handles: Vec<usize> = instances.chain(compositions).collect();
    for handle in handles {
        end(handle);
    }
}

/// Components added and never started, until the memory of who adds them is used up:
/// that pays for what the supervisor writes down.
fn add_many(info: &Env) {
    let (cap, handle) = compose(info, &[]).expect("compose");
    let taken = take_most(info);
    let refused = (0..).find_map(|index| {
        let name = format!("many{index}");
        let component = Component::new(&name, &info.peer_hash, &[0; 512]);
        add(cap, &component).err()
    });
    assert_eq!(refused, Some(over_limit()), "all is used up");
    let none = compose(info, &[]).map(|_| ());
    assert_eq!(none, Err(over_limit()), "compose");

    end(handle);
    for (chunk, id) in taken {
        account::release(info.account, id).expect("release");
        slot(chunk).delete().expect("delete");
        slots::free(chunk);
    }
}

/// Take chunks of the account, each by its slot and number, until less than a
/// megabyte is left.
fn take_most(info: &Env) -> Vec<(usize, u64)> {
    let mut taken = Vec::new();
    for bits in (20..=24).rev() {
        loop {
            let chunk = slots::alloc().expect("slot");
            match account::allocate(info.account, bits, slot(chunk)) {
                Ok(allocated) => taken.push((chunk, allocated.id)),
                Err(_) => {
                    slots::free(chunk);
                    break;
                }
            }
        }
    }
    taken
}

/// A short message that describes a huge component: `lists` lists of pointers in
/// which every pointer leads to the next list, so following them all reads each
/// list as often as there are ways to it.
fn send_shared_lists(info: &Env, lists: usize) {
    const LENGTH: usize = 12;

    // The params are after the call's own words, a pointer to the component.
    let plain = Component::new("shared", &info.peer_hash, &[]);
    let (mut words, mut end_of_message) = record(info, |object| {
        let _ = add_to(object, &plain);
    });

    // A pointer's low half has, from bit 2, how far after itself its struct
    // or list is; a struct pointer's high half starts with the words of data
    // the struct has before its pointers. The bootstrap is the third.
    let component = CALL_WORDS + 1 + (words[CALL_WORDS] as u32 >> 2) as usize;
    let data = (words[CALL_WORDS] >> 32 & 0xffff) as usize;
    let bootstrap = component + data + 2;

    let to_list = |from: usize, list: usize| {
        const OF_POINTERS: u64 = 6;
        let offset = (list - from - 1) as u64;
        1 | offset << 2 | OF_POINTERS << 32 | (LENGTH as u64) << 35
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
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let reply = endpoint::call(cap, label::MESSAGE, message, &[], &mut answer);
    assert_eq!(reply.expect("add: call").info.label(), label::MESSAGE);
    assert!(is_exception(&answer), "a component larger than its message");
    end(handle);
}
