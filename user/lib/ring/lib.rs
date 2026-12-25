//! Single-producer, single-consumer rings of variable-length records in
//! shared memory, with notifications as doorbells (design/ipc.md in
//! sap-docs). This is the mechanism, and it never blocks: `sap-channel` waits
//! on it and makes a two-way connection of a pair of rings, which is what
//! programs use.
//!
//! One direction of a channel is a run of pages (`Layout`):
//! - a **producer page**, written by the producer: its index and its
//!   "waiting for space" flag;
//! - **data pages**, written by the producer: the records;
//! - a **consumer page**, written by the consumer: its index and its
//!   "waiting for records" flag.
//!
//! Each side maps the other's pages read-only, so neither can move the
//! other's index. A record is a two-word header (body length in bytes, a
//! kind, an id the application uses to match replies to requests) and the
//! body, padded to an even number of words. Records never wrap: one that
//! doesn't fit before the end of the ring is preceded by a padding record
//! that fills it. A record is published by a release store of the producer's
//! index and released by a release store of the consumer's.
//!
//! The layout is the same whatever the size of a machine word, so that programs of
//! different sizes can share a ring: records are 64-bit words, and the indices and flags
//! are 32-bit, which every machine can load and store at once.
//!
//! **Reading.** The producer can keep writing a record after publishing it,
//! and reading memory that another process writes through ordinary
//! references is undefined behavior in Rust. So `Consumer::try_recv` reads
//! the header once, checks it against the ring, and copies the body out with
//! volatile reads; the caller works on its own copy (the single-fetch rule
//! of design/ipc.md in sap-docs). `Consumer::try_recv_in_place` lends the
//! body in place instead, for a producer trusted not to write what it
//! published.
//!
//! **Waiting.** Neither side makes a system call while the other keeps up: a
//! side signals the other's notification only when the other has said it is
//! waiting (`prepare_to_wait`). Saying so and publishing are both followed by
//! a sequentially consistent fence, then a look at what the other side wrote,
//! so a signal can't be lost between "nothing there" and "sleep".
//!
//! `pages` moves whole pages from one process to another instead. It is
//! slower than copying at every size measured so far, so nothing chooses it
//! by itself.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

use core::sync::atomic::AtomicU32;

mod consumer;
pub mod pages;
mod producer;

pub use consumer::Consumer;
pub use producer::{Producer, Space};

pub const PAGE: usize = 4096;
const WORD: usize = size_of::<u64>();
/// Words in a record header.
const HEADER: usize = 2;
/// The kind of a padding record, which fills the end of the ring.
const PAD: u32 = 0;

/// The start of the page only the producer writes.
#[repr(C)]
struct ProducerPage {
    /// Words published since the ring began; wraps around, which the ring's size, a
    /// power of two, divides.
    produced: AtomicU32,
    /// Not 0 while the producer sleeps for room.
    producer_waiting: AtomicU32,
}

/// The start of the page only the consumer writes.
#[repr(C)]
struct ConsumerPage {
    /// Words released since the ring began; wraps around.
    consumed: AtomicU32,
    /// Not 0 while the consumer sleeps for records.
    consumer_waiting: AtomicU32,
}

/// Where one direction's pages are: the producer page at `base`, then
/// `data_pages` data pages (a power of two), then the consumer page.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub base: usize,
    pub data_pages: usize,
}

impl Layout {
    pub const fn new(base: usize, data_pages: usize) -> Self {
        assert!(
            data_pages.is_power_of_two(),
            "ring: data pages must be a power of two"
        );
        Self { base, data_pages }
    }

    /// Pages in this direction, all contiguous from `base`.
    pub const fn pages(&self) -> usize {
        self.data_pages + 2
    }

    /// Whether the producer writes page `i` (and the consumer only reads
    /// it); otherwise the consumer writes it and the producer only reads.
    pub const fn producer_writes(&self, i: usize) -> bool {
        i != self.pages() - 1
    }

    /// The longest record body, in bytes: half the ring, less a header, so
    /// a record always fits after at most one padding record.
    pub const fn max_body(&self) -> usize {
        (self.capacity() / 2 - HEADER) * WORD
    }

    /// The ring's size in words.
    const fn capacity(&self) -> usize {
        self.data_pages * PAGE / WORD
    }

    fn producer_page(&self) -> usize {
        self.base
    }

    fn data(&self) -> usize {
        self.base + PAGE
    }

    fn consumer_page(&self) -> usize {
        self.base + (self.data_pages + 1) * PAGE
    }
}

/// A record's header: what the producer said about the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    /// Application-defined, never 0.
    pub kind: u32,
    /// Application-defined, typically to match a reply to its request.
    pub id: u64,
    /// The body's length in bytes.
    pub len: usize,
}

/// Why a receive failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    /// The producer broke the ring's rules (an index or a record outside
    /// the ring). Nothing more can be trusted from this ring.
    Corrupt,
    /// The record's body was longer than the caller's buffer; it was
    /// skipped.
    TooLong(Record),
}

/// A word buffer's bytes: record bodies are copied into words, which keeps
/// them aligned for Cap'n Proto.
pub fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: the same memory, as bytes, which have no invalid values.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * WORD) }
}

/// `as_bytes`, mutably.
pub fn as_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as for `as_bytes`; any bytes are valid words.
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * WORD) }
}

/// Words a record with a `len`-byte body occupies, header included: an
/// even number, so the space before the end of the ring always fits a
/// header.
const fn record_words(len: usize) -> usize {
    (HEADER + len.div_ceil(WORD)).next_multiple_of(2)
}
