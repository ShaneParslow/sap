//! Calls (`sap-rpc`) through generated clients and servers: a `peer` serves
//! `Calls` (`interfaces/test/calls.capnp`), and check calls it, then sends it
//! what no client would, and then is itself a server whose replies make no
//! sense.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use sap_channel::Channel;
use sap_interfaces::calls_capnp::BADGE;
use sap_interfaces::calls_capnp::calls::{add_params, add_results};
use sap_interfaces::rpc::{calls, log};
use sap_process::process_slot;
use sap_rpc::{
    CALL_WORDS, CAPABILITY_WORDS, Caller, Connection, Error, Give, Kind, MAX_CAPABILITIES, Method,
    OPEN_CALLS, Object, RETURN_WORDS, Stash, Window, label,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{object, rights};
use sap_rt::{endpoint, notification, println, untyped};

use super::hostile::Random;
use super::measure::{microseconds, time};
use super::{Resources, channel_resources, connect_peer, disconnect};
use crate::processes::Mode;
use crate::rt::{SPAWN_SLOTS, spawn};
use crate::{Env, expect, slot};

/// Room for the longest answer that arrives through a channel, and for as
/// many as can be open at once.
const BUFFER_WORDS: usize = 256;
const STASH_WORDS: usize = OPEN_CALLS * BUFFER_WORDS;

/// Memory for the messages of one call.
type Words = [u64; MAX_MESSAGE_LENGTH];

/// The longest text the peer reverses.
const LONGEST: usize = 1800;

pub fn check_calls(info: &Env) {
    let mut buffer = [0u64; BUFFER_WORDS];
    let mut refused = 0;

    // Through the kernel alone; through a channel to a server that listens
    // for both; and through a channel alone.
    for way in [Way::Kernel, Way::Both, Way::Channel] {
        let mut resources = channel_resources(info);
        let peer = connect_peer(&mut resources, Mode::ServeCalls, 1, &mut buffer);
        let test = Test::new(&mut resources, peer.ep);
        if way == Way::Kernel {
            let mut client = calls::Client(test.object);
            check_methods(&test, &mut client);
            check_without_room(&test);
            refused += check_bad_calls(&test);
            check_bad_replies(&test);
            check_bad_channel(&test, peer.channel);
            client.stop(&mut words(), |_, _| ()).expect("stop");
        } else {
            check_connection(&test, peer.channel, way);
            let is_empty = |index| slot(index).identify().is_err();
            let mut stash = test.stash..test.stash + OPEN_CALLS;
            assert!(
                test.is_window_empty() && stash.all(is_empty),
                "nothing is left"
            );
        }
        disconnect(resources);
    }
    check_gone_client(info, &mut buffer);
    println!(
        "calls come back with their results, capabilities or an exception, through the kernel, a \
         channel and both; a server refuses {refused} of 3000 damaged calls and serves on, and a \
         reply that makes no sense is an error"
    );
}

/// What a client sent before it was gone is served, even if the server hears
/// that it is gone first.
fn check_gone_client(info: &Env, buffer: &mut [u64]) {
    let mut resources = channel_resources(info);
    // So that it doesn't run before check waits.
    resources.cpu = None;
    let peer = connect_peer(&mut resources, Mode::ServeCalls, 1, buffer);
    let test = Test::new(&mut resources, peer.ep);
    let given = test.make(0, 60);

    let connection = Connection::new(peer.channel, test.server(Way::Channel), Stash::none());
    let mut client = calls::Client(connection);
    // The server waits by now: it hears this as it wakes, and only then looks
    // into the ring.
    let mut direct = calls::Client(test.object);
    direct.add(&mut words(), |_, _| ()).map(drop).expect("add");
    notification::signal(peer.hang_up).expect("hang up");
    let stored = client.start_store(&mut words(), |mut params, gives| {
        params.give_capability(gives, Give::moved(given));
    });
    stored.map(drop).expect("start");

    let taken = direct.take(&mut words(), |_, _| ()).map(drop);
    taken.expect("what a client that is gone had stored");
    drop(client);
    disconnect(resources);
}

/// How calls reach the peer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Kernel,
    Both,
    Channel,
}

