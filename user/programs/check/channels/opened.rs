//! Channels the supervisor makes between components (`sap_rt::channels`):
//! check, as a client, opens them to a `peer` the supervisor runs, and to the
//! log; what happens to them when either end's process is gone; and calls on them
//! with a deadline.

use alloc::vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::component_capnp::PROGRAM_PRIORITY;
use sap_interfaces::rpc::{calls, log};
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_process::process_slot;
use sap_ring::{as_bytes, as_bytes_mut};
use sap_rpc::{
    Caller, Connection, Error, Give, Import, MAX_CAPABILITIES, OPEN_CALLS, Object, OnConnection,
    Sent, Stash, Window, label,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{fault, rights};
use sap_rt::account::ACCOUNT_COST;
use sap_rt::channels::{self, MAX_ANSWER, Room};
use sap_rt::sys::yield_now;
use sap_rt::{account, println, slots, sys};

use super::slot;
use crate::Env;
use crate::accounts::used_and_unreserved;
use crate::components::peer_capnp::peer_bootstrap;
use crate::processes::{
    Component, Ended, Mode, To, add, compose, crash, describe, enact, peer_bootstrap, start, stop,
    wait,
};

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
    let room = Room::new(first, 2).expect("room for channels");

    check_log_channel(info, &room);
    check_undeclared(info, &room);
    check_server(info, &room, window);

    drop(room);
    wait_until_used(info, before);
    let is_empty = |index| slot(index).identify().is_err();
    assert!((first..first + count).all(is_empty), "nothing is left");
    slots::free_range(first, count);

    check_limit(info);
    check_deadlines(info);
    check_kept_channel(info);
    check_orphaned_channel(info);
    println!(
        "the supervisor makes channels between clients and servers, one for each client; each end \
         hears when the other is gone, a restarted server takes new ones, a client gives up on one \
         that doesn't answer, and nothing is left of them"
    );
}

/// Wait until check's account has `expected` bytes in use: a server lets go of
/// a client that is gone in its own time.
pub fn wait_until_used(info: &Env, expected: u64) {
    let end = sys::time() + 10 * info.timer_hz;
    let used = || account::usage(info.account).expect("check's account").used;
    while used() != expected && sys::time() < end {
        yield_now();
    }
    assert_eq!(used(), expected, "the memory in use");
}

/// What check's account has in use once that has stayed the same for a while: once servers
/// have let go of the clients that are gone.
pub fn settled_use(info: &Env) -> u64 {
    let used = || account::usage(info.account).expect("check's account").used;
    let quiet = info.timer_hz / 4;
    let mut last = used();
    let mut since = sys::time();
    while sys::time() < since + quiet {
        yield_now();
        let now = used();
        if now != last {
            last = now;
            since = sys::time();
        }
    }
    last
}

/// A client has at most `CHANNELS` channels open, each to another server; the
/// next is refused until one is done with.
fn check_limit(info: &Env) {
    const CHANNELS: usize = 4;
    let (bootstrap, len) = peer_bootstrap(Mode::ServeOpened, 0);
    let names = ["server0", "server1", "server2", "server3", "server4"];
    let servers = names.map(|name| {
        let serves = Component {
            routes: &[To::Serve],
            exports: &["calls"],
            takes_channels: true,
            stack_pages: 8,
            reservation: 0,
            ..Component::new(name, &info.peer_hash, &bootstrap[..len])
        };
        start(info, &serves, &[]).expect("start")
    });

    let first = slots::alloc_range(Room::slots(CHANNELS + 1)).expect("slots");
    let room = Room::new(first, CHANNELS + 1).expect("room for channels");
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

/// Calls with a deadline: to a server that answers, and to one that accepted the
/// channel and does nothing.
fn check_deadlines(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let modes = [
        ("answers", Mode::ServeOpened),
        ("silent", Mode::KeepChannels),
        ("full", Mode::KeepChannels),
    ];
    let servers = modes.map(|(name, mode)| {
        let (bootstrap, len) = peer_bootstrap(mode, 0);
        let serves = Component {
            routes: &[To::Serve],
            exports: &["calls"],
            takes_channels: true,
            stack_pages: 8,
            reservation: 0,
            ..Component::new(name, &info.peer_hash, &bootstrap[..len])
        };
        start(info, &serves, &[]).expect("start")
    });
    let [(_, answers), (_, silent), (_, full)] = servers;

    let count = Room::slots(modes.len()) + MAX_CAPABILITIES;
    let first = slots::alloc_range(count).expect("slots");
    let window = Window {
        space: process_slot::CNODE,
        first: first + Room::slots(modes.len()),
        count: MAX_CAPABILITIES,
    };
    let room = Room::new(first, modes.len()).expect("room for channels");
    let mut buffers = [[0; WORDS]; 3];
    let [one, other, last] = &mut buffers;
    with_deadlines(info, &room, answers, one, window);
    without_waiting(info, &room, [answers, silent], one, window);
    without_answers(info, &room, silent, other);
    without_room(info, &room, full, last);

    drop(room);
    slots::free_range(first, count);
    for (handle, _) in servers {
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped));
        slots::free_range(handle, 2);
    }
    // The timers went with the channels.
    wait_until_used(info, before);
}

