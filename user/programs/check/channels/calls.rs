//! Calls (`sap-rpc`) through generated clients and servers: a `peer` serves
//! `Calls` (`interfaces/test/calls.capnp`), and check calls it, then sends it
//! what no client would, and then is itself a server whose replies make no
//! sense.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_interfaces::calls_capnp::calls::{add_params, add_results};
use sap_interfaces::rpc::{calls, log};
use sap_loader::{Parent, Slots};
use sap_process::process_slot;
use sap_rpc::{
    CALL_WORDS, CAPABILITY_WORDS, Caller, Error, Give, Kind, LABEL, MAX_CAPABILITIES, Method,
    Object, RETURN_WORDS, Window,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{endpoint, println, untyped};

use super::hostile::Random;
use super::{channel_resources, connect_peer, disconnect};
use crate::processes::Mode;
use crate::rt::{SPAWN_SLOTS, spawn};
use crate::{Env, expect, slot};

/// The badge check calls the peer with.
const BADGE: usize = 0x51;

/// Where the puppet's stack is.
const PUPPET: usize = 0x31_0000_0000;

/// Memory for the messages of one call.
type Words = [u64; MAX_MESSAGE_LENGTH];

pub fn check_calls(info: &Env) {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; 64];
    let connection = connect_peer(&parent, &mut slots, Mode::ServeCalls, 1, &mut buffer);
    let test = Test::new(&parent, &mut slots, connection.ep);
    check_results(&test);
    check_failures(&test);
    check_capability_fields(&test);
    let refused = check_bad_calls(&test);
    check_bad_replies(&test);

    test.client().stop(&mut words(), |_, _| ()).expect("stop");
    disconnect(&parent, slots);
    println!(
        "calls come back with their results, capabilities or an exception; a server refuses \
         {refused} of 3000 damaged calls and serves on, and a reply that makes no sense is an error"
    );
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
    puppet: Puppet,
}

impl Test {
    fn new(parent: &Parent, slots: &mut Slots, ep: usize) -> Self {
        let mut take = |count: usize| {
            slots.next += count;
            slots.next - count
        };
        let in_root = SlotRef {
            root: process_slot::CNODE,
            index: 0,
            depth: 0,
        };
        let endpoint = take(1);
        let made = untyped::retype(parent.untyped, object::ENDPOINT, 0, in_root, endpoint, 1);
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
        Test {
            object: Object { capability, window },
            endpoint,
            scratch: take(4),
            puppet: Puppet::new(parent, slots, window),
        }
    }

    fn client(&self) -> calls::Client<Object> {
        calls::Client(self.object)
    }

    /// Make a capability with `badge` in scratch slot `i`.
    fn make(&self, i: usize, badge: usize) -> usize {
        let to = self.scratch + i;
        let _ = slot(to).delete();
        let minted = slot(to).mint_from(slot(self.endpoint), rights::WRITE, badge);
        expect("mint", minted, Ok(()));
        to
    }

