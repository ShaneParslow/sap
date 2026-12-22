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
    Released(usize),
}

/// The writing end of a ring.
pub struct Producer {
    producer: *mut ProducerPage,
    data: *mut u64,
    consumer: *const ConsumerPage,
    layout: Layout,
    /// Signals the consumer's notification.
    doorbell: usize,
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
    fn find_room(&self, words: usize) -> Option<(usize, usize)> {
        let (mine, theirs) = self.pages();
        let capacity = self.layout.capacity();

        let produced = mine.produced.load(Ordering::Relaxed);
        let to_end = capacity - produced % capacity;
        let padding = if words <= to_end { 0 } else { to_end };

        // The consumer writes `consumed`, so it can't be trusted: an index
        // ahead of `produced` wraps to a huge count, which reads as full,
        // the same as a consumer that stops reading.
        let used = produced.wrapping_sub(theirs.consumed.load(Ordering::Acquire));
        let fits = used <= capacity && capacity - used >= padding + words;
        fits.then_some((produced, padding))
    }

    /// Where the next record goes: every record published lies before it.
    pub fn position(&self) -> usize {
        self.pages().0.produced.load(Ordering::Relaxed)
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
                unread <= produced.wrapping_sub(position)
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
            unsafe { self.write_header(produced % capacity, PAD, 0, length) };
        }

        let position = produced.wrapping_add(padding);
        let at = position % capacity;
        // SAFETY: `at..at + words` is inside the ring (records never wrap)
        // and released by the consumer.
        unsafe {
            self.write_header(at, kind, id, body.len());
            let to = self.data.add(at + HEADER).cast::<u8>();
            core::ptr::copy_nonoverlapping(body.as_ptr(), to, body.len());
        }

        let (mine, theirs) = self.pages();
        mine.produced
            .store(position.wrapping_add(words), Ordering::Release);
        fence(Ordering::SeqCst);
        if theirs.consumer_waiting.load(Ordering::Relaxed) != 0 {
            let _ = notification::signal(self.doorbell);
        }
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