/// All kinds of calls to a server that answers, before the deadline; and some
/// whose answers come too late, which the next call doesn't take for its own.
fn with_deadlines(info: &Env, room: &Room, server: usize, buffer: &mut [u64], window: Window) {
    let opened = room.open(0, server, buffer).expect("a channel");
    let mut connection = opened.connect(window, Stash::none());
    connection.set_deadline(Some(u64::MAX));
    let mut memory = [0; WORDS];
    let adopted = connection.adopt(Give::copy(server), &mut memory);
    assert_eq!(adopted, Err(Error::NoTimer), "it can't wait until then");
    drop(connection);

    let opened = loop {
        // Until the server has let go of the first one.
        match room.open(0, server, buffer) {
            Ok(opened) => break opened,
            Err(_) => yield_now(),
        }
    };
    let opened = opened.timed().expect("a timer");
    let mut connection = opened.connect(window, Stash::none());
    connection.set_deadline(Some(sys::time() + 60 * info.timer_hz));
    let object = connection.adopt(Give::copy(server), &mut memory);
    let object = object.expect("adopt");
    check_calls_on(&mut connection, &object);

    // A server on another CPU may have answered by the time that this one looks: then it
    // is the answer to this call. A call that was given up doesn't stay open.
    connection.set_deadline(Some(0));
    let mut late = 0;
    let mut number = 0;
    while late < 2 * OPEN_CALLS {
        number += 1;
        let mut client = calls::Client(connection.object(&object));
        let result = if number % 2 == 0 {
            client.add(&mut memory, |mut params, _| params.set_a(number))
        } else {
            let started = client.start_add(&mut memory, |mut params, _| params.set_a(number));
            connection.wait(started.expect("start"), &mut memory)
        };
        match result {
            Ok(sum) => {
                let sum = sum.get().expect("a sum").get_sum();
                assert_eq!(sum, u64::from(number), "the answer to another call");
            }
            Err(error) => {
                assert_eq!(error, Error::TimedOut, "an answer too late");
                late += 1;
            }
        }
    }
    connection.set_deadline(None);
    check_calls_on(&mut connection, &object);
}

/// Channels opened without waiting for their servers. One server hears of its channel by
/// the supervisor's signal alone, as all calls go through the ring; the other never does,
/// which takes no longer than the client waits for an answer.
fn without_waiting(
    info: &Env,
    room: &Room,
    [answers, silent]: [usize; 2],
    buffer: &mut [u64],
    window: Window,
) {
    let mut memory = [0; WORDS];
    let own = process_slot::PARENT;
    let opened = loop {
        // Until the server has let go of the last one.
        match room.open_for(own, 0, answers, buffer) {
            Ok(opened) => break opened,
            Err(_) => yield_now(),
        }
    };
    let opened = opened.timed().expect("a timer");
    let mut connection = opened.connect(window, Stash::none());
    connection.set_deadline(Some(sys::time() + 60 * info.timer_hz));
    let object = connection.adopt(Give::copy(answers), &mut memory);
    let object = object.expect("a server that heard of the channel");
    check_calls_on(&mut connection, &object);
    drop(connection);

    let opened = room.open_for(own, 1, silent, buffer);
    let opened = opened.expect("a channel").timed().expect("a timer");
    let mut connection = opened.connect(Window::NONE, Stash::none());
    connection.set_deadline(Some(sys::time() + info.timer_hz / 50));
    let adopted = connection.adopt(Give::copy(silent), &mut memory);
    assert_eq!(adopted, Err(Error::TimedOut), "a server that doesn't look");
}

