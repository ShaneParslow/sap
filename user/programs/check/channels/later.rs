//! Calls that their server answers later (`sap_rpc::Waiting`): by the kernel, and on
//! channels, whose clients may have no room for the answers. The server is a `Gate`
//! (`interfaces/test/gate.capnp`), first one by itself, then one that asks that one and never
//! waits for it (`sap_rpc::Asker`).

use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::rpc::gate::Client;
use sap_rpc::{Caller, Connection, Error, Give, Import, Kind, OPEN_CALLS, Stash, Window};
use sap_rt::channels::{MAX_ANSWER, Room};
use sap_rt::sys::yield_now;
use sap_rt::{account, println, slots};

use super::wait_until_used;
use crate::Env;
use crate::processes::{Component, Ended, Mode, To, peer_bootstrap, start, stop, wait};

/// The size of the answers, in bytes: eight of them are twice what a ring holds.
const SIZE: usize = 4000;

pub fn check_later(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let (bootstrap, length) = peer_bootstrap(Mode::ServeGate, 0);
    let gate = Component {
        routes: &[To::Serve],
        exports: &["gate"],
        takes_channels: true,
        stack_pages: 8,
        ..Component::new("gate", &info.peer_hash, &bootstrap[..length])
    };
    let (gate_handle, gate) = start(info, &gate, &[]).expect("start");
    let (bootstrap, length) = peer_bootstrap(Mode::RelayGate, 0);
    let relay = Component {
        routes: &[To::Serve, To::Passed(0)],
        exports: &["gate"],
        takes_channels: true,
        stack_pages: 8,
        ..Component::new("relay", &info.peer_hash, &bootstrap[..length])
    };
    let (relay_handle, relay) = start(info, &relay, &[gate]).expect("start");

    check_calls(gate, 0);
    // What the relay asked for a client that is gone, it doesn't take back.
    check_calls(relay, 2);
    check_gone(relay, gate_handle);

    stop(relay_handle);
    assert_eq!(wait(relay_handle), Ok(Ended::Stopped));
    for handle in [gate_handle, relay_handle] {
        slots::free_range(handle, 2);
    }
    wait_until_used(info, before);
    println!(
        "a server answers calls later, by the kernel and on channels, once there is an answer and \
         room for it, also with what it asks another server for, which it never waits for"
    );
}

/// A place for a channel, and the memory for calls on it, as many open at once as may be.
pub struct Place {
    first: usize,
    room: Room,
    buffer: Vec<u64>,
    stash: Vec<u64>,
    words: Vec<u64>,
}

impl Place {
    pub fn new() -> Self {
        let first = slots::alloc_range(Room::slots(1)).expect("slots");
        Place {
            first,
            room: Room::new(first, 1).expect("room for a channel"),
            buffer: vec![0; MAX_ANSWER],
            stash: vec![0; OPEN_CALLS * MAX_ANSWER],
            words: vec![0; MAX_ANSWER],
        }
    }

    /// A channel to `server`, its object on that, and memory for a call.
    pub fn connect(&mut self, server: usize) -> (Connection<'_>, Import, &mut [u64]) {
        let opened = self.room.open(0, server, &mut self.buffer);
        // Every one may have a deadline.
        let opened = opened.expect("a channel").timed();
        let stash = Stash {
            words: &mut self.stash,
            window: Window::NONE,
        };
        let mut connection = opened.expect("a timer").connect(Window::NONE, stash);
        let object = connection.adopt(Give::copy(server), &mut self.words);
        (connection, object.expect("adopt"), &mut self.words)
    }

    /// Give the slots back.
    pub fn end(self) {
        drop(self.room);
        slots::free_range(self.first, Room::slots(1));
    }
}

