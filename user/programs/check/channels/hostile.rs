//! What the other end of a channel can do to this one: anything, to the
//! memory it writes. Here check is both ends, over memory of its own, so it
//! can write what no correct peer would, exactly or at random, and see what
//! the channel makes of it. Nothing sleeps: only calls that don't wait are
//! used.

use alloc::alloc::{Layout as Allocation, alloc_zeroed, dealloc};
use core::sync::atomic::{AtomicU32, Ordering};

use sap_channel::{Capabilities, Channel, End, Error, MORE, Message, Received};
use sap_process::process_slot;
use sap_ring::{Layout, PAGE, Producer};
use sap_rt::address::mapped;
use sap_rt::println;

/// Words in the ring, one data page of them.
const CAPACITY: usize = PAGE / 8;
/// Pages of one ring: its producer page, data page and consumer page.
const RING_PAGES: usize = 3;
/// The longest message the channels here take, in words.
const BUFFER_WORDS: usize = 300;

/// The byte guard pages are filled with.
const GUARD: u8 = 0xa5;

/// Two rings, each between two guard pages, in memory of check's.
pub(super) struct Rings {
    start: *mut u8,
}

impl Rings {
    const PAGES: usize = 2 * RING_PAGES + 3;

    fn allocation() -> Allocation {
        Allocation::from_size_align(Self::PAGES * PAGE, PAGE).unwrap()
    }

    pub(super) fn new() -> Self {
        // SAFETY: a size that isn't 0.
        let start = unsafe { alloc_zeroed(Self::allocation()) };
        assert!(!start.is_null(), "memory for two rings");
        // So that the rings can be reached by address, as mapped ones are.
        start.expose_provenance();
        let rings = Rings { start };
        for guard in Self::guards() {
            // SAFETY: a page of the allocation.
            unsafe { rings.start.add(guard * PAGE).write_bytes(GUARD, PAGE) };
        }
        rings
    }

    /// The guard pages, by index.
    fn guards() -> [usize; 3] {
        [0, 1 + RING_PAGES, 2 + 2 * RING_PAGES]
    }

    fn are_guards_intact(&self) -> bool {
        Self::guards().into_iter().all(|guard| {
            // SAFETY: a page of the allocation, which nothing else writes now.
            let page = unsafe { core::slice::from_raw_parts(self.start.add(guard * PAGE), PAGE) };
            page.iter().all(|&byte| byte == GUARD)
        })
    }

    /// The ring the victim reads, and the one it writes.
    pub(super) fn inbound(&self) -> Layout {
        Layout::new(self.start.addr() + PAGE, 1)
    }

    pub(super) fn outbound(&self) -> Layout {
        Layout::new(self.start.addr() + (2 + RING_PAGES) * PAGE, 1)
    }

    /// The producer's and the consumer's index of `ring`.
    pub(super) fn indices(&self, ring: Layout) -> (&AtomicU32, &AtomicU32) {
        let last = ring.base + (RING_PAGES - 1) * PAGE;
        // SAFETY: the first words of the ring's producer and consumer pages,
        // which hold these, inside the allocation.
        unsafe { (&*mapped(ring.base), &*mapped(last)) }
    }

    /// Start both sides of `ring` at `index`, as if that many words had gone
    /// through it.
    fn start_at(&self, ring: Layout, index: u32) {
        let (produced, consumed) = self.indices(ring);
        produced.store(index, Ordering::Relaxed);
        consumed.store(index, Ordering::Relaxed);
    }

    /// Write `value` as word `index` of `ring`'s data.
    fn write(&self, ring: Layout, index: u32, value: u64) {
        let address = ring.base + PAGE + index as usize % CAPACITY * 8;
        // SAFETY: inside the ring's data page; no reference to it exists.
        unsafe { mapped::<u64>(address).write_volatile(value) };
    }

