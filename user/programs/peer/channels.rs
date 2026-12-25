//! The peer's modes at the other end of a channel (`sap-channel`) that its
//! parent made and mapped in both processes before starting it.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use capnp::message::{Builder, Reader, ReaderOptions, SegmentArray, SingleSegmentAllocator};
use sap_channel::{Capabilities, Channel, End, Give, MAX_CAPABILITIES};
use sap_interfaces::echo::{self, BYTES, ERROR, REPLY, REQUEST, STOP, SUM, TRANSFER, WORDS};
use sap_interfaces::echo_capnp::{echo_reply as reply, echo_request as request};
use sap_process::process_slot;
use sap_ring::pages::{Frames, MAX_PAGES, Receiver, TransferError};
use sap_ring::{Layout, PAGE, as_bytes, as_bytes_mut};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::address::mapped;
use sap_rt::{endpoint, notification, println};

use crate::Peer;

/// Where the parent maps the channel's rings in this process (check uses the
/// same address), and where frames received by page transfer are mapped (the
/// parent adds the page tables).
const RING_BASE: usize = 0x20_0000_0000;
const TRANSFER_BASE: usize = RING_BASE + 0x10_0000;

/// Where the capabilities of the channel land, after the slots of page
/// transfers, among the empty slots of this process.
pub const LANDING: usize = MAX_PAGES;

/// The rings: inbound from the parent, then outbound.
fn layouts(peer: Peer) -> (Layout, Layout) {
    let inbound = Layout::new(RING_BASE, peer.data_pages);
    let outbound = Layout::new(RING_BASE + inbound.pages() * PAGE, peer.data_pages);
    (inbound, outbound)
}

/// This process's end of the channel, receiving into `buffer`.
pub fn channel(peer: Peer, buffer: &mut [u64]) -> Channel<'_> {
    let (inbound, outbound) = layouts(peer);
    let end = End {
        inbound,
        outbound,
        doorbell: peer.doorbell,
        notification: peer.notification,
        capabilities: Some(Capabilities {
            space: process_slot::CNODE,
            inbound: peer.take_from,
            outbound: peer.put_into,
            landing: peer.free + LANDING,
        }),
    };
    // SAFETY: the parent mapped both rings this way before starting this
    // process, which makes one channel of them.
    unsafe { Channel::new(end, buffer) }
}

/// Two buffers for long messages, too large for the stack.
struct Buffers(UnsafeCell<[[u64; echo::EXCHANGE_WORDS]; 2]>);
// SAFETY: used once, by the mode this process runs, on its only thread.
unsafe impl Sync for Buffers {}
static BUFFERS: Buffers = Buffers(UnsafeCell::new([[0; echo::EXCHANGE_WORDS]; 2]));

/// The two buffers. Each mode calls it at most once.
pub fn long_buffers() -> &'static mut [[u64; echo::EXCHANGE_WORDS]; 2] {
    // SAFETY: one mode runs, once, on this process's only thread, and calls
    // this once, so this is the only reference.
    unsafe { &mut *BUFFERS.0.get() }
}

/// Echo messages of words with every word incremented, until a stop message.
pub fn echo_words(peer: Peer) {
    let mut buffer = [0u64; 8];
    let mut words = [0u64; 8];
    let mut channel = channel(peer, &mut buffer);
    loop {
        let message = channel.receive().expect("peer: receive");
        let (kind, id) = (message.kind, message.id);
        let body = message.body.expect("peer: words that fit");
        let (received, _) = body.as_chunks::<8>();
        for (word, bytes) in words.iter_mut().zip(received) {
            *word = u64::from_le_bytes(*bytes) + 1;
        }

        let len = body.len();
        if kind == STOP {
            channel.send(STOP, id, &[]).expect("peer: send");
            break;
        }
        let answer = &as_bytes(&words)[..len];
        channel.send(WORDS, id, answer).expect("peer: send");
    }
    let sleeps = channel.sleeps;
    println!("peer: word echo done, slept {sleeps} time(s)");
}

/// The receiving side of page transfers, armed to receive.
fn transfer_receiver(peer: Peer) -> Receiver {
    let frames = Frames {
        cnode: process_slot::CNODE,
        first: peer.free,
        vspace: process_slot::VSPACE,
        base: TRANSFER_BASE,
    };
    // SAFETY: the startup record says those slots are empty, and the parent
    // leaves that range unused, with page tables in place.
    let receiver = unsafe { Receiver::new(frames) };
    receiver.arm();
    receiver
}

