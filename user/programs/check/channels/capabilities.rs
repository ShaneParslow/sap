//! Capabilities that come with messages. The test capabilities send to one
//! endpoint of check's, each with a badge of its own, so what arrives can be
//! told apart by its badge.

use core::sync::atomic::Ordering;

use sap_channel::{Capabilities, Channel, Error, Give, MAX_CAPABILITIES, MORE, SLOT_BITS};
use sap_interfaces::echo;
use sap_loader::{Parent, Slots};
use sap_process::process_slot;
use sap_ring::PAGE;
use sap_rt::abi::{object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{println, untyped};

use super::echo::stop_peer;
use super::hostile::Rings;
use super::{Connection, channel_resources, connect_peer, disconnect};
use crate::processes::Mode;
use crate::{Env, expect, slot};

/// The slots of a channel's CNode.
const SLOTS: usize = 1 << SLOT_BITS;

/// A message's kind in these checks.
const KIND: u32 = 7;

pub fn check_capabilities(info: &Env) {
    let (parent, mut slots) = channel_resources(info);
    let test = Test::new(&parent, &mut slots);
    check_delivery(&test);
    check_missing(&test);
    check_many(&test);
    check_full(&test);
    check_hostile_capabilities(&test);
    disconnect(&parent, slots);

    check_across_processes(info);
    println!(
        "capabilities come with messages, in order, moved or copied; revoked ones are missing, \
         and a peer that breaks the rules ends the channel"
    );
}

/// What the checks within one process use: an endpoint, and for each end of
/// a channel the slots its capabilities need.
struct Test {
    endpoint: usize,
    /// Empty slots for capabilities to send.
    scratch: usize,
    /// The ends' slots, the first end's first.
    ends: [Capabilities; 2],
}

impl Test {
    fn new(parent: &Parent, slots: &mut Slots) -> Self {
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

        // Each end's CNode, and the capability that only puts into it.
        let cnodes = take(2);
        let puts = take(2);
        let made = untyped::retype(parent.untyped, object::CNODE, SLOT_BITS, in_root, cnodes, 2);
        expect("CNodes", made, Ok(()));
        for i in 0..2 {
            let put = slot(puts + i).copy_from(slot(cnodes + i), rights::WRITE);
            expect("put-only capability", put, Ok(()));
        }

        let scratch = take(MAX_CAPABILITIES);
        let ends = [0, 1].map(|end| Capabilities {
            space: process_slot::CNODE,
            inbound: cnodes + end,
            outbound: puts + 1 - end,
            landing: take(MAX_CAPABILITIES),
        });
        Test {
            endpoint,
            scratch,
            ends,
        }
    }

    /// Both ends of a channel over `rings`, whose CNodes are empty.
    fn channel<'b>(&self, rings: &Rings, buffers: &'b mut [[u64; 512]; 2]) -> [Channel<'b>; 2] {
        for end in self.ends {
            self.empty(end.inbound);
            for i in 0..MAX_CAPABILITIES {
                expect("empty", slot(end.landing + i).delete(), Ok(()));
            }
        }

        let (there, back) = (rings.inbound(), rings.outbound());
        let [mine, theirs] = buffers;
        [
            rings.end((back, there), Some(self.ends[0]), mine),
            rings.end((there, back), Some(self.ends[1]), theirs),
        ]
    }

    /// Delete everything in a channel's CNode.
    fn empty(&self, cnode: usize) {
        for index in 0..SLOTS {
            expect("empty", inside(cnode, index).delete(), Ok(()));
        }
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

    /// The badges of the next message `end` receives.
    fn receive(&self, end: &mut Channel) -> [Option<usize>; MAX_CAPABILITIES] {
        let message = end.try_receive().expect("receive").expect("a message");
        let received = message.capabilities;
        core::array::from_fn(|i| {
            let index = received.get(i)?;
            Some(self.badge(index).expect("one that arrived is there"))
        })
    }
}

fn inside(cnode: usize, index: usize) -> SlotRef {
    SlotRef {
        root: cnode,
        index,
        depth: SLOT_BITS,
    }
}

/// A list of badges as `Test::receive` returns them.
fn badges<const N: usize>(list: [Option<usize>; N]) -> [Option<usize>; MAX_CAPABILITIES] {
    core::array::from_fn(|i| list.get(i).copied().flatten())
}

/// Copies stay with the sender and moved ones don't; they last until the next
/// message is received, unless taken; messages of several pieces and those
/// without a body bring them too, and both directions work.
fn check_delivery(test: &Test) {
    let rings = Rings::new();
    let mut buffers = [[0u64; 512]; 2];
    let [mut a, mut b] = test.channel(&rings, &mut buffers);

    let (copied, moved) = (test.make(0, 10), test.make(1, 11));
    let gives = [Give::copy(copied), Give::moved(moved)];
    a.send_with(KIND, 1, b"two", &gives).expect("send");
    assert_eq!(test.badge(copied), Some(10), "a copy leaves the original");
    assert_eq!(test.badge(moved), None, "a moved capability is gone");

    let message = b.try_receive().expect("receive").expect("a message");
    let received = message.capabilities;
    assert_eq!((message.id, message.body), (1, Some(&b"two"[..])));
    assert_eq!((received.len(), received.get(2)), (2, None));
    let (first, second) = (received.get(0).unwrap(), received.get(1).unwrap());
    assert_eq!(test.badge(first), Some(10));
    assert_eq!(test.badge(second), Some(11));

    // One is taken, one left: the next message deletes only what was left.
    let kept = test.scratch + 2;
    let _ = slot(kept).delete();
    expect("keep", slot(kept).move_from(slot(first)), Ok(()));
    a.send(KIND, 2, b"none").expect("send");
    let next = b.try_receive().expect("receive").expect("a message");
    assert!(next.capabilities.is_empty(), "a message without any");
    assert_eq!(test.badge(kept), Some(10), "one taken is kept");
    assert!(slot(second).identify().is_err(), "one left is deleted");

    // In pieces; without a body; too long for the receiver.
    for (id, len) in [(3, 3000), (4, 0)] {
        let body = [0x5a; 3000];
        let give = [Give::copy(copied)];
        a.send_with(KIND, id, &body[..len], &give).expect("send");
        assert_eq!(test.receive(&mut b), badges([Some(10)]), "{len} bytes");
    }

    // The other way.
    let give = [Give::copy(copied)];
    b.send_with(KIND, 5, &[], &give).expect("send");
    assert_eq!(test.receive(&mut a), badges([Some(10)]), "back");

    // What was not taken goes with the channel.
    let left = test.ends[0].landing;
    assert_eq!(test.badge(left), Some(10));
    drop(a);
    assert!(slot(left).identify().is_err(), "deleted with the channel");
}

/// What can't be given, or is revoked before it is received, is missing at
/// its place; the others and the messages after it are as they should be.
fn check_missing(test: &Test) {
    let rings = Rings::new();
    let mut buffers = [[0u64; 512]; 2];
    let [mut a, mut b] = test.channel(&rings, &mut buffers);

    let gives = [
        Give::copy(test.make(0, 20)),
        Give::copy(process_slot::NULL),
        Give::copy(test.make(1, 22)),
        Give::copy(test.make(2, 23)),
    ];
    a.send_with(KIND, 1, &[], &gives).expect("send");
    // Whoever can revoke what a capability came from can do so at any time.
    expect("revoke", slot(gives[2].cptr).revoke(), Ok(()));
    let wanted = badges([Some(20), None, None, Some(23)]);
    assert_eq!(test.receive(&mut b), wanted, "two missing");

    a.send_with(KIND, 2, &[], &gives[..1]).expect("send");
    assert_eq!(test.receive(&mut b), badges([Some(20)]), "the next");
}

/// Many more than the CNode holds, in messages of every number: they come in
/// order, each with its message.
fn check_many(test: &Test) {
    let rings = Rings::new();
    let mut buffers = [[0u64; 512]; 2];
    let [mut a, mut b] = test.channel(&rings, &mut buffers);

    let mut next = 1;
    for round in 0..60 {
        // Two messages in the ring at a time, together at most the CNode.
        let counts = [round % (MAX_CAPABILITIES + 1), (round * 5) % 16];
        let first = next;
        for count in counts {
            let gives: [Give; MAX_CAPABILITIES] =
                core::array::from_fn(|i| Give::moved(test.scratch + i));
            for i in 0..count {
                test.make(i, next);
                next += 1;
            }
            let id = count as u64;
            a.send_with(KIND, id, &[], &gives[..count]).expect("send");
        }

        let mut badge = first;
        for count in counts {
            let wanted = core::array::from_fn(|i| (i < count).then_some(badge + i));
            assert_eq!(test.receive(&mut b), wanted, "round {round}");
            badge += count;
        }
    }
}

/// A receiver that releases a record without taking its capability out: the
/// sender finds the place full when it comes to it again, and ends the
/// channel rather than lose count.
fn check_full(test: &Test) {
    let rings = Rings::new();
    let mut buffers = [[0u64; 512]; 2];
    let [mut a, _] = test.channel(&rings, &mut buffers);
    let give = [Give::copy(test.make(0, 30))];

    let (produced, consumed) = rings.indices(rings.inbound());
    for id in 0..SLOTS as u64 {
        a.send_with(KIND, id, &[], &give).expect("send");
        consumed.store(produced.load(Ordering::Relaxed), Ordering::Release);
    }
    let sent = a.send_with(KIND, 99, &[], &give);
    assert_eq!(sent, Err(Error::Corrupt), "a place still full");
    assert_eq!(a.send(KIND, 100, &[]), Err(Error::Corrupt), "for good");
}

/// Records that lie about capabilities: too many, on a piece that isn't the
/// last, or on a channel without any, end the channel; more than were put
/// arrive as missing.
fn check_hostile_capabilities(test: &Test) {
    const COUNT_SHIFT: u32 = sap_channel::CAPABILITIES_SHIFT;
    let too_many = MAX_CAPABILITIES as u32 + 1;
    let corrupt = [
        ("too many", KIND | too_many << COUNT_SHIFT, true),
        ("not the last piece", KIND | 1 << COUNT_SHIFT | MORE, true),
        ("a channel without any", KIND | 1 << COUNT_SHIFT, false),
        ("a kind out of range", KIND | 1 << 30, true),
    ];
    for (what, kind, carries) in corrupt {
        let rings = Rings::new();
        let mut buffers = [[0u64; 512]; 2];
        let [_, mut b] = test.channel(&rings, &mut buffers);
        let mut plain = [0u64; 8];
        if !carries {
            b = rings.end((rings.inbound(), rings.outbound()), None, &mut plain);
        }

        let end = rings.write_records(0, &[(kind, 1, 8)]);
        rings
            .indices(rings.inbound())
            .0
            .store(end, Ordering::Release);
        let received = b.try_receive().map(drop);
        assert_eq!(received, Err(Error::Corrupt), "{what}");
    }

    let rings = Rings::new();
    let mut buffers = [[0u64; 512]; 2];
    let [_, mut b] = test.channel(&rings, &mut buffers);
    let end = rings.write_records(0, &[(KIND | 3 << COUNT_SHIFT, 1, 8)]);
    rings
        .indices(rings.inbound())
        .0
        .store(end, Ordering::Release);
    assert_eq!(test.receive(&mut b), badges([]), "never put");
}

/// A peer that sends back what comes. Up to four messages are out at once,
/// with more capabilities than one CNode holds and fewer than two do, so this
/// side has to wait until the peer makes room, and the peer never has to for
/// good.
fn check_across_processes(info: &Env) {
    const MESSAGES: usize = 40;
    const AHEAD: usize = 3;
    let count_of = |id: usize| 8 + id % 8;
    const _: () = assert!(8 + 9 + 10 + 11 > SLOTS && 12 + 13 + 14 + 15 < 2 * SLOTS);
    let (parent, mut slots) = channel_resources(info);
    let test = Test::new(&parent, &mut slots);
    let mut buffer = [0u64; PAGE / 8];
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::EchoMessages, 1, &mut buffer);

    let mut returned = 0;
    let mut check = |message: sap_channel::Message| {
        let count = count_of(message.id as usize);
        assert_eq!(message.id as usize, returned, "in order");
        assert_eq!(message.capabilities.len(), count);
        for i in 0..count {
            let badge = message
                .capabilities
                .get(i)
                .and_then(|index| test.badge(index));
            assert_eq!(badge, Some(message.id as usize * 16 + i + 1), "its own");
        }
        returned += 1;
    };

    for id in 0..MESSAGES {
        let gives: [Give; MAX_CAPABILITIES] = core::array::from_fn(|i| {
            let index = test.make(i, id * 16 + i + 1);
            if i % 2 == 0 {
                Give::moved(index)
            } else {
                Give::copy(index)
            }
        });
        channel
            .send_with(echo::BYTES, id as u64, &[], &gives[..count_of(id)])
            .expect("send");
        if id >= AHEAD {
            check(channel.receive().expect("receive"));
        }
    }
    for _ in 0..AHEAD {
        check(channel.receive().expect("receive"));
    }
    assert_eq!(returned, MESSAGES);

    stop_peer(&mut channel);
    disconnect(&parent, slots);
}