    /// Write the headers of `records` (kind, id, length) into the inbound
    /// ring from `index`, one after the other: the index past them. Publishes
    /// nothing.
    pub(super) fn write_records(&self, mut index: u32, records: &[(u32, u64, usize)]) -> u32 {
        for &(kind, id, len) in records {
            let header = u64::from(kind) << 32 | len as u64;
            self.write(self.inbound(), index, header);
            self.write(self.inbound(), index.wrapping_add(1), id);
            let words = (2 + len.div_ceil(8)).next_multiple_of(2);
            index = index.wrapping_add(words as u32);
        }
        index
    }

    /// The victim's end.
    fn channel<'b>(&self, buffer: &'b mut [u64]) -> Channel<'b> {
        self.end((self.inbound(), self.outbound()), None, buffer)
    }

    /// An end that reads the first of `rings` and writes the second.
    pub(super) fn end<'b>(
        &self,
        rings: (Layout, Layout),
        capabilities: Option<Capabilities>,
        buffer: &'b mut [u64],
    ) -> Channel<'b> {
        let end = End {
            inbound: rings.0,
            outbound: rings.1,
            // No signal gets anywhere, and nothing here waits for one.
            doorbell: process_slot::NULL,
            notification: process_slot::NULL,
            capabilities,
        };
        // SAFETY: both rings are in memory that is writable, more than the
        // rights asked for, and outlives the channel's use. What is written
        // here meanwhile, a hostile process could write.
        unsafe { Channel::new(end, buffer) }
    }
}

impl Drop for Rings {
    fn drop(&mut self) {
        // SAFETY: allocated by `new` with this layout.
        unsafe { dealloc(self.start, Self::allocation()) };
    }
}

pub fn check_hostile() {
    check_rules();
    check_changed_message();
    check_wrapping();
    let (whole, dropped, corrupt) = check_random_records();
    check_random_consumer();
    println!(
        "a channel stands up to a hostile peer: each broken rule ends it, and of 20000 rings of \
         random records {corrupt} ended it, with {whole} messages whole and {dropped} dropped"
    );
}

/// Each way to break the rules: records, how many words of them to publish
/// if not all, and what the channel makes of it.
fn check_rules() {
    const LONG: usize = 1024;
    type Outcome = Result<Option<(u32, u64, Option<usize>)>, Error>;
    type Case<'a> = (&'a str, &'a [(u32, u64, usize)], Option<u32>, Outcome);
    let corrupt = Err(Error::Corrupt);
    let cases: [Case; 14] = [
        ("a message", &[(5, 9, 16)], None, Ok(Some((5, 9, Some(16))))),
        ("nothing", &[], None, Ok(None)),
        (
            "pieces",
            &[(5 | MORE, 9, 16), (5, 9, 3)],
            None,
            Ok(Some((5, 9, Some(19)))),
        ),
        ("a first piece", &[(5 | MORE, 9, 16)], None, Ok(None)),
        (
            "a message too long for the buffer",
            &[(5 | MORE, 9, LONG), (5 | MORE, 9, LONG), (5, 9, LONG)],
            None,
            Ok(Some((5, 9, None))),
        ),
        ("less than was described", &[(5, 9, 160)], Some(4), corrupt),
        (
            "more than the ring",
            &[],
            Some(CAPACITY as u32 + 2),
            corrupt,
        ),
        ("an index behind", &[], Some(u32::MAX - 1), corrupt),
        ("half a header", &[(5, 9, 0)], Some(1), corrupt),
        ("a huge length", &[(5, 9, 0xffff_ffff)], Some(2), corrupt),
        (
            "a piece of nothing",
            &[(MORE, 9, 8), (0, 9, 8)],
            None,
            corrupt,
        ),
        (
            "pieces of two messages",
            &[(5 | MORE, 9, 8), (5, 10, 8)],
            None,
            corrupt,
        ),
        (
            "an empty piece",
            &[(5 | MORE, 9, 0), (5, 9, 8)],
            None,
            corrupt,
        ),
        (
            "a piece that isn't whole words",
            &[(5 | MORE, 9, 3), (5, 9, 8)],
            None,
            corrupt,
        ),
    ];

    let rings = Rings::new();
    for (what, records, publish, outcome) in cases {
        let end = rings.write_records(0, records);
        rings.start_at(rings.inbound(), 0);
        let (produced, _) = rings.indices(rings.inbound());
        produced.store(publish.unwrap_or(end), Ordering::Relaxed);

        let mut buffer = [0u64; BUFFER_WORDS];
        let mut channel = rings.channel(&mut buffer);
        let describe = |m: Message| (m.kind, m.id, m.body.map(<[u8]>::len));
        let received = channel.try_receive().map(|m| m.map(describe));
        assert_eq!(received, outcome, "{what}");

        // Once broken, always broken.
        if outcome == corrupt {
            rings.start_at(rings.inbound(), 0);
            assert_eq!(channel.try_receive(), Err(Error::Corrupt), "{what}");
            assert_eq!(channel.send(1, 0, &[]), Err(Error::Corrupt), "{what}");
        }
    }

    // A record that would run past the end of the ring, all of it published.
    let near_end = CAPACITY as u32 - 4;
    rings.start_at(rings.inbound(), near_end);
    let end = rings.write_records(near_end, &[(5, 9, 160)]);
    rings
        .indices(rings.inbound())
        .0
        .store(end, Ordering::Relaxed);
    let mut buffer = [0u64; BUFFER_WORDS];
    let received = rings.channel(&mut buffer).try_receive().map(drop);
    assert_eq!(received, Err(Error::Corrupt), "past the end of the ring");

    // Padding, which only ever comes once in a row.
    rings.start_at(rings.inbound(), 0);
    let end = rings.write_records(0, &[(0, 0, 0), (0, 0, 0), (5, 9, 0)]);
    rings
        .indices(rings.inbound())
        .0
        .store(end, Ordering::Relaxed);
    let mut buffer = [0u64; BUFFER_WORDS];
    let received = rings.channel(&mut buffer).try_receive().map(drop);
    assert_eq!(received, Err(Error::Corrupt), "padding twice");
}