/// Calls on `server`, with a client that goes while two of its calls wait: `left` of them
/// wait on.
fn check_calls(server: usize, left: u32) {
    let mut place = Place::new();
    let (mut connection, object, words) = place.connect(server);

    // As many as may be open wait, and none is answered before it may be. Then all are, though
    // there isn't room for all of the answers at once.
    let mut gate = Client(connection.object(&object));
    let questions = core::array::from_fn::<_, { OPEN_CALLS - 1 }, _>(|number| {
        let started = gate.start_pass(words, |mut params, _| {
            params.set_number(number as u8);
            params.set_size(SIZE as u32);
        });
        started.expect("start")
    });
    assert_eq!(open(&mut gate, words, 0), Ok(OPEN_CALLS as u32 - 1));
    assert_eq!(open(&mut gate, words, 3), Ok(OPEN_CALLS as u32 - 1));
    assert_eq!(open(&mut gate, words, 0), Ok(OPEN_CALLS as u32 - 4));
    assert_eq!(open(&mut gate, words, 4), Ok(OPEN_CALLS as u32 - 4));

    for (number, question) in questions.into_iter().enumerate().rev() {
        let passed = connection.wait(question, words).expect("an answer");
        let data = passed.get().expect("results").get_data().expect("data");
        assert!(data.len() == SIZE && data.iter().all(|&byte| byte == number as u8));
    }

    // One that is waited for goes by the kernel, and an answer too long for that on the
    // channel.
    for size in [10, SIZE, 10] {
        let mut gate = Client(connection.object(&object));
        assert_eq!(open(&mut gate, words, 1), Ok(0));
        let passed = pass(&mut gate, words, size);
        assert_eq!(passed, Ok(size));
    }

    // Two calls that nobody will hear the answers to.
    let mut gate = Client(connection.object(&object));
    for _ in 0..2 {
        let started = gate.start_pass(words, |mut params, _| params.set_size(1));
        let _ = started.expect("start");
    }
    assert_eq!(open(&mut gate, words, 0), Ok(2));
    drop(connection);
    let (mut connection, object, words) = place.connect(server);
    let mut gate = Client(connection.object(&object));
    while open(&mut gate, words, 0) != Ok(left) {
        yield_now();
    }
    assert_eq!(open(&mut gate, words, left), Ok(left));
    assert_eq!(open(&mut gate, words, 0), Ok(0));

    drop(connection);
    place.end();
}

/// The relay's answers once the other gate is gone: to a call that waited for it, and to
/// later ones.
fn check_gone(relay: usize, gate_handle: usize) {
    let mut place = Place::new();
    let (mut connection, object, words) = place.connect(relay);
    let mut gate = Client(connection.object(&object));
    let started = gate.start_pass(words, |mut params, _| params.set_size(1));
    let started = started.expect("start");
    assert_eq!(open(&mut gate, words, 0), Ok(1));

    stop(gate_handle);
    assert_eq!(wait(gate_handle), Ok(Ended::Stopped));
    let is_gone = |result: Result<(), Error>| matches!(result, Err(Error::Exception(e)) if e.kind == Kind::Disconnected);
    let waited = connection.wait(started, words).map(drop);
    assert!(is_gone(waited), "{waited:?}");
    let mut gate = Client(connection.object(&object));
    assert!(is_gone(pass(&mut gate, words, 1).map(drop)));

    drop(connection);
    place.end();
}

/// Let `count` calls through: how many waited.
fn open(gate: &mut Client<impl Caller>, words: &mut [u64], count: u32) -> Result<u32, Error> {
    let opened = gate.open(words, |mut params, _| params.set_count(count))?;
    Ok(opened.get()?.get_waiting())
}

/// A call that is waited for, for `size` bytes: how many came.
fn pass(gate: &mut Client<impl Caller>, words: &mut [u64], size: usize) -> Result<usize, Error> {
    let passed = gate.pass(words, |mut params, _| params.set_size(size as u32))?;
    let data = passed.get()?.get_data();
    Ok(data.map_err(|_| Error::Malformed)?.len())
}
