//! The reading end of a ring. Everything the producer writes is checked
//! before it is used: it may be another process, and hostile.

use core::sync::atomic::{Ordering, fence};

use sap_sys::address::mapped;
use sap_sys::notification;

use crate::{
    ConsumerPage, HEADER, Layout, PAD, ProducerPage, Record, RingError, WORD, record_words,
};

/// The reading end of a ring.
pub struct Consumer {
    producer: *const ProducerPage,
    data: *const u64,
    consumer: *mut ConsumerPage,
    layout: Layout,
    /// Signals the producer's notification.
    doorbell: usize,
}

/// A record found in the ring, not yet released.
struct Found {
    record: Record,
    /// Where its header is, in words from the start of the ring.
    at: usize,
    /// The consumer's index just past it.
    end: u32,
}

impl Consumer {
    /// # Safety
    /// The pages of `layout` must be mapped, the consumer page read-write
    /// and the rest at least read-only, and used by no other consumer.
    /// `doorbell` is a notification capability that signals the producer.
    pub unsafe fn new(layout: Layout, doorbell: usize) -> Self {
        Self {
            producer: mapped(layout.producer_page()),
            data: mapped(layout.data()),
            consumer: mapped(layout.consumer_page()),
            layout,
            doorbell,
        }
    }

    /// The most records the ring holds at once.
    pub fn max_records(&self) -> usize {
        self.layout.capacity() / HEADER
    }

    fn pages(&self) -> (&ProducerPage, &ConsumerPage) {
        // SAFETY: mapped as `new` requires; both hold only atomics.
        unsafe { (&*self.producer, &*self.consumer) }
    }

    /// Take the next record, if there is one, copying its body into `out`,
    /// whose first `record.len` bytes are then the body. One longer than
    /// `out` is dropped, with an error that describes it.
    pub fn try_recv(&mut self, out: &mut [u64]) -> Result<Option<Record>, RingError> {
        let Some(Found { record, at, end }) = self.find()? else {
            return Ok(None);
        };
        if record.len > out.len() * WORD {
            self.release(end);
            return Err(RingError::TooLong(record));
        }

        let words = record.len.div_ceil(WORD);
        for (i, word) in out.iter_mut().take(words).enumerate() {
            // SAFETY: inside the record, which `find` checked lies inside
            // the ring; volatile, since the producer may still write it.
            *word = unsafe { self.data.add(at + HEADER + i).read_volatile() };
        }
        self.release(end);
        Ok(Some(record))
    }

    /// Describe the next record, if there is one, and leave it in the ring.
    pub fn peek(&mut self) -> Result<Option<Record>, RingError> {
        Ok(self.find()?.map(|found| found.record))
    }

    /// Take the next record, if there is one, lending `read` its body in
    /// place, without a copy. The record is released when `read` returns.
    ///
    /// # Safety
    /// The producer must not write a record after publishing it: reading
    /// memory another process writes is undefined behavior in Rust. Only
    /// for a producer in the same trust domain (design/ipc.md in sap-docs).
    pub unsafe fn try_recv_in_place<R>(
        &mut self,
        read: impl FnOnce(Record, &[u8]) -> R,
    ) -> Result<Option<R>, RingError> {
        let Some(Found { record, at, end }) = self.find()? else {
            return Ok(None);
        };
        // SAFETY: inside the ring (`find` checked), not written while lent
        // (the caller's guarantee), and released only after `read` returns.
        let body = unsafe {
            let start = self.data.add(at + HEADER).cast::<u8>();
            core::slice::from_raw_parts(start, record.len)
        };
        let result = read(record, body);
        self.release(end);
        Ok(Some(result))
    }

    /// Find the next record that isn't padding, and check its header against
    /// the ring. Takes a bounded time whatever the producer does: a padding
    /// record comes once at the end of the ring, never twice in a row.
    fn find(&mut self) -> Result<Option<Found>, RingError> {
        for _ in 0..2 {
            let Some(found) = self.find_any()? else {
                return Ok(None);
            };
            if found.record.kind != PAD {
                return Ok(Some(found));
            }
            self.release(found.end);
        }
        Err(RingError::Corrupt)
    }

    /// Find the next record, padding included.
    fn find_any(&self) -> Result<Option<Found>, RingError> {
        let capacity = self.layout.capacity();
        let (theirs, mine) = self.pages();
        let consumed = mine.consumed.load(Ordering::Relaxed);
        let produced = theirs.produced.load(Ordering::Acquire);

        let available = produced.wrapping_sub(consumed) as usize;
        if available == 0 {
            return Ok(None);
        }
        // Records are an even number of words, header included.
        if available > capacity || !available.is_multiple_of(2) {
            return Err(RingError::Corrupt);
        }

        // Each header word is read once, then checked.
        let at = consumed as usize % capacity;
        // SAFETY: `at` and `at + 1` are inside the ring: this side's index
        // is even, and so is the capacity. Volatile, as in `try_recv`.
        let (first, id) = unsafe {
            (
                self.data.add(at).read_volatile(),
                self.data.add(at + 1).read_volatile(),
            )
        };
        let record = Record {
            kind: (first >> 32) as u32,
            id,
            len: first as u32 as usize,
        };
        let words = record_words(record.len);
        if record.len > self.layout.max_body() || words > available || at + words > capacity {
            return Err(RingError::Corrupt);
        }

        Ok(Some(Found {
            record,
            at,
            end: consumed.wrapping_add(words as u32),
        }))
    }

    /// Give records up to `end` back to the producer.
    fn release(&mut self, end: u32) {
        let (theirs, mine) = self.pages();
        mine.consumed.store(end, Ordering::Release);
        fence(Ordering::SeqCst);
        if theirs.producer_waiting.load(Ordering::Relaxed) != 0 {
            let _ = notification::signal(self.doorbell);
        }
    }

    /// Whether nothing is published that this side hasn't taken.
    pub fn is_empty(&self) -> bool {
        let (theirs, mine) = self.pages();
        theirs.produced.load(Ordering::Acquire) == mine.consumed.load(Ordering::Relaxed)
    }

    /// Say that this side is about to sleep until there is a record, so the
    /// producer signals when it publishes one. False if there is one
    /// already: don't sleep. Either way, call `done_waiting` afterwards.
    pub fn prepare_to_wait(&mut self) -> bool {
        let (_, mine) = self.pages();
        mine.consumer_waiting.store(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        self.is_empty()
    }

    /// Say that this side is awake.
    pub fn done_waiting(&mut self) {
        let (_, mine) = self.pages();
        mine.consumer_waiting.store(0, Ordering::Relaxed);
    }
}
