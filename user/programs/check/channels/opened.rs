//! Channels the supervisor makes between components (`sap_rt::channels`):
//! check, as a client, opens them to a `peer` the supervisor runs, and to the
//! log; and what happens to them when either end's process is gone.

use sap_interfaces::rpc::{calls, log};
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_process::process_slot;
use sap_rpc::{Connection, Error, Give, MAX_CAPABILITIES, Object, Stash, Window};
use sap_rt::abi::fault;
use sap_rt::channels::{self, Room};
use sap_rt::{account, println, slots};

use super::slot;
use crate::Env;
use crate::processes::{Component, Ended, Mode, To, peer_bootstrap, start, stop, wait};

/// Where check maps its ends.
const ROOM: usize = 0x3c_0000_0000;

/// More than there may be channels at once, in the log and in all.
const MANY: usize = 17;

/// Room for a call or an answer in words, and a text of more bytes than fit a
/// kernel call.
const WORDS: usize = 400;
const LONG: usize = 1500;

pub fn check_opened(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let count = Room::slots(2) + MAX_CAPABILITIES;
    let first = slots::alloc_range(count).expect("slots");
    let window = Window {
        space: process_slot::CNODE,
        first: first + Room::slots(2),
        count: MAX_CAPABILITIES,
    };
    let room = Room::new(first, ROOM, 2).expect("room for channels");

    check_log_channel(info, &room);
    check_server(info, &room, window);

    drop(room);
    assert_eq!(used(), before, "the memory comes back");
    let is_empty = |index| slot(index).identify().is_err();
    assert!((first..first + count).all(is_empty), "nothing is left");
    slots::free_range(first, count);
    println!(
        "the supervisor makes channels between clients and servers, one for each client; each end \
         hears when the other is gone, a restarted server takes new ones, and nothing is left of \
         them"
    );
}

/// Clients of the log that fault with a channel open leave neither the log
/// nor the supervisor short of any.
fn check_dying_clients(info: &Env) {
    let (bootstrap, len) = peer_bootstrap(Mode::OpenAndCrash, 0);
    let dies = Component {
        routes: &[To::Client("log", "log")],
        ..Component::new("dies", &info.peer_hash, &bootstrap[..len])
    };
    for _ in 0..MANY {
        let (handle, _) = start(info, &dies, &[]).expect("start");
        // It exits if it gets no channel.
        assert_eq!(wait(handle), Ok(Ended::Faulted(fault::VM as u64)));
        slots::free(handle);
    }
}

/// The log takes a long text through a channel, which stays open while other
/// clients come and go.
fn check_log_channel(info: &Env, room: &Room) {
    let mut buffer = [0; WORDS];
    let mut memory = [0; WORDS];
    let channel = room.open(0, info.log, &mut buffer).expect("the log's");
    let server = Object {
        capability: info.log,
        window: Window::NONE,
    };
    let mut log = log::Client(Connection::new(channel, server, Stash::none()));

    check_dying_clients(info);

    let text = [b'.'; LONG];
    let text = core::str::from_utf8(&text).unwrap();
    let written = log.write(&mut memory, |params, _| {
        let mut line = params.init_text(LONG as u32 + 1);
        line.push_str(text);
        line.push_str("\n");
    });
    written.map(drop).expect("a long line");
}

/// A server that a client opens channels to, over and over, and that fails
/// and is restarted, then stopped, with one open.
fn check_server(info: &Env, room: &Room, window: Window) {
    let (bootstrap, len) = peer_bootstrap(Mode::ServeOpened, 0);
    let serves = Component {
        routes: &[To::Serve("calls")],
        exports: &["calls"],
        on_end: OnEnd::Restart,
        ..Component::new("opened", &info.peer_hash, &bootstrap[..len])
    };
    let (handle, server) = start(info, &serves, &[]).expect("start");
    let object = Object {
        capability: server,
        window,
    };
    let mut buffer = [0; WORDS];

    for _ in 0..MANY {
        let channel = room.open(0, server, &mut buffer).expect("open");
        let mut client = calls::Client(Connection::new(channel, object, Stash::none()));
        check_calls_on(&mut client);
    }

    let channel = room.open(0, server, &mut buffer).expect("open");
    for refused in [server, info.supervisor, process_slot::ACCOUNT, handle] {
        let result = room.open(1, refused, &mut [0; WORDS]).map(drop);
        assert_eq!(
            result,
            Err(channels::Error::Refused),
            "a second one, and what isn't an export's"
        );
    }

    // It fails: what was sent to it is lost, and the next one, behind the
    // same export, doesn't have the channel.
    let mut client = calls::Client(Connection::new(channel, object, Stash::none()));
    let mut memory = [0; WORDS];
    client.stop(&mut memory, |_, _| ()).map(drop).expect("stop");
    let failed = client.add(&mut memory, |_, _| ()).map(drop);
    assert!(matches!(failed, Err(Error::Kernel(_))), "{failed:?}");
    let through = reverse(&mut client);
    assert_eq!(through, Err(Error::Closed), "a channel to the old one");
    drop(client);

    let channel = room.open(0, server, &mut buffer).expect("to the new one");
    let mut client = calls::Client(Connection::new(channel, object, Stash::none()));
    check_calls_on(&mut client);

    // It is stopped for good.
    stop(handle);
    let started = client.start_add(&mut memory, |_, _| ());
    let ended = started.and_then(|sum| client.0.wait(sum, &mut memory).map(drop));
    assert_eq!(ended, Err(Error::Closed), "its server is gone");
    drop(client);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    slots::free_range(handle, 2);
}

/// A short call, a long one, one not waited for at once, and capabilities
/// both ways.
fn check_calls_on(client: &mut calls::Client<Connection>) {
    let mut memory = [0; WORDS];
    let sum = client.add(&mut memory, |mut params, _| params.set_a(3));
    assert_eq!(sum.unwrap().get().unwrap().get_sum(), 3);
    reverse(client).expect("a long call");

    let started = client.start_add(&mut memory, |mut params, _| params.set_b(4));
    let sum = client.0.wait(started.expect("start"), &mut memory);
    assert_eq!(sum.unwrap().get().unwrap().get_sum(), 4);

    let stored = client.store(&mut memory, |mut params, gives| {
        params.give_capability(gives, Give::copy(process_slot::ACCOUNT));
    });
    stored.map(drop).expect("store");
    let taken = client.take(&mut memory, |_, _| ()).expect("take");
    let given = taken.get().unwrap().capability_slot(&taken.capabilities());
    let given = given.expect("the capability");
    let account = account::usage(given).expect("it is the account");
    assert_eq!(account, account::usage(process_slot::ACCOUNT).unwrap());
}

/// Have a text turned round that is too long for a kernel call.
fn reverse(client: &mut calls::Client<Connection>) -> Result<(), Error> {
    let mut text = [b'x'; LONG];
    text[0] = b'a';
    let text = core::str::from_utf8(&text).unwrap();
    let mut memory = [0; WORDS];
    let reversed = client.reverse(&mut memory, |mut params, _| params.set_text(text))?;
    let reversed = reversed.get().unwrap().get_text().unwrap();
    assert_eq!(reversed.as_bytes().last(), Some(&b'a'));
    Ok(())
}
