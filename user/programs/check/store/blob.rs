//! Blobs in the store (`Blob` in `interfaces/system/blob.capnp`, `BlobWriter` in
//! `store.capnp`): bytes that are written once, and read in parts of any size.

use alloc::vec::Vec;

use sap_interfaces::rpc::{blob, blob_writer, storage_account};
use sap_interfaces::store_capnp::{ACCOUNT_COST, BLOB_COST, REF_COST};
use sap_rpc::{CALL_WORDS, Error, Kind, RETURN_WORDS, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::channels::MAX_CALL;
use sap_rt::slots::OwnedSlot;
use sap_rt::{println, sys};

use super::{Client, LIMIT, is_refused, keep, words};
use crate::Env;
use crate::channels::with_channel;

/// The bytes of one of the pieces that the store keeps a blob in (`store/blob.rs`).
const PIECE: usize = 32 * 1024;

/// The most bytes that a call through the kernel takes, and that its answer gives: what
/// the message's own words and the pointer to them leave.
pub const WRITTEN: usize = (MAX_MESSAGE_LENGTH - CALL_WORDS - 1) * 8;
const READ: usize = (MAX_MESSAGE_LENGTH - RETURN_WORDS - 1) * 8;

/// The same on a channel.
pub const WRITTEN_ON_CHANNEL: usize = (MAX_CALL - CALL_WORDS - 1) * 8;

/// `size` bytes, no two pieces of which are the same.
pub fn some_bytes(size: usize) -> Vec<u8> {
    let bytes = (0..size as u32).map(|at| (at.wrapping_mul(0x9e37_79b1) >> 24) as u8);
    bytes.collect()
}

impl Client {
    /// The writer of a new blob of `account`'s, of `size` bytes.
    pub fn create_blob(&self, account: impl Into<usize>, size: u64) -> Result<OwnedSlot, Error> {
        let mut words = words();
        let mut account = storage_account::Client(self.object(account.into()));
        let reply = account.create_blob(&mut words, |mut params, _| params.set_size(size))?;
        Ok(keep(reply.get()?.writer_slot(&reply.capabilities())))
    }

    /// Write the next bytes, as many as one call takes at most.
    pub fn write_blob(&self, writer: &OwnedSlot, data: &[u8]) -> Result<(), Error> {
        let mut words = words();
        let mut writer = blob_writer::Client(self.object(writer.number()));
        let written = writer.write(&mut words, |mut params, _| params.set_data(data));
        written.map(drop)
    }

    /// The blob that was written, and its hash.
    fn finish_blob(&self, writer: &OwnedSlot) -> Result<(OwnedSlot, Vec<u8>), Error> {
        let mut words = words();
        let mut writer = blob_writer::Client(self.object(writer.number()));
        let reply = writer.finish(&mut words, |_, _| ())?;
        let results = reply.get()?;
        let blob = keep(results.blob_slot(&reply.capabilities()));
        Ok((blob, results.get_hash().expect("a hash").into()))
    }

    /// A new blob of `account`'s with `bytes`.
    pub fn make_blob(&self, account: impl Into<usize>, bytes: &[u8]) -> OwnedSlot {
        let writer = self.create_blob(account, bytes.len() as u64);
        let writer = writer.expect("a new blob");
        for part in bytes.chunks(WRITTEN) {
            self.write_blob(&writer, part).expect("write");
        }
        let (blob, hash) = self.finish_blob(&writer).expect("finish");
        assert_eq!(hash, blake3::hash(bytes).as_bytes(), "its hash");
        blob
    }

    /// Bytes of `blob` from `offset` on, at most `length`.
    fn read_blob(&self, blob: usize, offset: u64, length: u64) -> Result<Vec<u8>, Error> {
        let mut words = words();
        let mut blob = blob::Client(self.object(blob));
        let reply = blob.read(&mut words, |mut params, _| {
            params.set_offset(offset);
            params.set_length(length);
        })?;
        Ok(reply.get()?.get_data().expect("the bytes").into())
    }

    /// Check that `blob` has `bytes`, and says so.
    pub fn check_blob(&self, blob: usize, bytes: &[u8]) {
        let mut words = words();
        let mut client = blob::Client(self.object(blob));
        let reply = client.describe(&mut words, |_, _| ()).expect("describe");
        let results = reply.get().expect("describe");
        assert_eq!(results.get_size(), bytes.len() as u64);
        let hash = results.get_hash().expect("its hash");
        assert_eq!(hash, blake3::hash(bytes).as_bytes());

        let mut read = Vec::new();
        loop {
            let part = self.read_blob(blob, read.len() as u64, u64::MAX);
            let part = part.expect("read");
            if part.is_empty() {
                break;
            }
            read.extend(part);
        }
        assert!(read == bytes, "the bytes of a blob");
    }
}

/// What a blob of `size` bytes costs its account.
fn cost(size: usize) -> u64 {
    BLOB_COST + size.next_multiple_of(4096) as u64
}

pub fn check_blobs(info: &Env, client: &Client, top: usize, temporary: usize) {
    let (account, control) = client.child(top, 1 << 20).expect("an account");
    let used = || client.used(&account).expect("usage");

    // Every size about where something changes, each read as it was written.
    for size in [0, 1, 7, 8, 9, PIECE - 1, PIECE, PIECE + 1, 2 * PIECE] {
        let bytes = some_bytes(size);
        let blob = client.make_blob(&account, &bytes);
        client.check_blob(blob.number(), &bytes);
        assert_eq!(used(), cost(size), "what {size} bytes cost");
        client.collect(&account).expect("collect");
        assert_eq!(used(), 0, "one that nothing leads to");
        let gone = client.read_blob(blob.number(), 0, 1);
        assert!(is_refused(gone, Kind::Failed), "one that was freed");
    }

    check_parts(client, account.number());
    check_blob_refusals(client, account.number(), temporary);
    check_blob_links(client, account.number());
    client.end(&control).expect("end");
    measure(info, client, top);
}

/// Parts of a blob, wherever they start and however long they are.
fn check_parts(client: &Client, account: usize) {
    let bytes = some_bytes(PIECE + 100);
    let blob = client.make_blob(account, &bytes);
    let read = |offset, length| {
        client
            .read_blob(blob.number(), offset, length)
            .expect("read")
    };
    let end = bytes.len() as u64;

    assert_eq!(read(3, 5), bytes[3..8]);
    assert_eq!(read(0, u64::MAX), bytes[..READ], "as many as fit");
    assert_eq!(read(end - 2, 100), bytes[bytes.len() - 2..], "to the end");
    for (offset, length) in [(end, 1), (end + 1, 1), (u64::MAX, u64::MAX), (0, 0)] {
        assert_eq!(read(offset, length), [], "nothing at {offset}");
    }
    let across = read(PIECE as u64 - 2, 10);
    assert!(!across.is_empty(), "something across two pieces");
    assert_eq!(across, bytes[PIECE - 2..PIECE - 2 + across.len()]);
}

/// What a writer refuses changes nothing, and nor does finishing again.
fn check_blob_refusals(client: &Client, account: usize, temporary: usize) {
    client.collect(account).expect("collect");
    let before = client.used(account).expect("usage");
    for size in [1 << 20, u64::MAX - 1, u64::MAX] {
        let large = client.create_blob(account, size);
        assert!(is_refused(large, Kind::Overloaded), "{size} bytes");
    }
    assert_eq!(
        client.used(account),
        Ok(before),
        "refused, it costs nothing"
    );

    let writer = client.create_blob(account, 10).expect("a blob");
    client.write_blob(&writer, b"0123456").expect("write");
    let early = client.finish_blob(&writer).map(drop);
    assert!(is_refused(early, Kind::Failed), "not all of its bytes");
    let more = client.write_blob(&writer, b"789a");
    assert!(is_refused(more, Kind::Failed), "more than all");
    let root = client.root(account).expect("its root");
    let linked = client.write(&root, &[], 0, "", &[writer.number()]);
    assert!(is_refused(linked, Kind::Failed), "a writer in a value");

    client.write_blob(&writer, b"789").expect("write");
    let (blob, hash) = client.finish_blob(&writer).expect("finish");
    client.check_blob(blob.number(), b"0123456789");
    let late = client.write_blob(&writer, b"");
    assert!(is_refused(late, Kind::Failed), "one that is finished");
    let (again, same) = client.finish_blob(&writer).expect("finish again");
    assert_eq!(hash, same);
    client.check_blob(again.number(), b"0123456789");

    // Freed while it is written.
    let writer = client.create_blob(account, 10).expect("a blob");
    client.write_blob(&writer, b"0123456").expect("write");
    client.collect(account).expect("collect");
    let gone = client.write_blob(&writer, b"789");
    assert!(is_refused(gone, Kind::Failed), "one that was freed");
    assert_eq!(client.used(account), Ok(before));

    // A temporary one, where that may be.
    let scratch = client.make_blob(temporary, b"scratch");
    client.check_blob(scratch.number(), b"scratch");
    let lasting = client.write(&root, &[], 0, "", &[scratch.number()]);
    assert!(is_refused(lasting, Kind::Failed), "in a lasting value");
    client.collect(temporary).expect("collect");
}

/// A blob is there as long as its account's own values lead to it.
fn check_blob_links(client: &Client, account: usize) {
    let root = client.root(account).expect("its root");
    let (child, control) = client.child(account, LIMIT).expect("an account");
    let holder = client.create(account).expect("a ref");
    let kept = client.make_blob(account, b"kept");
    let theirs = client.make_blob(&child, b"theirs");
    client.set(&holder, 1, &[kept.number(), theirs.number()]);
    client.set(&root, 0, &[holder.number(), control.number()]);

    client.collect(account).expect("collect");
    let found = client.read(&holder).expect("read");
    client.check_blob(found.link(0), b"kept");
    client.check_blob(found.link(1), b"theirs");

    // Another account's link doesn't keep it, and its account's end frees it.
    client.collect(&child).expect("collect");
    assert_eq!(client.used(&child), Ok(0));
    let found = client.read(&holder).expect("read");
    assert!(found.links[1].is_none(), "one that is gone");
    let ended = client.make_blob(&child, b"ended");
    client.end(&control).expect("end");
    let gone = client.read_blob(ended.number(), 0, 1);
    assert!(is_refused(gone, Kind::Failed), "its account ended");

    client.set(&root, 0, &[]);
    client.collect(account).expect("collect");
    let empty = client.used(account).expect("usage");
    assert!(empty < REF_COST.min(ACCOUNT_COST), "{empty} bytes left");
}

/// How fast a blob as large as a program is written and read on a channel.
fn measure(info: &Env, client: &Client, top: usize) {
    const SIZE: usize = 512 * 1024;
    let bytes = some_bytes(SIZE);
    let (account, control) = client.child(top, 1 << 20).expect("an account");
    let writer = client.create_blob(&account, SIZE as u64).expect("a blob");

    let start = sys::time();
    with_channel(
        writer.number(),
        Window::NONE,
        |connection, on_store, words| {
            let mut writer = blob_writer::Client(connection.object(on_store));
            for part in bytes.chunks(WRITTEN_ON_CHANNEL) {
                let written = writer.write(words, |mut params, _| params.set_data(part));
                written.map(drop).expect("write on a channel");
            }
        },
    );
    let written = sys::time();

    let (blob, _) = client.finish_blob(&writer).expect("finish");
    let start_to_read = sys::time();
    with_channel(
        blob.number(),
        Window::NONE,
        |connection, on_store, words| {
            let mut blob = blob::Client(connection.object(on_store));
            let mut at = 0;
            while at < SIZE {
                let reply = blob.read(words, |mut params, _| {
                    params.set_offset(at as u64);
                    params.set_length(u64::MAX);
                });
                let reply = reply.expect("read on a channel");
                let data = reply.get().expect("an answer").get_data();
                let data = data.expect("the bytes");
                assert!(*data == bytes[at..at + data.len()] && !data.is_empty());
                at += data.len();
            }
        },
    );
    let read = sys::time();
    client.end(&control).expect("end");

    let milliseconds = |ticks| ticks * 1000 / info.timer_hz;
    println!(
        "blobs have the bytes that were written, in parts of any size, for as long as something \
         leads to them; {} KiB take {} ms to write on a channel and {} ms to read",
        SIZE / 1024,
        milliseconds(written - start),
        milliseconds(read - start_to_read)
    );
}