/// Time a call with two numbers and one with a long text, each way, through
/// generated client and server.
pub fn measure_methods(info: &Env) {
    let mut buffer = [0u64; BUFFER_WORDS];
    let [direct, both, channel] = [Way::Kernel, Way::Both, Way::Channel].map(|way| {
        let mut resources = channel_resources(info);
        let peer = connect_peer(&mut resources, Mode::ServeCalls, 1, &mut buffer);
        let test = Test::new(&mut resources, peer.ep);
        let times = match way {
            Way::Kernel => time_methods(info, &mut calls::Client(test.object), 100),
            _ => {
                let server = test.server(way);
                let connection = Connection::new(peer.channel, server, Stash::none());
                time_methods(info, &mut calls::Client(connection), LONGEST)
            }
        };
        disconnect(resources);
        times
    });

    println!(
        "a call of a method, with two numbers: by the kernel {}, on a connection {}, on one over \
         a channel alone {}; with {LONGEST} bytes of text both ways: {}, {}",
        microseconds(direct.0),
        microseconds(both.0),
        microseconds(channel.0),
        microseconds(both.1),
        microseconds(channel.1)
    );
}

/// The times of `add`, and of `reverse` on `len` bytes.
fn time_methods(info: &Env, client: &mut calls::Client<impl Caller>, len: usize) -> (u64, u64) {
    let text = [b'x'; LONGEST];
    let text = core::str::from_utf8(&text[..len]).unwrap();
    let mut memory = [0; BUFFER_WORDS];
    let add = time(info, |id| {
        let sum = client.add(&mut memory, |mut params, _| params.set_a(id as u32));
        assert_eq!(sum.unwrap().get().unwrap().get_sum(), id);
    });
    let reverse = time(info, |_| {
        let reversed = client.reverse(&mut memory, |mut params, _| params.set_text(text));
        reversed.map(drop).expect("reverse");
    });
    (add, reverse)
}

/// What every way of calling has to do.
fn check_methods(test: &Test, client: &mut calls::Client<impl Caller>) {
    check_results(client);
    check_failures(client);
    check_capability_fields(test, client);
}

fn words() -> Words {
    [0; MAX_MESSAGE_LENGTH]
}

struct Test {
    /// The peer's object.
    object: Object,
    /// An endpoint of check's, for capabilities to send.
    endpoint: usize,
    /// Empty slots.
    scratch: usize,
    /// Empty slots for capabilities in a connection's stash.
    stash: usize,
    puppet: Puppet,
}

impl Test {
    fn new(resources: &mut Resources, ep: usize) -> Self {
        let from = resources.parent.untyped;
        let slots = &mut resources.slots;
        let mut take = |count: usize| {
            slots.next += count;
            slots.next - count
        };
        let endpoint = take(1);
        let made = untyped::retype(from, object::ENDPOINT, 0, slot(endpoint), 1);
        expect("endpoint", made, Ok(()));

        let capability = take(1);
        let rights = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;
        let minted = slot(capability).mint_from(slot(ep), rights, BADGE);
        expect("the peer's object", minted, Ok(()));

        let window = Window {
            space: process_slot::CNODE,
            first: take(MAX_CAPABILITIES),
            count: MAX_CAPABILITIES,
        };
        let (scratch, stash) = (take(4), take(OPEN_CALLS));
        Test {
            object: Object { capability, window },
            endpoint,
            scratch,
            stash,
            puppet: Puppet::new(resources, window),
        }
    }

    /// What a connection calls to reach the peer this way.
    fn server(&self, way: Way) -> Object {
        let capability = match way {
            Way::Channel => process_slot::NULL,
            _ => self.object.capability,
        };
        Object {
            capability,
            ..self.object
        }
    }

    /// Make a capability with `badge` in scratch slot `i`.
    fn make(&self, i: usize, badge: u64) -> usize {
        let to = self.scratch + i;
        let _ = slot(to).delete();
        let minted = slot(to).mint_from(slot(self.endpoint), rights::WRITE, badge);
        expect("mint", minted, Ok(()));
        to
    }

    /// The badge of the capability in slot `index`; `None` if it is empty.
    fn badge(&self, index: usize) -> Option<u64> {
        slot(index).badge_on(self.endpoint).ok().flatten()
    }

    /// Whether nothing is left in the window.
    fn is_window_empty(&self) -> bool {
        let first = self.object.window.first;
        (first..first + MAX_CAPABILITIES).all(|index| slot(index).identify().is_err())
    }
}

