//! The echo service (`peer`) over a channel: messages of words, Cap'n Proto
//! requests and replies, and requests by page transfer.

use capnp::message::{Builder, Reader, ReaderOptions, SegmentArray, SingleSegmentAllocator};
use sap_channel::{Channel, Error, Message, Received};
use sap_interfaces::echo;
use sap_interfaces::echo_capnp::{echo_reply as reply, echo_request as request};
use sap_process::process_slot;
use sap_ring::pages::{MAX_LEN, TransferError};
use sap_ring::{as_bytes, as_bytes_mut};
use sap_rt::abi::{attr, rights};
use sap_rt::{endpoint, println, sys, vspace};

use super::{
    Connection, TRANSFER_HERE, channel_resources, connect_peer, disconnect, transfer_sender,
};
use crate::processes::Mode;
use crate::{Env, expect, slot};

/// Receive a message without a body that matters: it is `kind` with `id`.
pub fn expect_kind(channel: &mut Channel, kind: u32, id: u64, what: &str) {
    let message = channel.receive().map(|message| (message.kind, message.id));
    assert_eq!(message, Ok((kind, id)), "{what}");
}

/// Stop a peer that echoes the stop message, and let it report.
pub fn stop_peer(channel: &mut Channel) {
    channel.send(echo::STOP, 0, &[]).expect("send");
    expect_kind(channel, echo::STOP, 0, "the stop message");
    sys::yield_now();
}

/// Two processes over a channel: 10,000 messages of two words echoed by a
/// peer, with at most 48 in flight.
pub fn check_word_echo(info: &Env) {
    const MESSAGES: u64 = 10_000;
    const WINDOW: u64 = 48;
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; 2];
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::EchoWords, 1, &mut buffer);

    let (mut sent, mut received) = (0u64, 0u64);
    while received < MESSAGES {
        while sent < MESSAGES && sent - received < WINDOW {
            let words = [sent, sent * 3];
            channel
                .send(echo::WORDS, sent, as_bytes(&words))
                .expect("send");
            sent += 1;
        }

        let wanted = [received + 1, received * 3 + 1];
        let wanted = Message {
            kind: echo::WORDS,
            id: received,
            body: Some(as_bytes(&wanted)),
            capabilities: Received::default(),
        };
        assert_eq!(channel.receive(), Ok(wanted), "out of order or corrupted");
        received += 1;
    }
    stop_peer(&mut channel);

    let sleeps = channel.sleeps;
    println!("{MESSAGES} messages round trip over a channel; check slept {sleeps} time(s)");
    disconnect(&parent, slots);
}

/// The blob length of request number `i` on the ring: it grows and shrinks
/// with `i`, so records of many sizes cross the ring.
fn small_blob(i: u64) -> usize {
    (i as usize * 37) % 900
}

/// The request `check` sends as number `i`, with a blob of `blob_len` bytes;
/// its text and numbers vary with `i` too.
fn echo_request<'a, 'b>(
    i: u64,
    blob_len: usize,
    scratch: &'a mut SingleSegmentAllocator<'b>,
) -> Builder<&'a mut SingleSegmentAllocator<'b>> {
    let mut message = Builder::new(scratch);
    let mut request = message.init_root::<request::Builder>();
    request.set_id(i);
    let text = &"sapabilities: capabilities everywhere, Cap'n Proto across the rings. "
        [..(i as usize * 7) % 70];
    request.set_text(text);
    let mut numbers = request.reborrow().init_numbers((i % 50) as u32);
    for k in 0..i % 50 {
        numbers.set(k as u32, (k * i) as u32);
    }
    request
        .init_blob(blob_len as u32)
        .iter_mut()
        .enumerate()
        .for_each(|(k, b)| *b = (k as u64 + i) as u8);
    message
}

