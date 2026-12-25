//! The writing end of a ring.

use core::sync::atomic::{Ordering, fence};

use sap_sys::address::mapped;
use sap_sys::notification;

use crate::{ConsumerPage, HEADER, Layout, PAD, ProducerPage, WORD, record_words};

/// What a producer waits for the consumer to release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    /// Room for a record with a body of this many bytes.
    Record(usize),
    /// Everything published up to this `Producer::position`.
    Released(u64),
}

/// The writing end of a ring.
pub struct Producer {
    producer: *mut ProducerPage,
    data: *mut u64,
    consumer: *const ConsumerPage,
    layout: Layout,
    /// Signals the consumer's notification.
    doorbell: usize,
    /// Words this producer has published, padding included. The ring's index
    /// wraps around after 32 GiB; this never does, so a position stays
    /// comparable however long ago it was.
    published: u64,
}

impl Producer {
    /// # Safety
    /// The pages of `layout` must be mapped, the consumer page at least
    /// read-only and the rest read-write, and used by no other producer.
    /// `doorbell` is a notification capability that signals the consumer.
    pub unsafe fn new(layout: Layout, doorbell: usize) -> Self {
        Self {
            producer: mapped(layout.producer_page()),
            data: mapped(layout.data()),
            consumer: mapped(layout.consumer_page()),
            layout,
            doorbell,
            published: 0,
        }
    }

    /// The longest body `try_send` takes, in bytes.
    pub fn max_body(&self) -> usize {
        self.layout.max_body()
    }

    fn pages(&self) -> (&ProducerPage, &ConsumerPage) {
        // SAFETY: mapped as `new` requires; both hold only atomics.
        unsafe { (&*self.producer, &*self.consumer) }
    }

    /// Where a record of `words` words would go: the producer's index now,
    /// and the words of padding before it, if the consumer has released
    /// enough of the ring.
    fn find_room(&self, words: usize) -> Option<(u32, usize)> {
        let (mine, theirs) = self.pages();
        let capacity = self.layout.capacity();

        let produced = mine.produced.load(Ordering::Relaxed);
        let to_end = capacity - produced as usize % capacity;
        let padding = if words <= to_end { 0 } else { to_end };

        // The consumer writes `consumed`, so it can't be trusted: an index
        // ahead of `produced` wraps to a huge count, which reads as full,
        // the same as a consumer that stops reading.
        let used = produced.wrapping_sub(theirs.consumed.load(Ordering::Acquire)) as usize;
        let fits = used <= capacity && capacity - used >= padding + words;
        fits.then_some((produced, padding))
    }

    /// How much this producer has published, to ask later whether the consumer
    /// has released all of it (`Space::Released`).
    pub fn position(&self) -> u64 {
        self.published
    }

    /// Whether the consumer has released what `space` asks for.
    pub fn has(&self, space: Space) -> bool {
        match space {
            Space::Record(len) => self.find_room(record_words(len)).is_some(),
            Space::Released(position) => {
                let (mine, theirs) = self.pages();
                let produced = mine.produced.load(Ordering::Relaxed);
                let unread = produced.wrapping_sub(theirs.consumed.load(Ordering::Acquire));
                // An index ahead of `produced` wraps to a huge count here
                // too, and releases nothing.
                let is_valid = unread as usize <= self.layout.capacity();
                is_valid && u64::from(unread) <= self.published - position
            }
        }
    }

    /// Publish a record if the ring has room for it: whether it did.
    /// `kind` is not 0, and `body` at most `max_body` bytes.
    pub fn try_send(&mut self, kind: u32, id: u64, body: &[u8]) -> bool {
        assert!(kind != PAD, "ring: kind 0 is reserved");
        assert!(body.len() <= self.max_body(), "ring: record too long");

        let capacity = self.layout.capacity();
        let words = record_words(body.len());
        let Some((produced, padding)) = self.find_room(words) else {
            return false;
        };

        if padding != 0 {
            let length = (padding - HEADER) * WORD;
            // SAFETY: from here to the end of the ring is released, and
            // holds a header, since records are an even number of words.
            unsafe { self.write_header(produced as usize % capacity, PAD, 0, length) };
        }

        let position = produced.wrapping_add(padding as u32);
        let at = position as usize % capacity;
        // SAFETY: `at..at + words` is inside the ring (records never wrap)
        // and released by the consumer.
        unsafe {
            self.write_header(at, kind, id, body.len());
            let to = self.data.add(at + HEADER).cast::<u8>();
            core::ptr::copy_nonoverlapping(body.as_ptr(), to, body.len());
        }

        let (mine, theirs) = self.pages();
        mine.produced
            .store(position.wrapping_add(words as u32), Ordering::Release);
        fence(Ordering::SeqCst);
        if theirs.consumer_waiting.load(Ordering::Relaxed) != 0 {
            let _ = notification::signal(self.doorbell);
        }
        self.published += (padding + words) as u64;
        true
    }

    /// Say that this side is about to sleep until there is `space`, so the
    /// consumer signals when it releases some. False if there is already:
    /// don't sleep. Either way, call `done_waiting` afterwards.
    pub fn prepare_to_wait(&mut self, space: Space) -> bool {
        let (mine, _) = self.pages();
        mine.producer_waiting.store(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        !self.has(space)
    }

    /// Say that this side is awake.
    pub fn done_waiting(&mut self) {
        let (mine, _) = self.pages();
        mine.producer_waiting.store(0, Ordering::Relaxed);
    }

    /// # Safety
    /// `at` and `at + 1` must be words of the ring the consumer released.
    unsafe fn write_header(&mut self, at: usize, kind: u32, id: u64, len: usize) {
        let first = u64::from(kind) << 32 | len as u64;
        // SAFETY: per the caller's guarantee.
        unsafe {
            self.data.add(at).write(first);
            self.data.add(at + 1).write(id);
        }
    }
}