/// Numbers and text there and back, up to the longest message, in memory just
/// large enough.
fn check_results(client: &mut calls::Client<impl Caller>) {
    let mut memory = words();
    let sum = client
        .add(&mut memory, |mut params, _| {
            params.set_a(u32::MAX);
            params.set_b(2);
        })
        .expect("add");
    assert_eq!(sum.get().unwrap().get_sum(), u64::from(u32::MAX) + 2);

    let badge = client.who_am_i(&mut memory, |_, _| ()).expect("who");
    assert_eq!(badge.get().unwrap().get_badge(), BADGE);

    // The struct takes a word for its pointer, the text its length and a zero.
    for len in [0, 1, 7, 8, 100, 500] {
        let text = &"sap is for sapabilities, ".as_bytes().repeat(20)[..len];
        let text = core::str::from_utf8(text).unwrap();
        let body = 1 + (len + 1).div_ceil(8);
        let memory = &mut words()[..CALL_WORDS.max(RETURN_WORDS) + body];
        let reversed = client
            .reverse(memory, |mut params, _| params.set_text(text))
            .expect("reverse");
        let reversed = reversed.get().unwrap().get_text().unwrap();
        assert!(reversed.to_str().unwrap().chars().eq(text.chars().rev()));
    }
}

/// Every way a call fails, and that the next one is fine.
fn check_failures(client: &mut calls::Client<impl Caller>) {
    let mut memory = words();
    let result = client.fail(&mut memory, |mut params, _| {
        params.set_reason("because");
    });
    let Err(Error::Exception(exception)) = result.map(drop) else {
        panic!("an exception");
    };
    assert_eq!(
        (exception.kind, exception.reason()),
        (Kind::Failed, "because")
    );

    // A method the server doesn't have, one the interface doesn't, and
    // another interface.
    let missing = client.missing(&mut memory, |_, _| ()).map(drop);
    let unknown = Method {
        interface: calls::INTERFACE,
        ordinal: 99,
    };
    let unknown = client
        .0
        .call::<add_params::Owned, add_results::Owned>(unknown, &mut words(), |_, _| ())
        .map(drop);
    let other = log::Client(&mut client.0)
        .write(&mut words(), |mut params, _| params.set_text("hello"))
        .map(drop);
    for result in [missing, unknown, other] {
        let kind = match result {
            Err(Error::Exception(exception)) => Some(exception.kind),
            _ => None,
        };
        assert_eq!(kind, Some(Kind::Unimplemented));
    }

    // No object at all, and one that isn't an endpoint: the kernel answers.
    for capability in [process_slot::NULL, process_slot::TCB] {
        let mut nothing = calls::Client(Object::new(capability));
        let result = nothing.add(&mut memory, |_, _| ()).map(drop);
        assert!(matches!(result, Err(Error::Kernel(_))), "{result:?}");
    }

    let text = client.reverse(&mut memory, |mut params, _| params.set_text("on"));
    assert_eq!(text.unwrap().get().unwrap().get_text().unwrap(), "no");
}

/// Capability fields: which is which, moved and copied, missing ones, and
/// that a reply's are deleted with it unless taken.
fn check_capability_fields(test: &Test, client: &mut calls::Client<impl Caller>) {
    let mut memory = words();
    let (first, second) = (test.make(0, 10), test.make(1, 11));

    let swapped = client
        .swap(&mut memory, |mut params, gives| {
            params.give_second(gives, Give::moved(second));
            params.give_first(gives, Give::copy(first));
        })
        .expect("swap");
    assert_eq!(test.badge(first), Some(10), "a copy leaves the original");
    assert_eq!(test.badge(second), None, "a moved capability is gone");
    let results = swapped.get().unwrap();
    let given = swapped.capabilities();
    let (now_first, now_second) = (results.first_slot(&given), results.second_slot(&given));
    assert_eq!(now_first.and_then(|index| test.badge(index)), Some(11));
    assert_eq!(now_second.and_then(|index| test.badge(index)), Some(10));

    // One is taken, the other goes with the reply.
    let kept = slot(second).move_from(slot(now_first.unwrap()));
    expect("keep", kept, Ok(()));
    drop(swapped);
    assert_eq!(test.badge(second), Some(11), "one taken is kept");
    assert!(test.is_window_empty(), "the rest is deleted");

    // One field left empty, and one with nothing to give.
    let swapped = client
        .swap(&mut memory, |mut params, gives| {
            params.give_first(gives, Give::copy(process_slot::NULL));
        })
        .map(|reply| {
            let results = reply.get().unwrap();
            let given = reply.capabilities();
            (results.first_slot(&given), results.second_slot(&given))
        });
    assert!(!matches!(swapped, Ok((Some(_), _) | (_, Some(_)))));

    // Kept by the server between calls, and given up.
    for badge in [20, 21] {
        let given = test.make(2, badge);
        let stored = client.store(&mut memory, |mut params, gives| {
            params.give_capability(gives, Give::moved(given));
        });
        stored.map(drop).expect("store");
    }
    let taken = client.take(&mut memory, |_, _| ()).expect("take");
    let index = taken
        .get()
        .unwrap()
        .capability_slot(&taken.capabilities())
        .expect("what was stored");
    assert_eq!(test.badge(index), Some(21));
    drop(taken);
    let again = client.take(&mut memory, |_, _| ()).map(drop);
    assert!(matches!(again, Err(Error::Exception(_))), "only once");
}

