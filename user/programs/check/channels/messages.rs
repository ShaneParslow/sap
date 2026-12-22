//! What a channel promises about messages (`sap-channel`): any length, in
//! order, both ways at once, and how it ends when the peer's process does.

use alloc::vec;
use alloc::vec::Vec;

use sap_channel::{Error, Message, Received};
use sap_interfaces::echo;
use sap_ring::{as_bytes, as_bytes_mut};
use sap_rt::{println, sys};

use super::echo::{expect_kind, stop_peer};
use super::{CHANNEL_HERE, Connection, RingLayout, channel_resources, connect_peer, disconnect};
use crate::Env;
use crate::processes::Mode;

/// A test message of `words` words, made from `seed`.
fn pattern(seed: u64, words: usize) -> Vec<u64> {
    (0..words).map(|i| echo::pattern(seed, i)).collect()
}

pub fn check_messages(info: &Env) {
    check_lengths(info);
    check_exchange(info);
    check_end(info);
}

/// Messages of every kind of length come back as they were: none, part of a
/// word, just under and over what one record holds, several times the ring,
/// and as long as the peer takes; one longer than that comes back as an
/// error, and the next message is fine.
fn check_lengths(info: &Env) {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = vec![0u64; echo::EXCHANGE_WORDS];
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::EchoMessages, 1, &mut buffer);

    let record = RingLayout::new(CHANNEL_HERE, 1).max_body();
    let longest = echo::EXCHANGE_WORDS * 8;
    let lengths = [
        0,
        1,
        7,
        8,
        9,
        record - 1,
        record,
        record + 1,
        record + 8,
        2 * record,
        2 * record + 1,
        10_000,
        longest - 1,
        longest,
    ];
    for (id, len) in lengths.into_iter().enumerate() {
        let id = id as u64;
        let mut words = pattern(id, longest / 8);
        channel
            .send(echo::BYTES, id, &as_bytes(&words)[..len])
            .expect("send");
        // The sender's memory is its own again: nothing it writes now shows.
        as_bytes_mut(&mut words)[..len].fill(0xee);

        let wanted = pattern(id, longest / 8);
        let wanted = Message {
            kind: echo::BYTES,
            id,
            body: Some(&as_bytes(&wanted)[..len]),
            capabilities: Received::default(),
        };
        let echoed = channel.receive() == Ok(wanted);
        assert!(echoed, "a message of {len} bytes should come back the same");
    }

    let too_long = vec![0u8; longest + 5000];
    channel.send(echo::BYTES, 100, &too_long).expect("send");
    channel.send(echo::BYTES, 101, &[1, 2, 3]).expect("send");
    expect_kind(&mut channel, echo::ERROR, 100, "longer than the peer takes");
    expect_kind(&mut channel, echo::BYTES, 101, "the message after it");

    stop_peer(&mut channel);
    disconnect(&parent, slots);
    println!(
        "messages of 0 to {} KiB come back whole and in order through a 4 KiB ring; a longer one \
         is refused alone",
        longest / 1024
    );
}

/// Both sides send a message many times longer than the ring at once, each
/// taking in the other's while it waits for room.
fn check_exchange(info: &Env) {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = vec![0u64; echo::EXCHANGE_WORDS];
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::Exchange, 1, &mut buffer);

    let mine = pattern(2, echo::EXCHANGE_WORDS);
    let theirs = pattern(1, echo::EXCHANGE_WORDS);
    let is_theirs = |message: Message| message.body == Some(as_bytes(&theirs));
    let mut good = None;
    channel
        .send_receiving(echo::BYTES, 2, as_bytes(&mine), &[], |message| {
            // The peer's verdict can't come before all of this message.
            good = Some(is_theirs(message));
        })
        .expect("send");
    let good = match good {
        Some(good) => good,
        None => is_theirs(channel.receive().expect("receive")),
    };
    assert!(good, "the peer's message");

    let verdict = channel.receive().expect("receive");
    assert_eq!(
        (verdict.kind, verdict.body),
        (echo::SUM, Some(&1u64.to_le_bytes()[..])),
        "the peer should have received check's message"
    );
    disconnect(&parent, slots);
    println!("two processes send each other long messages at the same time");
}

/// A peer that dies: what it sent arrives, then every call says the channel
/// is closed, whether this side is receiving or sending when it happens.
fn check_end(info: &Env) {
    let mut buffer = [0u64; 64];

    // It dies while check is elsewhere: its answer still arrives.
    let (parent, mut slots) = channel_resources(info);
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::AnswerThenCrash, 1, &mut buffer);
    channel.send(echo::REQUEST, 7, &[]).expect("send");
    for _ in 0..20 {
        sys::yield_now();
    }
    expect_kind(
        &mut channel,
        echo::REPLY,
        7,
        "an answer sent before it died",
    );
    for _ in 0..2 {
        assert_eq!(channel.receive(), Err(Error::Closed), "receiving");
        assert_eq!(channel.send(echo::REQUEST, 8, &[]), Err(Error::Closed));
    }
    disconnect(&parent, slots);

    // It dies while check sleeps for room to send, having read one message.
    let (parent, mut slots) = channel_resources(info);
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::AnswerThenCrash, 1, &mut buffer);
    channel.send(echo::REQUEST, 9, &[]).expect("send");
    let long = vec![0u8; 64 * 1024];
    let sent = channel.send(echo::REQUEST, 10, &long);
    assert_eq!(sent, Err(Error::Closed), "sending");
    expect_kind(&mut channel, echo::REPLY, 9, "its answer, afterwards");
    assert_eq!(channel.receive(), Err(Error::Closed));
    disconnect(&parent, slots);

    println!("a channel whose peer dies delivers what was sent, then says it is closed");
}