/// Take the page transfer that a `TRANSFER` message with `id` announced, lend
/// its bytes to `read`, and give the frames back.
fn take_transfer<R>(
    peer: Peer,
    receiver: &Receiver,
    id: u64,
    read: impl FnOnce(&[u8]) -> R,
) -> Result<R, TransferError> {
    let mut words = [0usize; 2];
    let call = endpoint::recv(peer.endpoint, peer.reply, &mut words).map_err(TransferError::Sys)?;
    let (len, sent_id) = Receiver::header(&words);
    let count = call.info.extra_caps();
    let result = if call.info.length() == 2 && sent_id == id {
        receiver.read(count, len, read)
    } else {
        Err(TransferError::BadHeader)
    };

    let _ = receiver.give_back(peer.reply, count);
    if result.is_err() {
        // Anything the caller couldn't take back.
        receiver.clear();
    }
    result
}

/// Answer each request with a reply that summarises it, or an error message
/// if it can't be read, until a stop message. A request may come by page
/// transfer, and is then read in place.
pub fn serve_echo(peer: Peer) {
    let mut buffer = [0u64; 256];
    let mut channel = channel(peer, &mut buffer);
    let receiver = transfer_receiver(peer);

    let mut scratch = [0u64; 256];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    loop {
        let message = channel.receive().expect("peer: receive");
        let (kind, id) = (message.kind, message.id);
        let mut out = Builder::new(&mut allocator);
        let answered = match kind {
            STOP => {
                channel.send(STOP, id, &[]).expect("peer: send");
                break;
            }
            REQUEST => message.body.ok_or(()).and_then(|b| answer(b, &mut out)),
            TRANSFER => {
                take_transfer(peer, &receiver, id, |body| answer(body, &mut out)).unwrap_or(Err(()))
            }
            _ => Err(()),
        };

        let sent = match answered {
            Ok(()) => channel.send(REPLY, id, out.get_segments_for_output()[0]),
            Err(()) => channel.send(ERROR, id, &[]),
        };
        sent.expect("peer: send");
    }
    let sleeps = channel.sleeps;
    println!("peer: echo service done, slept {sleeps} time(s)");
}

/// Read a request from `body` and build its reply in `message`.
fn answer(body: &[u8], message: &mut Builder<&mut SingleSegmentAllocator>) -> Result<(), ()> {
    let segments = [body];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let request = reader.get_root::<request::Reader>().map_err(drop)?;

    let text = request.get_text().map_err(drop)?.to_str().map_err(drop)?;
    let mut reversed = [0u8; 512];
    if text.len() > reversed.len() {
        return Err(());
    }
    let mut n = 0;
    for c in text.chars().rev() {
        n += c.encode_utf8(&mut reversed[n..]).len();
    }

    let numbers = request.get_numbers().map_err(drop)?;
    let blob = request.get_blob().map_err(drop)?;

    let mut reply = message.init_root::<reply::Builder>();
    reply.set_id(request.get_id());
    reply.set_text(core::str::from_utf8(&reversed[..n]).map_err(drop)?);
    reply.set_sum(numbers.iter().map(u64::from).sum());
    reply.set_blob_length(blob.len() as u32);
    reply.set_blob_sum(blob.iter().map(|&b| u64::from(b)).sum());
    Ok(())
}

/// The sum of `bytes` taken as little-endian words (the tail as bytes).
fn checksum(bytes: &[u8]) -> u64 {
    let (words, tail) = bytes.as_chunks::<8>();
    let tail = tail
        .iter()
        .map(|&b| u64::from(b))
        .fold(0, u64::wrapping_add);
    words
        .iter()
        .map(|&w| u64::from_le_bytes(w))
        .fold(tail, u64::wrapping_add)
}

/// Answer each `BYTES` message, and each page transfer, read in place, with
/// the checksum of its bytes, until a stop message. The parent times the two.
pub fn sum_bytes(peer: Peer) {
    let [buffer, _] = long_buffers();
    let mut channel = channel(peer, buffer);
    let receiver = transfer_receiver(peer);
    loop {
        let message = channel.receive().expect("peer: receive");
        let id = message.id;
        let sum = match message.kind {
            STOP => {
                channel.send(STOP, id, &[]).expect("peer: send");
                break;
            }
            BYTES => checksum(message.body.expect("peer: bytes that fit")),
            TRANSFER => take_transfer(peer, &receiver, id, checksum).expect("peer: transfer"),
            _ => panic!("peer: unexpected message"),
        };
        channel
            .send(SUM, id, &sum.to_le_bytes())
            .expect("peer: send");
    }
}

/// Echo each message as it is, whatever its length, with its capabilities;
/// one too long for the buffer with an error message. Until a stop message.
pub fn echo_messages(peer: Peer) {
    let [buffer, copy] = long_buffers();
    let copy = as_bytes_mut(copy);
    let mut channel = channel(peer, buffer);
    loop {
        let message = channel.receive().expect("peer: receive");
        let (kind, id) = (message.kind, message.id);
        let len = message.body.map(|body| {
            copy[..body.len()].copy_from_slice(body);
            body.len()
        });

        // A capability that didn't arrive goes back as one: slot 0 is empty.
        let received = message.capabilities;
        let gives: [Give; MAX_CAPABILITIES] =
            core::array::from_fn(|i| Give::moved(received.get(i).unwrap_or(process_slot::NULL)));

        let sent = match len {
            Some(len) => channel.send_with(kind, id, &copy[..len], &gives[..received.len()]),
            None => channel.send(ERROR, id, &[]),
        };
        sent.expect("peer: send");
        if kind == STOP {
            break;
        }
    }
}