/// A caller with no room for the capability in its results: the call is fine,
/// the capability missing, and gone from the server all the same.
fn check_without_room(test: &Test) {
    let mut client = calls::Client(test.object);
    let mut memory = words();
    let given = test.make(2, 22);
    let stored = client.store(&mut memory, |mut params, gives| {
        params.give_capability(gives, Give::moved(given));
    });
    stored.map(drop).expect("store");

    let mut without = calls::Client(Object::new(test.object.capability));
    let taken = without.take(&mut memory, |_, _| ()).expect("take");
    let index = taken.get().unwrap().capability_slot(&taken.capabilities());
    assert_eq!(index, None, "nowhere to arrive");
    drop(taken);
    let again = client.take(&mut memory, |_, _| ()).map(drop);
    assert!(matches!(again, Err(Error::Exception(_))), "not kept");
}

/// Calls through a channel: all that calls do, and several open at once.
fn check_connection(test: &Test, channel: Channel<'_>, way: Way) {
    let server = test.server(way);
    let mut kept = [0; STASH_WORDS];
    let stash = Stash {
        words: &mut kept,
        window: Window {
            space: process_slot::CNODE,
            first: test.stash,
            count: OPEN_CALLS,
        },
    };
    let mut client = calls::Client(Connection::new(channel, server, stash));
    check_methods(test, &mut client);

    check_open_calls(&mut client);
    check_order(test, &mut client);
    check_long_answers(test, &mut client);
    check_kept_capabilities(test, &mut client);

    // The server ends: calls fail, now and later. Not by CALL: nothing here
    // destroys a process that ended, as a supervisor does, so its caller
    // would never hear (`check_restart` checks that).
    let _ = client.stop(&mut words(), |_, _| ());
    if way == Way::Channel {
        for _ in 0..2 {
            let result = client.add(&mut words(), |_, _| ()).map(drop);
            assert_eq!(result, Err(Error::Closed));
        }
    }
}

/// The answers to several calls, waited for in another order than they were
/// made, with a call that is waited for in between.
fn check_open_calls(client: &mut calls::Client<Connection<'_>>) {
    let mut memory = words();
    let start = |client: &mut calls::Client<Connection<'_>>, number: usize| {
        client.start_add(&mut words(), |mut params, _| {
            params.set_a(number as u32);
            params.set_b(1000);
        })
    };
    let mut questions: [_; OPEN_CALLS] =
        core::array::from_fn(|i| Some(start(client, i).expect("start")));
    let result = start(client, 0).map(|_| ());
    assert_eq!(result, Err(Error::TooManyOpen));

    let sum = client
        .add(&mut memory, |mut params, _| params.set_a(5))
        .expect("a call while others are open");
    assert_eq!(sum.get().unwrap().get_sum(), 5);

    for i in [3, 0, 7, 1, 2, 6, 5, 4] {
        let question = questions[i].take().unwrap();
        let sum = client.0.wait(question, &mut memory).expect("wait");
        assert_eq!(sum.get().unwrap().get_sum(), 1000 + i as u64);
    }
}