/// A message changed after it was received: the receiver's copy isn't.
fn check_changed_message() {
    let rings = Rings::new();
    let end = rings.write_records(0, &[(5, 9, 8)]);
    rings.write(rings.inbound(), 2, 42);
    let (produced, _) = rings.indices(rings.inbound());
    produced.store(end, Ordering::Relaxed);

    let mut buffer = [0u64; BUFFER_WORDS];
    let mut channel = rings.channel(&mut buffer);
    let message = channel.try_receive().unwrap().expect("a message");
    rings.write(rings.inbound(), 2, 43);
    assert_eq!(message.body, Some(&42u64.to_le_bytes()[..]));
}

/// Messages of many lengths, sent and received correctly, across the point
/// where the indices wrap around.
fn check_wrapping() {
    let rings = Rings::new();
    rings.start_at(rings.inbound(), 0u32.wrapping_sub(4 * CAPACITY as u32 - 6));
    // SAFETY: the inbound ring, whose only producer this is.
    let mut producer = unsafe { Producer::new(rings.inbound(), process_slot::NULL) };
    let mut buffer = [0u64; BUFFER_WORDS];
    let mut channel = rings.channel(&mut buffer);

    let bytes: [u8; 2048] = core::array::from_fn(|i| (i * 7 + i / 251) as u8);
    for len in (0..=producer.max_body()).step_by(13) {
        assert!(producer.try_send(3, len as u64, &bytes[..len]), "room");
        let wanted = Message {
            kind: 3,
            id: len as u64,
            body: Some(&bytes[..len]),
            capabilities: Received::default(),
        };
        assert_eq!(channel.try_receive(), Ok(Some(wanted)));
    }
    let (produced, _) = rings.indices(rings.inbound());
    assert!(
        produced.load(Ordering::Relaxed) < u32::MAX / 2,
        "the index should have wrapped around"
    );
}