    /// The badge of the capability in slot `index`; `None` if it is empty.
    fn badge(&self, index: usize) -> Option<usize> {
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
fn check_results(test: &Test) {
    let mut client = test.client();
    let mut memory = words();
    let sum = client
        .add(&mut memory, |mut params, _| {
            params.set_a(u32::MAX);
            params.set_b(2);
        })
        .expect("add");
    assert_eq!(sum.get().unwrap().get_sum(), u64::from(u32::MAX) + 2);

    let badge = client.who_am_i(&mut memory, |_, _| ()).expect("who");
    assert_eq!(badge.get().unwrap().get_badge(), BADGE as u64);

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
fn check_failures(test: &Test) {
    let mut client = test.client();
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
    let mut object = test.object;
    let unknown = Method {
        interface: calls::INTERFACE,
        ordinal: 99,
    };
    let unknown = object
        .call::<add_params::Owned, add_results::Owned>(unknown, &mut words(), |_, _| ())
        .map(drop);
    let other = log::Client(test.object)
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
        let mut client = calls::Client(Object::new(capability));
        let result = client.add(&mut memory, |_, _| ()).map(drop);
        assert!(matches!(result, Err(Error::Kernel(_))), "{result:?}");
    }

    let text = client.reverse(&mut memory, |mut params, _| params.set_text("on"));
    assert_eq!(text.unwrap().get().unwrap().get_text().unwrap(), "no");
}

/// Capability fields: which is which, moved and copied, missing ones, and
/// that a reply's are deleted with it unless taken.
fn check_capability_fields(test: &Test) {
    let mut client = test.client();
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

    // A caller with no room for it: the capability is gone all the same.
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

/// Calls that a client can send without `sap-rpc`: noise, and a good call
/// with a few bits changed or cut short. The server answers every one, and
/// afterwards still serves. Returns how many it refused.
fn check_bad_calls(test: &Test) -> usize {
    let given = test.make(0, 40);
    let (good, good_len) = test.puppet.record(|mut client| {
        let _ = client.store(&mut words(), |mut params, gives| {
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
                message[..len].fill_with(|| random.next() as usize);
            }
            1 => {
                for _ in 0..=random.below(3) {
                    message[random.below(good_len)] ^= 1 << random.below(64);
                }
            }
            _ => len = random.below(good_len),
        }

        let mut answer = [0usize; MAX_MESSAGE_LENGTH];
        let gives = [Give::copy(test.endpoint)];
        let gives = &gives[..round / 3 % 2];
        let capability = test.object.capability;
        let reply = endpoint::call(capability, LABEL, &message[..len], gives, &mut answer);
        let reply = reply.expect("the server answers");
        assert_eq!(reply.info.label(), LABEL);
        // The return's first word, after those that lead to it, ends in its
        // kind: 1 for an exception.
        refused += usize::from(answer[3] >> 48 == 1);
    }

    let mut memory = words();
    let sum = test.client().add(&mut memory, |mut params, _| {
        params.set_a(1);
        params.set_b(1);
    });
    assert_eq!(sum.unwrap().get().unwrap().get_sum(), 2, "still serving");
    refused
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
    words: [AtomicUsize; MAX_MESSAGE_LENGTH],
}

impl Exchange {
    const fn new() -> Self {
        Exchange {
            label: AtomicUsize::new(0),
            len: AtomicUsize::new(0),
            words: [const { AtomicUsize::new(0) }; MAX_MESSAGE_LENGTH],
        }
    }

    fn set(&self, label: usize, words: &[usize]) {
        self.label.store(label, Ordering::Relaxed);
        self.len.store(words.len(), Ordering::Relaxed);
        for (to, &word) in self.words.iter().zip(words) {
            to.store(word, Ordering::Relaxed);
        }
    }

    /// The label, the words and how many of them count.
    fn get(&self) -> (usize, [usize; MAX_MESSAGE_LENGTH], usize) {
        let words = core::array::from_fn(|i| self.words[i].load(Ordering::Relaxed));
        let len = self.len.load(Ordering::Relaxed);
        (self.label.load(Ordering::Relaxed), words, len)
    }
}

impl Puppet {
    fn new(parent: &Parent, slots: &mut Slots, window: Window) -> Self {
        let in_root = SlotRef {
            root: process_slot::CNODE,
            index: 0,
            depth: 0,
        };
        // Its endpoint, its reply object, and a capability it gives.
        let first = slots.next;
        slots.next += 3 + SPAWN_SLOTS;
        let made = untyped::retype(parent.untyped, object::ENDPOINT, 0, in_root, first, 1);
        expect("endpoint", made, Ok(()));
        let made = untyped::retype(parent.untyped, object::REPLY, 0, in_root, first + 1, 1);
        expect("reply object", made, Ok(()));
        let copied = slot(first + 2).copy_from(slot(first), rights::WRITE);
        expect("a capability to give", copied, Ok(()));

        let args = [first, 0, 0];
        spawn(parent.untyped, first + 3, PUPPET, puppet, args);
        Puppet {
            object: Object {
                capability: first,
                window,
            },
        }
    }

    /// The message that the call `call` makes on it is.
    fn record(
        &self,
        call: impl FnOnce(calls::Client<Object>),
    ) -> ([usize; MAX_MESSAGE_LENGTH], usize) {
        REPLY.set(LABEL, &[]);
        call(calls::Client(self.object));
        let (label, words, len) = RECEIVED.get();
        assert_eq!(label, LABEL);
        (words, len)
    }
}

/// The puppet's thread: it receives on `ep` with the reply object in the slot
/// after it, and gives the capability in the next with every reply.
extern "C" fn puppet(ep: usize, _: usize, _: usize) -> ! {
    let (reply, given) = (ep + 1, ep + 2);
    loop {
        let mut words = [0usize; MAX_MESSAGE_LENGTH];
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
    let (call, call_len) = test.puppet.record(|mut client| {
        let _ = client.reverse(&mut words(), |mut params, _| params.set_text("good reply"));
    });
    let mut good = [0usize; MAX_MESSAGE_LENGTH];
    let capability = test.object.capability;
    let reply = endpoint::call(capability, LABEL, &call[..call_len], &[], &mut good);
    let good_len = reply.expect("the peer's reply").info.length();

    let client = calls::Client(test.puppet.object);
    let ask = |memory: &mut [u64]| {
        let reply = client.clone().reverse(memory, |_, _| ())?;
        let text = reply.get()?.get_text().map_err(|_| Error::Malformed)?;
        let is_good = text.to_str() == Ok("ylper doog");
        Ok(is_good)
    };
    REPLY.set(LABEL, &good[..good_len]);
    assert_eq!(ask(&mut words()), Ok(true));

    // Another kind of message, none at all, one too long for the caller's
    // memory, and an answer to another question.
    let mut other_question = good;
    other_question[3] ^= 1;
    REPLY.set(LABEL, &call[..call_len]);
    assert_eq!(ask(&mut words()), Err(Error::Malformed), "a call");
    REPLY.set(LABEL, &[]);
    assert_eq!(ask(&mut words()), Err(Error::Malformed), "nothing");
    REPLY.set(LABEL, &[0; MAX_MESSAGE_LENGTH]);
    let mut memory = [0; CALL_WORDS + 1];
    assert_eq!(ask(&mut memory), Err(Error::TooLong));
    REPLY.set(LABEL, &other_question[..good_len]);
    assert_eq!(ask(&mut words()), Err(Error::Malformed), "another question");

    let mut random = Random(11);
    for round in 0..3000 {
        let mut message = good;
        let mut len = good_len;
        match round % 3 {
            0 => {
                len = random.below(MAX_MESSAGE_LENGTH + 1);
                message[..len].fill_with(|| random.next() as usize);
            }
            1 => message[random.below(good_len)] ^= 1 << random.below(64),
            _ => len = random.below(good_len),
        }
        REPLY.set(LABEL, &message[..len]);
        let _ = ask(&mut words());
        assert!(test.is_window_empty(), "nothing is kept");
    }
}