/// Calls are served in the order they were made, whichever way they went: the
/// ones started go through the ring, the last perhaps in the CALL.
fn check_order(test: &Test, client: &mut calls::Client<Connection<'_>>) {
    for round in 0..20 {
        let mut memory = words();
        let badges = [100 + round, 200 + round, 300 + round];
        let mut stores = [const { None }; 3];
        for (i, badge) in badges.into_iter().enumerate() {
            let given = test.make(0, badge);
            let question = client.start_store(&mut memory, |mut params, gives| {
                params.give_capability(gives, Give::moved(given));
            });
            stores[i] = Some(question.expect("start"));
        }

        let taken = client.take(&mut memory, |_, _| ()).expect("take");
        let results = taken.get().unwrap();
        let index = results.capability_slot(&taken.capabilities());
        let badge = index.and_then(|index| test.badge(index));
        assert_eq!(badge, Some(badges[2]), "the one stored last");
        drop(taken);
        for question in stores.into_iter().flatten() {
            let stored = client.0.wait(question, &mut memory).map(drop);
            stored.expect("store");
        }
    }
}

/// More answers than the ring holds, each as long as they get, before any is
/// read: the server waits with the rest, also when a call comes by CALL.
fn check_long_answers(test: &Test, client: &mut calls::Client<Connection<'_>>) {
    let text = [b'x'; LONGEST];
    let text = core::str::from_utf8(&text).unwrap();
    let mut memory = [0; 300];
    let mut questions: [_; OPEN_CALLS - 1] = core::array::from_fn(|_| {
        let question = client.start_reverse(&mut memory, |mut params, _| params.set_text(text));
        Some(question.expect("start"))
    });

    // The last two depend on their order.
    let given = test.make(0, 50);
    let stored = client.start_store(&mut memory, |mut params, gives| {
        params.give_capability(gives, Give::moved(given));
    });
    let stored = stored.expect("start");
    let taken = client.take(&mut memory, |_, _| ()).map(drop);
    taken.expect("a call behind them");
    client.0.wait(stored, &mut memory).map(drop).expect("store");
    for question in &mut questions {
        let question = question.take().unwrap();
        let reversed = client.0.wait(question, &mut memory).expect("wait");
        let reversed = reversed.get().unwrap().get_text().unwrap();
        assert!(reversed.as_bytes() == text.as_bytes(), "whole");
    }

    // One the server refuses, for its length, and one that fits.
    let too_long = client.reverse(&mut memory, |mut params, _| {
        params.set_text(core::str::from_utf8(&[b'y'; LONGEST + 1]).unwrap());
    });
    assert!(matches!(too_long.map(drop), Err(Error::Exception(_))));
    let long = client.reverse(&mut memory, |mut params, _| params.set_text(text));
    long.map(drop).expect("the longest");
}

/// Capabilities in an answer that waits in the stash; one never waited for is
/// deleted with the connection (`check_calls` looks).
fn check_kept_capabilities(test: &Test, client: &mut calls::Client<Connection<'_>>) {
    let mut memory = words();
    for badge in [30, 31] {
        let given = test.make(0, badge);
        let stored = client.store(&mut memory, |mut params, gives| {
            params.give_capability(gives, Give::moved(given));
        });
        stored.map(drop).expect("store");
        let question = client.start_take(&mut memory, |_, _| ()).expect("start");
        // Arrives after it, so the other is in the stash.
        client.add(&mut memory, |_, _| ()).map(drop).expect("add");
        if badge == 31 {
            continue;
        }
        let taken = client.0.wait(question, &mut memory).expect("wait");
        let results = taken.get().unwrap();
        let index = results.capability_slot(&taken.capabilities());
        assert_eq!(index.and_then(|index| test.badge(index)), Some(30));
    }
}

/// A client that breaks the rules of its channel, after sending calls that
/// aren't: each is refused, then the server closes that channel, and serves
/// others.
fn check_bad_channel(test: &Test, mut channel: Channel<'_>) {
    let mut random = Random(13);
    for id in 0..200u64 {
        let len = random.below(300);
        let mut body = [0u8; 300];
        body.fill_with(|| random.next() as u8);
        channel.send(1, id, &body[..len]).expect("send");
        let answer = channel.receive().expect("an answer");
        assert_eq!((answer.kind, answer.id), (1, id));
    }

    // Not an RPC message at all: no answer, and no more.
    channel.send(2, 0, &[]).expect("send");
    channel.send(1, 1, &[]).expect("send");
    let sum = calls::Client(test.object)
        .add(&mut words(), |mut params, _| params.set_a(1))
        .map(|sum| sum.get().unwrap().get_sum());
    assert_eq!(sum, Ok(1), "others are served");
    assert_eq!(channel.try_receive(), Ok(None), "it isn't any more");
}