/// Check `reply` against request number `i`, whose blob was `blob_len`
/// bytes.
fn check_reply(i: u64, blob_len: usize, body: &[u8]) {
    let segments = [body];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let reply = reader.get_root::<reply::Reader>().expect("reply");
    let text = &"sapabilities: capabilities everywhere, Cap'n Proto across the rings. "
        [..(i as usize * 7) % 70];
    assert_eq!(reply.get_id(), i);
    assert!(
        reply
            .get_text()
            .unwrap()
            .to_str()
            .unwrap()
            .chars()
            .eq(text.chars().rev()),
        "reversed text"
    );
    assert_eq!(
        reply.get_sum(),
        (0..i % 50).map(|k| (k * i) as u32 as u64).sum::<u64>(),
        "sum"
    );
    let blob_len = blob_len as u64;
    assert_eq!(reply.get_blob_length() as u64, blob_len, "blob length");
    assert_eq!(
        reply.get_blob_sum(),
        (0..blob_len).map(|k| (k + i) as u8 as u64).sum::<u64>(),
        "blob sum"
    );
}

/// The echo interface between processes: Cap'n Proto requests of many sizes
/// out, replies back, read from a private copy or (trusting the peer) in
/// place; requests by page transfer; a malformed request, one too long for
/// the peer, and a peer that breaks the rules.
pub fn check_echo_service(info: &Env) {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; 512];
    let Connection {
        mut channel, ep, ..
    } = connect_peer(&parent, &mut slots, Mode::ServeEcho, 2, &mut buffer);

    let mut scratch_words = [0u64; 512];
    let mut scratch = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch_words));
    const REQUESTS: u64 = 300;
    const WINDOW: u64 = 6;
    let (mut sent, mut received, mut bytes) = (0, 0, 0);
    while received < REQUESTS {
        while sent < REQUESTS && sent - received < WINDOW {
            let message = echo_request(sent, small_blob(sent), &mut scratch);
            let segment = message.get_segments_for_output()[0];
            bytes += segment.len();
            channel.send(echo::REQUEST, sent, segment).expect("send");
            sent += 1;
        }

        let check = |message: Message| {
            assert_eq!((message.kind, message.id), (echo::REPLY, received), "reply");
            let body = message.body.expect("a reply that fits");
            check_reply(received, small_blob(received), body);
        };
        if received % 2 == 0 {
            channel.receive().map(check).expect("receive");
        } else {
            // SAFETY: the peer is this test's own program, which never
            // writes a message after sending it.
            unsafe { channel.receive_in_place(check) }.expect("receive");
        }
        received += 1;
    }
    println!(
        "{REQUESTS} Cap'n Proto requests ({} KiB) answered across processes, read copied and in \
         place",
        bytes / 1024
    );

    // By page transfer: built in a private buffer, written into check's
    // frames, moved to the peer, and read there in place.
    let (mut sender, first) = transfer_sender(&parent, &mut slots);
    let mut big_words = alloc::vec![0u64; MAX_LEN / 8];
    let mut big = SingleSegmentAllocator::new(as_bytes_mut(&mut big_words));

    // Senders that break the rules, by hand: each sends one capability for
    // a 100-byte message and gets it back with an error message.
    let spare = slots.next;
    slots.next += 1;
    let mut lie = |id: u64, cap: endpoint::Give, window: usize, why: &str| {
        channel.send(echo::TRANSFER, id, &[]).expect("send");
        endpoint::set_receive_window(process_slot::CNODE, window, 1);
        let returned = endpoint::call(
            ep,
            echo::TRANSFER as usize,
            &[100, id as usize],
            &[cap],
            &mut [],
        )
        .expect("call");
        assert_eq!(
            returned.info.extra_caps(),
            1,
            "the capability comes back: {why}"
        );
        expect_kind(&mut channel, echo::ERROR, id, why);
    };
    // Keeping a copy of a frame would let the sender change the message
    // while the peer reads it.
    expect(
        "keep a copy",
        slot(spare).copy_from(slot(first), rights::ALL),
        Ok(()),
    );
    lie(
        3000,
        endpoint::Give::moved(first),
        first,
        "a frame the sender shares",
    );
    expect("drop the copy", slot(spare).delete(), Ok(()));

    // A frame still mapped by the sender (moving a capability keeps its
    // mapping), which the sender could write through.
    expect(
        "map a frame here",
        vspace::map_frame(
            first,
            process_slot::VSPACE,
            TRANSFER_HERE,
            rights::READ | rights::WRITE,
            attr::EXECUTE_NEVER,
        ),
        Ok(()),
    );
    lie(
        3001,
        endpoint::Give::moved(first),
        first,
        "a frame the sender maps",
    );
    expect("unmap it", vspace::unmap_frame(first), Ok(()));
    // Not a frame: an endpoint, which the peer would call if it invoked it
    // to map it.
    lie(
        3002,
        endpoint::Give::copy(ep),
        spare,
        "a capability that isn't a frame",
    );
    expect("drop it", slot(spare).delete(), Ok(()));

    // Then requests of up to 60 KiB go through.
    let mut transferred = 0;
    for (k, blob_len) in [5_000, 20_000, 60_000].into_iter().enumerate() {
        let id = 2000 + k as u64;
        let message = echo_request(id, blob_len, &mut big);
        let segment = message.get_segments_for_output()[0];
        transferred += segment.len();

        channel.send(echo::TRANSFER, id, &[]).expect("send");
        let label = echo::TRANSFER as usize;
        let write = |frames: &mut [u8]| frames.copy_from_slice(segment);
        sender
            .call(ep, label, id, segment.len(), write, &mut [])
            .expect("page transfer");

        let message = channel.receive().expect("receive");
        assert_eq!((message.kind, message.id), (echo::REPLY, id), "a reply");
        check_reply(id, blob_len, message.body.expect("a reply that fits"));
    }
    let too_long = sender.call(ep, 0, 0, MAX_LEN + 1, |_| (), &mut []);
    assert_eq!(
        too_long.map(drop),
        Err(TransferError::TooLong),
        "longer than one call carries"
    );
    println!(
        "3 requests ({} KiB) by page transfer, read in place; shared, mapped and non-frame \
         transfers refused",
        transferred / 1024
    );

    // Not Cap'n Proto, and longer than the peer's 2 KiB buffer: the peer
    // answers each with an error and carries on.
    channel
        .send(echo::REQUEST, 1000, &[0xff; 40])
        .expect("send");
    expect_kind(&mut channel, echo::ERROR, 1000, "a malformed request");
    channel.send(echo::REQUEST, 1001, &[0; 3000]).expect("send");
    expect_kind(&mut channel, echo::ERROR, 1001, "a request too long");
    stop_peer(&mut channel);
    disconnect(&parent, slots);

    check_misbehaving_peer(info);
    println!(
        "Cap'n Proto over a channel refuses malformed and oversized requests and a lying peer"
    );
}

/// A peer that answers with garbage, then publishes a record longer than what
/// it published: the garbage fails to parse, the record ends the channel.
fn check_misbehaving_peer(info: &Env) {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; 512];
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::Misbehave, 1, &mut buffer);
    channel.send(echo::REQUEST, 1, &[0; 16]).expect("send");

    let garbage = channel.receive().expect("receive").body.expect("a body");
    let segments = [garbage];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let text = reader
        .get_root::<reply::Reader>()
        .and_then(|reply| reply.get_text().map(drop));
    assert!(text.is_err(), "a garbage reply should not parse");

    for _ in 0..2 {
        assert_eq!(
            channel.receive(),
            Err(Error::Corrupt),
            "a record past what was published"
        );
    }
    assert_eq!(channel.send(echo::REQUEST, 2, &[]), Err(Error::Corrupt));
    disconnect(&parent, slots);
}