/// Calls to a server that never answers.
fn without_answers(info: &Env, room: &Room, server: usize, buffer: &mut [u64]) {
    let opened = room.open(1, server, buffer).expect("a channel");
    let opened = opened.timed().expect("a timer");
    let mut connection = opened.connect(Window::NONE, Stash::none());
    let mut memory = [0; WORDS];

    // Each waits as long as it says, whatever the ones before it said: a timer
    // set to an earlier deadline doesn't end a later one.
    let millisecond = info.timer_hz / 1000;
    for wait in [20, 60, 5, 0] {
        let start = sys::time();
        connection.set_deadline(Some(start + wait * millisecond));
        let result = log::Client(&mut connection).write(&mut memory, |_, _| ());
        assert_eq!(result.map(drop), Err(Error::TimedOut), "no answer");
        let took = (sys::time() - start) / millisecond;
        assert!((wait..wait + 1000).contains(&took), "{took} ms, not {wait}");
    }

    // One that doesn't fit the ring goes in part, and no other can follow it.
    const LONGER: usize = 40_000;
    let text = vec![b'.'; LONGER];
    let text = core::str::from_utf8(&text).unwrap();
    let mut memory = vec![0; LONGER / 8 + WORDS];
    connection.set_deadline(Some(sys::time() + 20 * millisecond));
    for error in [Error::TimedOut, Error::Closed] {
        let written = log::Client(&mut connection).write(&mut memory, |params, _| {
            params.init_text(LONGER as u32).push_str(text);
        });
        assert_eq!(written.map(drop), Err(error), "a call that was cut short");
    }
}