/// Calls that a client can send without `sap-rpc`: noise, and a good call
/// with a few bits changed or cut short. The server answers every one, and
/// afterwards still serves. Returns how many it refused.
fn check_bad_calls(test: &Test) -> usize {
    let given = test.make(0, 40);
    let (good, good_len) = test.puppet.record(|object| {
        let _ = calls::Client(object).store(&mut words(), |mut params, gives| {
            params.give_capability(gives, Give::copy(given));
        });
    });
    assert_eq!(good_len, CALL_WORDS + 1 + 1 + CAPABILITY_WORDS, "its size");

    let mut random = Random(7);
    let mut refused = 0;
    for round in 0..3000 {
        let mut message = good;
        let mut len = good_len;
        match round % 3 {
            0 => {
                len = random.below(MAX_MESSAGE_LENGTH + 1);
                message[..len].fill_with(|| random.next());
            }
            1 => {
                for _ in 0..=random.below(3) {
                    message[random.below(good_len)] ^= 1 << random.below(64);
                }
            }
            _ => len = random.below(good_len),
        }

        let mut answer = [0; MAX_MESSAGE_LENGTH];
        let gives = [Give::copy(test.endpoint)];
        let gives = &gives[..round / 3 % 2];
        let capability = test.object.capability;
        let reply = endpoint::call(
            capability,
            label::MESSAGE,
            &message[..len],
            gives,
            &mut answer,
        );
        let reply = reply.expect("the server answers");
        assert_eq!(reply.info.label(), label::MESSAGE);
        refused += usize::from(is_exception(&answer));
    }

    let mut memory = words();
    let sum = calls::Client(test.object).add(&mut memory, |mut params, _| {
        params.set_a(1);
        params.set_b(1);
    });
    assert_eq!(sum.unwrap().get().unwrap().get_sum(), 2, "still serving");
    refused
}

/// Whether the RPC message in `answer` says that the call failed.
pub fn is_exception(answer: &[u64]) -> bool {
    // The return's first word, after those that lead to it, ends in its kind.
    const EXCEPTION: u64 = 1;
    answer[3] >> 48 == EXCEPTION
}

/// The message that the call `call` makes on the object it is given, which answers
/// nothing that makes sense: its words, and how many.
pub fn record(info: &Env, call: impl FnOnce(Object)) -> ([u64; MAX_MESSAGE_LENGTH], usize) {
    let mut resources = channel_resources(info);
    let puppet = Puppet::new(&mut resources, Window::NONE);
    let recorded = puppet.record(call);
    disconnect(resources);
    recorded
}

/// A thread of check's that answers calls with whatever it is told to, and
/// shows what it was called with.
struct Puppet {
    object: Object,
}

/// The last message the puppet received, and the reply it gives: a label, a
/// length and the words. Only one side touches them at a time, as a call
/// passes from one to the other.
static RECEIVED: Exchange = Exchange::new();
static REPLY: Exchange = Exchange::new();

struct Exchange {
    label: AtomicUsize,
    len: AtomicUsize,
    words: [AtomicU64; MAX_MESSAGE_LENGTH],
}

impl Exchange {
    const fn new() -> Self {
        Exchange {
            label: AtomicUsize::new(0),
            len: AtomicUsize::new(0),
            words: [const { AtomicU64::new(0) }; MAX_MESSAGE_LENGTH],
        }
    }

    fn set(&self, label: usize, words: &[u64]) {
        self.label.store(label, Ordering::Relaxed);
        self.len.store(words.len(), Ordering::Relaxed);
        for (to, &word) in self.words.iter().zip(words) {
            to.store(word, Ordering::Relaxed);
        }
    }

    /// The label, the words and how many of them count.
    fn get(&self) -> (usize, [u64; MAX_MESSAGE_LENGTH], usize) {
        let words = core::array::from_fn(|i| self.words[i].load(Ordering::Relaxed));
        let len = self.len.load(Ordering::Relaxed);
        (self.label.load(Ordering::Relaxed), words, len)
    }
}

