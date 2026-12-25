//! What a round trip costs, by how the bytes travel: for long messages,
//! whole records of a ring, pieces through a small ring, and page transfer;
//! for short ones, kernel calls and a channel.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::echo;
use sap_process::process_slot;
use sap_ring::as_bytes;
use sap_ring::pages::MAX_LEN;
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{attr, object, rights};
use sap_rt::address::mapped;
use sap_rt::objects::Pool;
use sap_rt::threads::Threads;
use sap_rt::{endpoint, println, sys, vspace};

use super::echo::stop_peer;
use super::{
    Connection, TRANSFER_HERE, channel_resources, connect_peer, disconnect, transfer_sender,
};
use crate::processes::Mode;
use crate::{Env, slot};

/// Round trips timed for each number.
const ROUNDS: u64 = 64;

/// The sizes of the messages timed, in bytes.
const SIZES: [usize; 7] = [256, 1024, 4096, 8192, 16384, 32768, 61440];

/// Tenths of a microsecond per round, of `ROUNDS` that took `ticks`.
fn tenths(info: &Env, ticks: u64) -> u64 {
    ticks * 10_000_000 / info.timer_hz / ROUNDS
}

pub fn microseconds(tenths: u64) -> String {
    format!("{}.{} us", tenths / 10, tenths % 10)
}

/// The peer's checksum (`sum_bytes`): little-endian words, the tail as
/// bytes.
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

/// Time `round_trip(id)`, after one to warm up: tenths of a microsecond.
pub fn time(info: &Env, mut round_trip: impl FnMut(u64)) -> u64 {
    round_trip(0);
    let start = sys::time();
    for id in 0..ROUNDS {
        round_trip(id);
    }
    tenths(info, sys::time() - start)
}

/// Time messages of each of `SIZES` to a peer, which answers with their
/// checksum, over a channel of `data_pages` data pages each way.
fn time_channel(info: &Env, data: &[u8], data_pages: usize) -> [u64; SIZES.len()] {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; 1];
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::SumBytes, data_pages, &mut buffer);

    let times = SIZES.map(|n| {
        let sum = checksum(&data[..n]).to_le_bytes();
        time(info, |id| {
            channel.send(echo::BYTES, id, &data[..n]).expect("send");
            let answer = channel.receive().expect("receive");
            assert_eq!((answer.id, answer.body), (id, Some(&sum[..])), "the sum");
        })
    });
    stop_peer(&mut channel);
    disconnect(&parent, slots);
    times
}

/// As `time_channel`, by page transfer: written into frames by check, read in
/// place by the peer. Also prints what one page costs.
fn time_transfer(info: &Env, data: &[u8]) -> [u64; SIZES.len()] {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; 1];
    let Connection {
        mut channel, ep, ..
    } = connect_peer(&parent, &mut slots, Mode::SumBytes, 1, &mut buffer);
    let (mut sender, first) = transfer_sender(&parent, &mut slots);
    print_page_costs(info, first);

    let label = echo::TRANSFER as usize;
    let times = SIZES.map(|n| {
        let sum = checksum(&data[..n]).to_le_bytes();
        let write = |frames: &mut [u8]| frames.copy_from_slice(&data[..n]);
        time(info, |id| {
            channel.send(echo::TRANSFER, id, &[]).expect("send");
            sender
                .call(ep, label, id, n, write, &mut [])
                .expect("transfer");
            let answer = channel.receive().expect("receive");
            assert_eq!((answer.id, answer.body), (id, Some(&sum[..])), "the sum");
        })
    });
    stop_peer(&mut channel);
    disconnect(&parent, slots);
    times
}

/// Print what the system calls each side makes for each page cost, with the
/// frame in slot `first`.
fn print_page_costs(info: &Env, first: usize) {
    // The peer has only just started: let it get to where it waits, or the
    // first yield below would be charged for that.
    for _ in 0..4 {
        sys::yield_now();
    }

    let micro = |f: &mut dyn FnMut()| {
        f();
        let start = sys::time();
        for _ in 0..ROUNDS {
            f();
        }
        tenths(info, sys::time() - start)
    };
    let rw = rights::READ | rights::WRITE;
    let identify = micro(&mut || {
        let _ = slot(first).identify();
    });
    let map_unmap = micro(&mut || {
        let _ = vspace::map_frame(
            first,
            process_slot::VSPACE,
            TRANSFER_HERE,
            rw,
            attr::EXECUTE_NEVER,
        );
        let _ = vspace::unmap_frame(first);
    });
    let null = micro(&mut || sys::yield_now());
    let touch = micro(&mut || {
        let _ = vspace::map_frame(
            first,
            process_slot::VSPACE,
            TRANSFER_HERE,
            rw,
            attr::EXECUTE_NEVER,
        );
        // SAFETY: just mapped read-write; nothing else uses it.
        unsafe { mapped::<u64>(TRANSFER_HERE).write_volatile(1) };
        let _ = vspace::unmap_frame(first);
    });
    println!(
        "per call: yield {}, identify {}, map+unmap {}, map+write+unmap {}",
        microseconds(null),
        microseconds(identify),
        microseconds(map_unmap),
        microseconds(touch)
    );
}

