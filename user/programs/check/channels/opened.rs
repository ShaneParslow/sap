//! Channels the supervisor makes between components (`sap_rt::channels`):
//! check, as a client, opens them to a `peer` the supervisor runs, and to the
//! log; and what happens to them when either end's process is gone.

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::rpc::{calls, log};
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_interfaces::words;
use sap_process::process_slot;
use sap_ring::as_bytes_mut;
use sap_rpc::{Connection, Error, Give, MAX_CAPABILITIES, Object, Stash, Window};
use sap_rt::abi::fault;
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::account::ACCOUNT_COST;
use sap_rt::channels::{self, Room};
use sap_rt::sys::yield_now;
use sap_rt::{account, println, slots};

use super::slot;
use crate::Env;
use crate::accounts::used_and_unreserved;
use crate::components::peer_capnp::peer_bootstrap;
use crate::processes::{
    Component, Ended, Mode, To, add, compose, crash, enact, peer_bootstrap, start, start_call,
    stop, wait,
};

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
    wait_until_used(info, before);
    let is_empty = |index| slot(index).identify().is_err();
    assert!((first..first + count).all(is_empty), "nothing is left");
    slots::free_range(first, count);

    check_limit(info);
    check_kept_channel(info);
    check_orphaned_channel(info);
    println!(
        "the supervisor makes channels between clients and servers, one for each client; each end \
         hears when the other is gone, a restarted server takes new ones, and nothing is left of \
         them"
    );
}

/// Wait until check's account has `expected` bytes in use: a server lets go of
/// a client that is gone in its own time.
fn wait_until_used(info: &Env, expected: u64) {
    const TRIES: usize = 100_000;
    let used = || account::usage(info.account).expect("check's account").used;
    for _ in 0..TRIES {
        if used() == expected {
            return;
        }
        yield_now();
    }
    assert_eq!(used(), expected, "the memory in use");
}

/// A client has at most `CHANNELS` channels open, each to another server; the
/// next is refused until one is done with.
fn check_limit(info: &Env) {
    const CHANNELS: usize = 4;
    let (bootstrap, len) = peer_bootstrap(Mode::ServeOpened, 0);
    let names = ["server0", "server1", "server2", "server3", "server4"];
    let servers = names.map(|name| {
        let serves = Component {
            routes: &[To::Serve("calls")],
            exports: &["calls"],
            reservation: 0,
            ..Component::new(name, &info.peer_hash, &bootstrap[..len])
        };
        start(info, &serves, &[]).expect("start")
    });

    let first = slots::alloc_range(Room::slots(CHANNELS + 1)).expect("slots");
    let room = Room::new(first, ROOM, CHANNELS + 1).expect("room for channels");
    let last = servers[CHANNELS].1;
    let mut buffers = [[0; 8]; CHANNELS];
    let mut places = 0..CHANNELS;
    let mut channels = buffers.each_mut().map(|buffer| {
        let place = places.next().expect("a place for each");
        let channel = room.open(place, servers[place].1, buffer);
        Some(channel.expect("as many as it may"))
    });
    let refused = room.open(CHANNELS, last, &mut [0; 8]).map(drop);
    assert_eq!(refused, Err(channels::Error::Refused), "one too many");

    // The memory is there again once the server lets go of its end, too.
    channels[0] = None;
    let mut opened = Err(channels::Error::Refused);
    while opened.is_err() {
        yield_now();
        opened = room.open(CHANNELS, last, &mut [0; 8]).map(drop);
    }

    drop(channels);
    drop(room);
    slots::free_range(first, Room::slots(CHANNELS + 1));
    for (handle, _) in servers {
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped));
        slots::free_range(handle, 2);
    }
}

/// What the supervisor takes for a channel.
const CHANNEL: u64 = 64 << 10;

/// A client that ends, and then the component that started it, while the
/// server keeps the channel: all their memory comes back but the channel, which
/// whoever started the second pays for from then on, until the server is gone.
fn check_orphaned_channel(info: &Env) {
    let before @ (used_before, _) = used_and_unreserved(info);
    let (bootstrap, len) = peer_bootstrap(Mode::OpenAndExit, 0);
    let client = Component {
        routes: &[To::Client("keeper", "service")],
        reservation: 0,
        ..Component::new("client", &info.peer_hash, &bootstrap[..len])
    };
    let (call, call_len) = start_call(&client);

    let mut scratch = [0u64; MAX_MESSAGE_LENGTH];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut bootstrap = message.init_root::<peer_bootstrap::Builder>();
    bootstrap.set_endpoint(0);
    let mut mode = bootstrap.init_mode();
    mode.set_start_and_exit(words::bytes(&call[..call_len]));
    let starter = Component {
        routes: &[To::Supervisor, To::Client("keeper", "service")],
        reservation: 3 << 20,
        ..Component::new(
            "starter",
            &info.peer_hash,
            message.get_segments_for_output()[0],
        )
    };

    let (handle, _) = start(info, &starter, &[]).expect("start");
    assert_eq!(wait(handle), Ok(Ended::Exited(0)), "it had a channel");
    slots::free(handle);
    let used = account::usage(info.account).expect("check's account").used;
    let kept = CHANNEL + ACCOUNT_COST;
    assert_eq!(used, used_before + kept, "the channel outlives both");

    // The server fails, and with it its end goes.
    assert!(crash(info.keeper).is_err(), "it answers nothing");
    wait_until_used(info, used_before);
    assert_eq!(used_and_unreserved(info), before, "no account is left");
}

/// A client that ends while its server keeps the channel: the client's memory
/// comes back, and the channel stays, still paid for by whoever started the
/// client, until the server is gone.
fn check_kept_channel(info: &Env) {
    /// What the supervisor needs for any component, with the account that is in,
    /// the memory a peer is built from, and what the server takes for its reply
    /// object.
    const FIXED: u64 = (32 << 10) + ACCOUNT_COST;
    const PEER: u64 = 1 << 20;
    const PAGE: u64 = 4 << 10;

    let used = || account::usage(info.account).expect("check's account").used;
    let before_all @ (before, _) = used_and_unreserved(info);
    let (keeps, keeps_len) = peer_bootstrap(Mode::KeepChannels, 0);
    let (leaves, leaves_len) = peer_bootstrap(Mode::OpenAndExit, 0);
    let server = Component {
        routes: &[To::Serve("calls")],
        exports: &["calls"],
        ..Component::new("keeps", &info.peer_hash, &keeps[..keeps_len])
    };
    let client = Component {
        routes: &[To::Client("keeps", "calls")],
        ..Component::new("leaves", &info.peer_hash, &leaves[..leaves_len])
    };

    let (cap, handle) = compose(info, &[]).expect("compose");
    assert_eq!((add(cap, &server), add(cap, &client)), (0, 0), "add");
    assert_eq!(used(), before + 2 * FIXED, "what they cost, not started");
    assert_eq!(enact(cap), 0, "enact");
    // The server's own account is left, too.
    let server = PEER + PAGE + ACCOUNT_COST;
    wait_until_used(info, before + server + 2 * FIXED + CHANNEL);
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    let after = used_and_unreserved(info);
    assert_eq!(after, before_all, "nothing is left without the server");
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