/// Pseudo-random numbers (xorshift64*).
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A number below `limit`.
    pub fn below(&mut self, limit: usize) -> usize {
        (self.next() >> 32) as usize % limit
    }

    /// A record's kind and length: mostly plausible, sometimes anything.
    fn record(&mut self) -> (u32, u64, usize) {
        let kind = match self.below(64) {
            0 => 0,
            1 => MORE,
            2 => self.next() as u32,
            3..32 => 1 | MORE,
            _ => 1,
        };
        let len = match self.below(64) {
            0 => 0,
            1 => self.next() as u32 as usize,
            2 => self.below(CAPACITY * 16),
            3..6 => self.below(64),
            _ => self.below(64) * 8,
        };
        (kind, u64::from(self.below(64) == 0), len)
    }
}

/// Rings of random records, published to a random point: whatever arrives,
/// the channel stays inside its memory, says only what the rules allow, and
/// once it says a peer is corrupt, keeps saying so. Returns how many messages
/// arrived whole, how many were dropped, and how many channels ended.
fn check_random_records() -> (usize, usize, usize) {
    let mut random = Random(0x5a9c_afe1);
    let rings = Rings::new();
    let (mut whole, mut dropped, mut corrupt) = (0, 0, 0);
    for _ in 0..20_000 {
        // The victim's own index is always even; the wrap is a likely start.
        let start = match random.below(2) {
            0 => random.next() as u32 & !1,
            _ => 0u32.wrapping_sub(random.below(CAPACITY) as u32 * 2),
        };
        rings.start_at(rings.inbound(), start);

        let count = random.below(8);
        let records: [_; 8] = core::array::from_fn(|_| random.record());
        let end = rings.write_records(start, &records[..count]);
        let publish = match random.below(8) {
            0 => random.next() as u32,
            1 => start.wrapping_add(random.below(2 * CAPACITY) as u32),
            _ => end,
        };
        let (produced, _) = rings.indices(rings.inbound());
        produced.store(publish, Ordering::Relaxed);

        let mut buffer = [0u64; BUFFER_WORDS];
        let words = random.below(BUFFER_WORDS + 1);
        let mut channel = rings.channel(&mut buffer[..words]);
        let ended = loop {
            match channel.try_receive() {
                Ok(Some(message)) => {
                    assert!(message.kind != 0 && message.kind < MORE, "a kind");
                    match message.body {
                        Some(body) => {
                            assert!(body.len() <= words * 8, "a length");
                            whole += 1;
                        }
                        None => dropped += 1,
                    }
                }
                Ok(None) => break false,
                Err(error) => {
                    assert_eq!(error, Error::Corrupt);
                    break true;
                }
            }
        };
        if ended {
            corrupt += 1;
            assert_eq!(channel.try_receive(), Err(Error::Corrupt));
        }
    }
    assert!(rings.are_guards_intact(), "nothing outside the rings");
    assert!(
        whole > 1000 && dropped > 1000 && (1000..15_000).contains(&corrupt),
        "every outcome should be common: {whole}, {dropped}, {corrupt}"
    );
    (whole, dropped, corrupt)
}

/// A consumer that says it has read anything at all: the producer writes
/// nothing outside its ring, and nothing at all to a ring that would hold
/// more than it can.
fn check_random_consumer() {
    let mut random = Random(0xdead_beef);
    let rings = Rings::new();
    let ring = rings.outbound();
    let bytes = [0x11u8; 2048];
    let (mut sent, mut full) = (0, 0);
    // SAFETY: the outbound ring, whose only producer this is.
    let mut producer = unsafe { Producer::new(ring, process_slot::NULL) };
    for _ in 0..20_000 {
        let (produced, consumed) = rings.indices(ring);
        let used = random.below(2 * CAPACITY);
        let claim = match random.below(4) {
            0 => random.next() as u32,
            _ => produced.load(Ordering::Relaxed).wrapping_sub(used as u32),
        };
        consumed.store(claim, Ordering::Relaxed);

        let used = produced.load(Ordering::Relaxed).wrapping_sub(claim);
        let len = random.below(producer.max_body() + 1);
        if producer.try_send(1, 0, &bytes[..len]) {
            assert!((used as usize) < CAPACITY, "sent into a full ring");
            sent += 1;
        } else {
            full += 1;
        }
    }
    assert!(rings.are_guards_intact(), "nothing outside the rings");
    assert!(sent > 1000 && full > 1000, "both should be common");
}