impl Puppet {
    fn new(resources: &mut Resources, window: Window) -> Self {
        let from = resources.parent.untyped;
        // Its endpoint, its reply object, and a capability it gives.
        let first = resources.slots.next;
        resources.slots.next += 3 + SPAWN_SLOTS;
        let made = untyped::retype(from, object::ENDPOINT, 0, slot(first), 1);
        expect("endpoint", made, Ok(()));
        let made = untyped::retype(from, object::REPLY, 0, slot(first + 1), 1);
        expect("reply object", made, Ok(()));
        let copied = slot(first + 2).copy_from(slot(first), rights::WRITE);
        expect("a capability to give", copied, Ok(()));

        let args = [first, 0, 0];
        let place = spawn(from, first + 3, puppet, args);
        resources.addresses.push(place);
        Puppet {
            object: Object {
                capability: first,
                window,
            },
        }
    }

    /// The message that the call `call` makes on it is.
    fn record(&self, call: impl FnOnce(Object)) -> ([u64; MAX_MESSAGE_LENGTH], usize) {
        REPLY.set(label::MESSAGE, &[]);
        call(self.object);
        let (received, words, len) = RECEIVED.get();
        assert_eq!(received, label::MESSAGE);
        (words, len)
    }
}

/// The puppet's thread: it receives on `ep` with the reply object in the slot
/// after it, and gives the capability in the next with every reply.
extern "C" fn puppet(ep: usize, _: usize, _: usize) -> ! {
    let (reply, given) = (ep + 1, ep + 2);
    loop {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let Ok(message) = endpoint::recv(ep, reply, &mut words) else {
            continue;
        };
        RECEIVED.set(message.info.label(), &words[..message.info.length()]);

        let (label, words, len) = REPLY.get();
        let _ = endpoint::reply(reply, label, &words[..len], &[Give::copy(given)]);
    }
}

/// Replies no correct server gives. The caller gets an error, or results that
/// can be read or not, and never keeps a capability that came along.
fn check_bad_replies(test: &Test) {
    // A good reply, as the peer sends it.
    let (call, call_len) = test.puppet.record(|object| {
        let _ = calls::Client(object)
            .reverse(&mut words(), |mut params, _| params.set_text("good reply"));
    });
    let mut good = [0; MAX_MESSAGE_LENGTH];
    let capability = test.object.capability;
    let reply = endpoint::call(
        capability,
        label::MESSAGE,
        &call[..call_len],
        &[],
        &mut good,
    );
    let good_len = reply.expect("the peer's reply").info.length();

    let client = calls::Client(test.puppet.object);
    let ask = |memory: &mut [u64]| {
        let reply = client.clone().reverse(memory, |_, _| ())?;
        let text = reply.get()?.get_text().map_err(|_| Error::Malformed)?;
        let is_good = text.to_str() == Ok("ylper doog");
        Ok(is_good)
    };
    REPLY.set(label::MESSAGE, &good[..good_len]);
    assert_eq!(ask(&mut words()), Ok(true));

    // Another kind of message, none at all, one too long for the caller's
    // memory, and an answer to another question.
    let mut other_question = good;
    other_question[3] ^= 1;
    REPLY.set(label::MESSAGE, &call[..call_len]);
    assert_eq!(ask(&mut words()), Err(Error::Malformed), "a call");
    REPLY.set(label::MESSAGE, &[]);
    assert_eq!(ask(&mut words()), Err(Error::Malformed), "nothing");
    REPLY.set(label::MESSAGE, &[0; MAX_MESSAGE_LENGTH]);
    let mut memory = [0; CALL_WORDS + 1];
    assert_eq!(ask(&mut memory), Err(Error::TooLong));
    REPLY.set(label::MESSAGE, &other_question[..good_len]);
    assert_eq!(ask(&mut words()), Err(Error::Malformed), "another question");

    let mut random = Random(11);
    for round in 0..3000 {
        let mut message = good;
        let mut len = good_len;
        match round % 3 {
            0 => {
                len = random.below(MAX_MESSAGE_LENGTH + 1);
                message[..len].fill_with(|| random.next());
            }
            1 => message[random.below(good_len)] ^= 1 << random.below(64),
            _ => len = random.below(good_len),
        }
        REPLY.set(label::MESSAGE, &message[..len]);
        let _ = ask(&mut words());
        assert!(test.is_window_empty(), "nothing is kept");
    }
}