/// Send the parent a message much longer than the ring while it does the
/// same, taking its message in meanwhile; then answer 1 if that was the one
/// expected, else 0.
pub fn exchange(peer: Peer) {
    let [buffer, mine] = long_buffers();
    for (i, word) in mine.iter_mut().enumerate() {
        *word = echo::pattern(1, i);
    }
    let is_parents = |body: Option<&[u8]>| {
        let (words, _) = body.unwrap_or(&[]).as_chunks::<8>();
        let mut words = words.iter().enumerate();
        words.len() == echo::EXCHANGE_WORDS
            && words.all(|(i, &word)| u64::from_le_bytes(word) == echo::pattern(2, i))
    };

    let mut channel = channel(peer, buffer);
    let mut good = None;
    channel
        .send_receiving(BYTES, 1, as_bytes(mine), &[], |message| {
            good = Some(is_parents(message.body));
        })
        .expect("peer: send");
    let good = match good {
        Some(good) => good,
        None => is_parents(channel.receive().expect("peer: receive").body),
    };
    let answer = u64::from(good).to_le_bytes();
    channel.send(SUM, 2, &answer).expect("peer: send");
}

/// Answer the first message with an empty one, having read no other.
pub fn answer_once(peer: Peer) {
    let mut buffer = [0u64; 64];
    let mut channel = channel(peer, &mut buffer);
    let id = channel.receive().expect("peer: receive").id;
    channel.send(REPLY, id, &[]).expect("peer: send");
}

/// Answer calls on the endpoint with what they bring, until `CALL_STOP`: the
/// parent times the ways a small message can travel (`echo::CALL_IN_RING`
/// and the labels beside it). The channel is only looked at when a call
/// says so, so nothing is signalled.
pub fn answer_calls(peer: Peer) {
    let mut buffer = [0u64; MAX_MESSAGE_LENGTH];
    let mut channel = channel(peer, &mut buffer);
    let mut words = [0usize; MAX_MESSAGE_LENGTH];
    let mut answer = [0usize; MAX_MESSAGE_LENGTH];
    let mut copy = [0u64; MAX_MESSAGE_LENGTH];
    let (ep, reply) = (peer.endpoint, peer.reply);

    let mut call = endpoint::recv(ep, reply, &mut words).expect("peer: receive");
    loop {
        let label = call.info.label();
        let length = call.info.length();
        answer[..length].copy_from_slice(&words[..length]);
        let answer = &answer[..length];

        let next = match label {
            echo::CALL_REPLY_RECV => endpoint::reply_recv(ep, reply, 0, answer, &[], &mut words),

            echo::CALL_REPLY => {
                endpoint::reply(reply, 0, answer, &[]).expect("peer: reply");
                endpoint::recv(ep, reply, &mut words)
            }

            echo::CALL_IN_RING => {
                let message = channel.try_receive().expect("peer: receive");
                let message = message.expect("peer: a message before the call");
                let id = message.id;
                let body = message.body.expect("peer: words that fit");
                let len = body.len();
                as_bytes_mut(&mut copy)[..len].copy_from_slice(body);
                let sent = channel.send(BYTES, id, &as_bytes(&copy)[..len]);
                sent.expect("peer: send");
                endpoint::reply_recv(ep, reply, 0, &[], &[], &mut words)
            }

            _ => {
                endpoint::reply(reply, 0, &[], &[]).expect("peer: reply");
                return;
            }
        };
        call = next.expect("peer: receive");
    }
}

/// Answer the first request with a reply that isn't Cap'n Proto, then
/// publish a record that claims to be longer than what was published.
pub fn misbehave(peer: Peer) {
    let mut buffer = [0u64; 256];
    let mut channel = channel(peer, &mut buffer);
    let id = channel.receive().expect("peer: receive").id;
    channel.send(REPLY, id, &[0xff; 64]).expect("peer: send");

    // The outbound ring's producer page and data, written by hand.
    let (_, outbound) = layouts(peer);
    // SAFETY: this process's own producer page of the outbound ring.
    let produced = unsafe { &*mapped::<AtomicU32>(outbound.base) };
    let at = produced.load(Ordering::Relaxed);
    let capacity = peer.data_pages * PAGE / 8;
    // A header claiming a 1 KiB body, but only the header is published.
    // SAFETY: inside the outbound ring's data pages, which this side writes.
    unsafe {
        mapped::<u64>(outbound.base + PAGE + (at as usize % capacity) * 8)
            .write_volatile((u64::from(REPLY) << 32) | 1024)
    };
    produced.store(at + 2, Ordering::Release);
    let _ = notification::signal(peer.doorbell);
}
