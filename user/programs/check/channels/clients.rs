//! Many clients with a channel to one server at once: a server that takes channels
//! (`sap_rt::channels::Acceptor`) has no number of them at which it is full.

use alloc::format;

use sap_rt::abi::object;
use sap_rt::{account, endpoint, println, slots, untyped};

use super::slot;
use crate::processes::{
    Component, Ended, Mode, To, add, compose, enact, peer_bootstrap, stop, wait,
};
use crate::{Env, untyped_at_least};

/// How many clients: more than servers once had places for.
const CLIENTS: usize = 12;

/// Start that many, which all open a channel and call the server on it, before any of
/// them ends.
pub fn check_many_clients(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let region = untyped_at_least(info, 16);
    let called = slots::alloc_range(1 + CLIENTS).expect("slots");
    let made = untyped::retype(region, object::ENDPOINT, 0, slot(called), 1);
    made.expect("an endpoint");
    let replies = called + 1;
    let made = untyped::retype(region, object::REPLY, 0, slot(replies), CLIENTS);
    made.expect("reply objects");

    let (bootstrap, len) = peer_bootstrap(Mode::ServeOpened, 0);
    let server = Component {
        routes: &[To::Serve],
        exports: &["calls"],
        takes_channels: true,
        stack_pages: 8,
        reservation: 0,
        ..Component::new("popular", &info.peer_hash, &bootstrap[..len])
    };
    let (composition, handle) = compose(info, &[called]).expect("compose");
    assert_eq!(add(composition, &server), Ok(()), "add the server");
    let (bootstrap, len) = peer_bootstrap(Mode::OpenAndStay, 0);
    for index in 0..CLIENTS {
        let name = format!("client{index}");
        let client = Component {
            routes: &[To::Client("popular", "calls"), To::Passed(0)],
            stack_pages: 8,
            reservation: 0,
            ..Component::new(&name, &info.peer_hash, &bootstrap[..len])
        };
        assert_eq!(add(composition, &client), Ok(()), "add a client");
    }

    assert_eq!(enact(composition), Ok(()), "enact");
    // None is answered, so all of them keep their channels.
    for reply in replies..replies + CLIENTS {
        let call = endpoint::recv(called, reply, &mut []).expect("a client's call");
        assert_eq!(call.info.label(), 5, "what the server answered it");
    }

    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    assert_eq!(used(), before, "their memory comes back");
    slots::free_range(composition, 2);
    slot(region).revoke().expect("revoke");
    slots::free_range(called, 1 + CLIENTS);
    println!("{CLIENTS} clients of one server have a channel to it at once");
}