/// More calls than the ring has room for, to a server that takes none: those that
/// weren't sent at all don't break the channel.
fn without_room(info: &Env, room: &Room, server: usize, buffer: &mut [u64]) {
    /// Together longer than the ring.
    const CALLS: usize = 20;
    let opened = room.open(2, server, buffer).expect("a channel");
    let opened = opened.timed().expect("a timer");
    let mut connection = opened.connect(Window::NONE, Stash::none());
    connection.set_deadline(Some(sys::time() + info.timer_hz / 50));

    let text = [b'.'; LONG];
    let text = core::str::from_utf8(&text).unwrap();
    let mut memory = [0; WORDS];
    for number in 0..CALLS {
        let written = log::Client(&mut connection).write(&mut memory, |params, _| {
            params.init_text(LONG as u32).push_str(text);
        });
        let late = Err(Error::TimedOut);
        assert_eq!(written.map(drop), late, "call {number}");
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
    let description = describe(&client);

    let mut scratch = [0u64; MAX_MESSAGE_LENGTH];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut bootstrap = message.init_root::<peer_bootstrap::Builder>();
    bootstrap.set_endpoint(0);
    let mut mode = bootstrap.init_mode();
    mode.set_start_and_exit(as_bytes(&description));
    let starter = Component {
        routes: &[To::Supervisor, To::Client("keeper", "service")],
        reservation: 3 << 20,
        // For what it starts.
        max_priority: PROGRAM_PRIORITY,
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
/// client, until the server is gone. Of the client itself nothing is left, though their
/// composition goes on.
fn check_kept_channel(info: &Env) {
    /// What the supervisor needs for any component, with the account that is in,
    /// the memory a peer is built from, and what the server takes for its reply
    /// object.
    const FIXED: u64 = (4 << 10) + ACCOUNT_COST;
    const PEER: u64 = 1 << 20;
    const PAGE: u64 = 4 << 10;

    let used = || account::usage(info.account).expect("check's account").used;
    let before_all = used_and_unreserved(info);
    let (keeps, keeps_len) = peer_bootstrap(Mode::KeepChannels, 0);
    let (leaves, leaves_len) = peer_bootstrap(Mode::OpenAndExit, 0);
    let server = Component {
        routes: &[To::Serve],
        exports: &["calls"],
        takes_channels: true,
        stack_pages: 8,
        ..Component::new("keeps", &info.peer_hash, &keeps[..keeps_len])
    };
    let client = Component {
        routes: &[To::Client("keeps", "calls")],
        ..Component::new("leaves", &info.peer_hash, &leaves[..leaves_len])
    };

    let (cap, handle) = compose(info, &[]).expect("compose");
    let before = used();
    assert!(before > before_all.0, "a composition isn't free");
    assert_eq!(
        (add(cap, &server), add(cap, &client)),
        (Ok(()), Ok(())),
        "add"
    );
    assert_eq!(used(), before + 2 * FIXED, "what they cost, not started");
    assert_eq!(enact(cap), Ok(()), "enact");
    // The server with its own account, and the client's channel on the client's.
    let server = FIXED + PEER + PAGE + ACCOUNT_COST;
    wait_until_used(info, before + server + CHANNEL + ACCOUNT_COST);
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
    let opened = room.open(0, info.log, &mut buffer).expect("the log's");
    let mut connection = opened.connect(Window::NONE, Stash::none());
    let object = connection.adopt(Give::copy(info.log), &mut memory);
    let object = object.expect("the capability to the log");

    check_dying_clients(info);

    let text = [b'.'; LONG];
    let text = core::str::from_utf8(&text).unwrap();
    let mut log = log::Client(connection.object(&object));
    let written = log.write(&mut memory, |params, _| {
        let mut line = params.init_text(LONG as u32 + 1);
        line.push_str(text);
        line.push_str("\n");
    });
    written.map(drop).expect("a long line");
}

/// A server whose export doesn't say that it takes channels gets none, though
/// this one would: others may take the badge of a connection for a client's.
fn check_undeclared(info: &Env, room: &Room) {
    let (bootstrap, len) = peer_bootstrap(Mode::ServeOpened, 0);
    let serves = Component {
        routes: &[To::Serve],
        exports: &["calls"],
        stack_pages: 8,
        ..Component::new("undeclared", &info.peer_hash, &bootstrap[..len])
    };
    let (handle, server) = start(info, &serves, &[]).expect("start");
    let refused = room.open(0, server, &mut [0; 8]).map(drop);
    assert_eq!(refused, Err(channels::Error::Refused), "it takes none");

    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    slots::free_range(handle, 2);
}

/// A server that a client opens channels to, over and over, and that fails
/// and is restarted, then stopped, with one open.
fn check_server(info: &Env, room: &Room, window: Window) {
    let (bootstrap, len) = peer_bootstrap(Mode::ServeOpened, 0);
    let serves = Component {
        routes: &[To::Serve],
        exports: &["calls"],
        takes_channels: true,
        stack_pages: 8,
        on_end: OnEnd::Restart,
        ..Component::new("opened", &info.peer_hash, &bootstrap[..len])
    };
    let (handle, server) = start(info, &serves, &[]).expect("start");
    let mut buffer = [0; WORDS];
    let mut memory = [0; WORDS];

    for _ in 0..MANY {
        let mut connection = connect(room, server, &mut buffer, window);
        let object = connection.adopt(Give::copy(server), &mut memory);
        check_calls_on(&mut connection, &object.expect("adopt"));
    }
    check_objects(room, server, window);

    let mut connection = connect(room, server, &mut buffer, window);
    let object = connection.adopt(Give::copy(server), &mut memory);
    let object = object.expect("adopt");
    for refused in [server, process_slot::PARENT, process_slot::ACCOUNT] {
        let result = room.open(1, refused, &mut [0; WORDS]).map(drop);
        assert_eq!(
            result,
            Err(channels::Error::Refused),
            "a second one, and capabilities to no server"
        );
    }

    // It fails: what was sent to it is lost, and the next one, behind the
    // same export, doesn't have the channel.
    let mut client = calls::Client(connection.object(&object));
    client.stop(&mut memory, |_, _| ()).map(drop).expect("stop");
    let failed = client.add(&mut memory, |_, _| ()).map(drop);
    assert!(matches!(failed, Err(Error::Kernel(_))), "{failed:?}");
    let short = client.add(&mut memory, |_, _| ()).map(drop);
    assert_eq!(short, Err(Error::Closed), "a channel to the old one");
    assert_eq!(reverse(&mut client), Err(Error::Closed), "a long call");
    drop(connection);

    let mut connection = connect(room, server, &mut buffer, window);
    let foreign = calls::Client(connection.object(&object)).add(&mut memory, |_, _| ());
    assert!(is_refused(foreign.map(drop)), "a number of the last one's");
    let object = connection.adopt(Give::copy(server), &mut memory);
    let object = object.expect("adopt");
    check_calls_on(&mut connection, &object);

    // It is stopped for good.
    stop(handle);
    let started = calls::Client(connection.object(&object)).start_add(&mut memory, |_, _| ());
    let ended = started.and_then(|sum| connection.wait(sum, &mut memory).map(drop));
    assert_eq!(ended, Err(Error::Closed), "its server is gone");
    drop(connection);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    slots::free_range(handle, 2);
}

/// A connection to the server that `server` calls, in place 0 of `room`.
fn connect<'r>(
    room: &'r Room,
    server: usize,
    buffer: &'r mut [u64],
    window: Window,
) -> Connection<'r> {
    let opened = room.open(0, server, buffer).expect("open");
    opened.connect(window, Stash::none())
}

/// Whether the server itself refused a call.
fn is_refused(result: Result<(), Error>) -> bool {
    matches!(result, Err(Error::Exception(_)))
}

/// What the objects of a connection are, and that a channel gives its client no
/// more than its capabilities do. `server` calls the server.
fn check_objects(room: &Room, server: usize, window: Window) {
    let mut buffer = [0; WORDS];
    let mut memory = [0; WORDS];
    let badge_of = |client: &mut calls::Client<OnConnection>| {
        let mut memory = [0; WORDS];
        let badge = client.who_am_i(&mut memory, |_, _| ())?;
        Ok::<_, Error>(badge.get()?.get_badge())
    };
    let mut by_kernel = calls::Client(Object {
        capability: server,
        window,
    });
    let who = by_kernel.who_am_i(&mut memory, |_, _| ()).expect("who");
    let own_badge = who.get().unwrap().get_badge();
    drop(who);

    // Another object of the server's, as a capability of check's own, and
    // copies of it: one like it, and one that can't pass capabilities.
    let given = slots::alloc_range(4).expect("slots");
    let (copy, weak, minted) = (given + 1, given + 2, given + 3);
    let next = by_kernel.next(&mut memory, |_, _| ()).expect("next");
    let arrived = next.get().unwrap().calls_slot(&next.capabilities());
    let arrived = arrived.expect("a capability, without a connection");
    slot(given).move_from(slot(arrived)).expect("keep it");
    drop(next);
    slot(copy)
        .copy_from(slot(given), rights::ALL)
        .expect("copy");
    slot(weak)
        .copy_from(slot(given), rights::WRITE | rights::GRANT_REPLY)
        .expect("a weaker copy");

    // The server's own capability opens a channel, a weaker one doesn't.
    let refused = room.open(0, weak, &mut buffer).map(drop);
    assert_eq!(refused, Err(channels::Error::Refused), "it can't grant");
    let opened = room.open(0, given, &mut buffer).expect("open with its own");
    let on_channel = opened.server;
    let mut connection = opened.connect(window, Stash::none());

    // It gives access to nothing by itself, by the kernel and through the ring.
    let nothing = calls::Client(&mut connection).who_am_i(&mut memory, |_, _| ());
    assert!(
        is_refused(nothing.map(drop)),
        "the connection isn't an object"
    );
    let mut direct = calls::Client(Object::new(on_channel));
    let nothing = direct.who_am_i(&mut memory, |_, _| ());
    assert!(is_refused(nothing.map(drop)), "nor its capability");
    let long = reverse(&mut calls::Client(&mut connection));
    assert!(is_refused(long), "nor through the ring");
    for refused in [weak, on_channel, process_slot::ACCOUNT, process_slot::NULL] {
        let result = connection.adopt(Give::copy(refused), &mut memory);
        assert!(is_refused(result.map(drop)), "not to be adopted");
    }

    // What it brings is what the capability is to; the server gives numbers.
    let adopt = |connection: &mut Connection, capability| {
        connection.adopt(Give::copy(capability), &mut [0; WORDS])
    };
    let first = adopt(&mut connection, server).expect("the export's");
    let second = adopt(&mut connection, copy).expect("the server's own");
    let badge = badge_of(&mut calls::Client(connection.object(&first)));
    assert_eq!(badge, Ok(own_badge));
    let badge = badge_of(&mut calls::Client(connection.object(&second)));
    assert_eq!(badge, Ok(own_badge + 1));
    let next = |connection: &mut Connection, object: &Import, memory: &mut [u64]| {
        let mut client = calls::Client(connection.object(object));
        let next = client.next(memory, |_, _| ()).expect("next");
        let results = next.get().unwrap();
        let given = next.capabilities();
        (results.calls_import(&given), results.calls_slot(&given))
    };
    let (third, arrived) = next(&mut connection, &second, &mut memory);
    assert_eq!(arrived, None, "a number, no capability");
    let third = third.expect("a number");
    let badge = badge_of(&mut calls::Client(connection.object(&third)));
    assert_eq!(badge, Ok(own_badge + 2));

    // Passed to the server, a number and a capability are the same object.
    let who_is = |connection: &mut Connection, sent: Sent| {
        let mut client = calls::Client(connection.object(&first));
        let is = client
            .who_is(&mut [0; WORDS], |mut params, gives| {
                params.give_calls(gives, sent);
            })
            .map(|is| is.get().unwrap().get_badge());
        is.ok()
    };
    assert_eq!(
        who_is(&mut connection, Sent::from(&second)),
        Some(own_badge + 1)
    );
    assert_eq!(
        who_is(&mut connection, Sent::from(&third)),
        Some(own_badge + 2)
    );
    let by_capability = Sent::from(Give::copy(copy));
    assert_eq!(who_is(&mut connection, by_capability), Some(own_badge + 1));
    let foreign = Sent::from(Give::copy(process_slot::ACCOUNT));
    assert_eq!(who_is(&mut connection, foreign), None, "not the server's");

    // A capability to a number that the server gave, which others can use.
    let made = connection.capability(&third, slot(minted), &mut memory);
    made.expect("a capability to it");
    let who = calls::Client(Object::new(minted)).who_am_i(&mut memory, |_, _| ());
    assert_eq!(who.unwrap().get().unwrap().get_badge(), own_badge + 2);
    let brought = connection.capability(&second, slot(copy), &mut memory);
    assert!(is_refused(brought), "the client has that one");

    // With every number in use, an answer brings a capability.
    let (fourth, _) = next(&mut connection, &first, &mut memory);
    let fourth = fourth.expect("the last number");
    let (fifth, arrived) = next(&mut connection, &first, &mut memory);
    assert!(fifth.is_none() && arrived.is_some(), "no number left");
    let full = adopt(&mut connection, server).map(drop);
    assert!(is_refused(full), "nor for one more capability");
    connection.release(fourth).expect("release");
    let again = adopt(&mut connection, copy).expect("room again");

    // Revoked by whoever has the first of them, all that was made from it is
    // gone, on the connection too.
    slot(given).revoke().expect("revoke");
    for revoked in [&second, &again] {
        let badge = badge_of(&mut calls::Client(connection.object(revoked)));
        assert!(is_refused(badge.map(drop)), "revoked");
        assert_eq!(who_is(&mut connection, Sent::from(revoked)), None);
    }
    let badge = badge_of(&mut calls::Client(connection.object(&first)));
    assert_eq!(badge, Ok(own_badge), "another one stays");

    // Once the channel is gone, its capability is to nothing.
    slot(copy)
        .copy_from(slot(on_channel), rights::ALL)
        .expect("copy the connection's");
    drop(connection);
    let mut left = calls::Client(Object::new(copy));
    let mut result = left.who_am_i(&mut memory, |_, _| ()).map(drop);
    while is_refused(result) {
        // The server hears of it in its own time.
        yield_now();
        result = left.who_am_i(&mut memory, |_, _| ()).map(drop);
    }
    let no_channel = Err(Error::Kernel(sys::Error(label::NO_CHANNEL)));
    assert_eq!(result, no_channel, "not a client of the export's");

    for index in given..given + 4 {
        let _ = slot(index).delete();
    }
    slots::free_range(given, 4);
}

/// A short call, a long one, one not waited for at once, and capabilities
/// both ways, on `object`.
fn check_calls_on(connection: &mut Connection, object: &Import) {
    let mut memory = [0; WORDS];
    let client = &mut calls::Client(connection.object(object));
    let sum = client.add(&mut memory, |mut params, _| params.set_a(3));
    assert_eq!(sum.unwrap().get().unwrap().get_sum(), 3);
    reverse(client).expect("a long call");

    let started = client.start_add(&mut memory, |mut params, _| params.set_b(4));
    let sum = client
        .0
        .connection
        .wait(started.expect("start"), &mut memory);
    assert_eq!(sum.unwrap().get().unwrap().get_sum(), 4);

    let stored = client.store(&mut memory, |mut params, gives| {
        params.give_capability(gives, Give::copy(process_slot::ACCOUNT));
    });
    stored.map(drop).expect("store");
    let taken = client.take(&mut memory, |_, _| ()).expect("take");
    let given = taken.get().unwrap().capability_slot(&taken.capabilities());
    let given = given.expect("the capability");
    // Not what is used of it: servers may be letting go of clients meanwhile.
    let sizes = |account| account::usage(account).map(|usage| (usage.reservation, usage.limit));
    assert!(sizes(given).is_ok(), "it is the account");
    assert_eq!(sizes(given), sizes(process_slot::ACCOUNT));
}

/// Have a text turned round that is too long for a kernel call.
fn reverse(client: &mut calls::Client<impl Caller>) -> Result<(), Error> {
    let mut text = [b'x'; LONG];
    text[0] = b'a';
    let text = core::str::from_utf8(&text).unwrap();
    let mut memory = [0; WORDS];
    let reversed = client.reverse(&mut memory, |mut params, _| params.set_text(text))?;
    let reversed = reversed.get().unwrap().get_text().unwrap();
    assert_eq!(reversed.as_bytes().last(), Some(&b'a'));
    Ok(())
}

/// Have `run` use a channel to the server of the object whose capability is in
/// slot `object`: with the connection, whose answers' capabilities arrive in `window`,
/// the object on it, and words for the messages of its calls. Everything is given back
/// afterwards.
pub fn with_channel<R>(
    object: usize,
    window: Window,
    run: impl FnOnce(&mut Connection, &Import, &mut [u64]) -> R,
) -> R {
    let count = Room::slots(1);
    let first = slots::alloc_range(count).expect("slots");
    let room = Room::new(first, 1).expect("room for a channel");
    let mut buffer = vec![0; MAX_ANSWER + 32];
    let mut words = vec![0; MAX_ANSWER + 32];

    let opened = room.open(0, object, &mut buffer).expect("open a channel");
    let mut connection = opened.connect(window, Stash::none());
    let adopted = connection.adopt(Give::copy(object), &mut words);
    let adopted = adopted.expect("adopt the object");
    let done = run(&mut connection, &adopted, &mut words);

    drop(connection);
    drop(room);
    slots::free_range(first, count);
    done
}