/// Time round trips that move bytes to a peer and get their checksum back:
/// through a ring large enough for each message to be one record, through a
/// small one in pieces, and by page transfer.
pub fn measure_transfer(info: &Env) {
    let data: Vec<u8> = (0..MAX_LEN).map(|k| (k * 7 + k / 251) as u8).collect();
    let whole = time_channel(info, &data, 32);
    let pieces = time_channel(info, &data, 4);
    let transfer = time_transfer(info, &data);

    println!(
        "round trips of n bytes, through a 128 KiB ring, a 16 KiB ring, and by page transfer \
         ({} Hz timer):",
        info.timer_hz
    );
    for (i, n) in SIZES.into_iter().enumerate() {
        println!(
            "  {n:>6} B: {}, {}, {}",
            microseconds(whole[i]),
            microseconds(pieces[i]),
            microseconds(transfer[i])
        );
    }
}

/// Where the stack of the thread that echoes is, used for nothing else.
const STACK: usize = 0x10_1000_0000;

/// The lengths of the short messages timed, in words.
const SHORT: [usize; 5] = [1, 4, 16, 64, MAX_MESSAGE_LENGTH];

/// Time short messages echoed by a peer that answers calls: as the words of
/// calls it answers with `label`, or, for `CALL_IN_RING`, in the channel, with
/// an empty call to wake it.
fn time_calls(info: &Env, label: usize) -> [u64; SHORT.len()] {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; MAX_MESSAGE_LENGTH];
    let Connection {
        mut channel, ep, ..
    } = connect_peer(&parent, &mut slots, Mode::AnswerCalls, 4, &mut buffer);

    let words: [usize; MAX_MESSAGE_LENGTH] = core::array::from_fn(|i| i * 3 + 1);
    let as_u64 = words.map(|word| word as u64);
    let mut out = [0usize; MAX_MESSAGE_LENGTH];
    let times = SHORT.map(|n| {
        let body = &as_bytes(&as_u64)[..n * 8];
        time(info, |id| {
            if label == echo::CALL_IN_RING {
                channel.send(echo::BYTES, id, body).expect("send");
                endpoint::call(ep, label, &[], &[], &mut []).expect("call");
                let answer = channel.try_receive().expect("receive").expect("an answer");
                assert_eq!((answer.id, answer.body), (id, Some(body)), "the echo");
            } else {
                endpoint::call(ep, label, &words[..n], &[], &mut out).expect("call");
                assert_eq!(out[..n], words[..n], "the echo");
            }
        })
    });

    endpoint::call(ep, echo::CALL_STOP, &[], &[], &mut []).expect("stop");
    disconnect(&parent, slots);
    times
}

/// As `time_calls` with `CALL_REPLY_RECV`, but it is another thread of this process that
/// answers, so what is missing is the change of address space.
fn time_thread_calls(info: &Env) -> [u64; SHORT.len()] {
    let made = |object| Pool::new(object).take().expect("an object");
    let (ep, reply) = (made(object::ENDPOINT), made(object::REPLY));
    let echo = move || -> ! {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut answer = [0; MAX_MESSAGE_LENGTH];
        let mut call = endpoint::recv(ep, reply, &mut words);
        loop {
            let length = call.expect("a call").info.length();
            answer[..length].copy_from_slice(&words[..length]);
            call = endpoint::reply_recv(ep, reply, 0, &answer[..length], &[], &mut words);
        }
    };
    let mut threads = Threads::new(STACK, 4, 255);
    threads.start(Box::new(echo)).expect("a thread");

    let words: [usize; MAX_MESSAGE_LENGTH] = core::array::from_fn(|i| i * 3 + 1);
    let mut out = [0; MAX_MESSAGE_LENGTH];
    SHORT.map(|n| {
        time(info, |_| {
            endpoint::call(ep, 0, &words[..n], &[], &mut out).expect("call");
            assert_eq!(out[..n], words[..n], "the echo");
        })
    })
}

/// As `time_calls`, over a channel alone, each side sleeping on its
/// notification until the other's message.
fn time_short_messages(info: &Env) -> [u64; SHORT.len()] {
    let (parent, mut slots) = channel_resources(info);
    let mut buffer = [0u64; MAX_MESSAGE_LENGTH];
    let Connection { mut channel, .. } =
        connect_peer(&parent, &mut slots, Mode::EchoMessages, 4, &mut buffer);

    let words: [u64; MAX_MESSAGE_LENGTH] = core::array::from_fn(|i| i as u64 * 3 + 1);
    let times = SHORT.map(|n| {
        let body = &as_bytes(&words)[..n * 8];
        time(info, |id| {
            channel.send(echo::BYTES, id, body).expect("send");
            let answer = channel.receive().expect("receive");
            assert_eq!((answer.id, answer.body), (id, Some(body)), "the echo");
        })
    });
    stop_peer(&mut channel);
    disconnect(&parent, slots);
    times
}

/// Time short messages echoed by another process, by the ways they can
/// travel: calls answered by REPLY_RECV, calls answered by REPLY and then
/// RECV, a channel with an empty call to wake the peer, and a channel alone. Before
/// them, the first of these to another thread of this process.
pub fn measure_calls(info: &Env) {
    let thread = time_thread_calls(info);
    let reply_recv = time_calls(info, echo::CALL_REPLY_RECV);
    let reply = time_calls(info, echo::CALL_REPLY);
    let in_ring = time_calls(info, echo::CALL_IN_RING);
    let channel = time_short_messages(info);

    println!(
        "echoes of n words: call to a thread, call (REPLY_RECV), call (REPLY, RECV), \
         ring + call, channel:"
    );
    for (i, n) in SHORT.into_iter().enumerate() {
        println!(
            "  {n:>6} words: {}, {}, {}, {}, {}",
            microseconds(thread[i]),
            microseconds(reply_recv[i]),
            microseconds(reply[i]),
            microseconds(in_ring[i]),
            microseconds(channel[i])
        );
    }
}
