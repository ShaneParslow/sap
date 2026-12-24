//! What Cap'n Proto RPC messages consist of, whichever way they travel: between
//! processes of sap (`sap-rpc`), or between two machines (`sap-remote`).
//!
//! - `rpc_capnp` is generated from the messages' schema
//!   (`interfaces/system/rpc.capnp`).
//! - `exception` is why a call failed.
//! - `value` copies values of a type that the program doesn't know from one message
//!   into another.
//!
//! No part of this needs sap: its tests run on the host
//! (`cargo test -p sap-message --target x86_64-unknown-linux-gnu`).

#![cfg_attr(not(test), no_std)]

mod exception;
pub mod value;

#[allow(clippy::all, dead_code)]
pub mod rpc_capnp {
    include!(concat!(env!("OUT_DIR"), "/rpc_capnp.rs"));
}

use core::ptr::NonNull;

use capnp::message::{Allocator, ReaderOptions};

pub use exception::{Exception, Kind};

/// The memory a message is written into, which it must fit: one segment. The message
/// stays there when its builder is dropped.
pub struct Segment<'m> {
    words: &'m mut [u64],
}

impl<'m> Segment<'m> {
    pub fn new(words: &'m mut [u64]) -> Self {
        Segment { words }
    }
}

// SAFETY: the one segment is the memory borrowed, whole words, zeroed, and
// given out once: a second request panics, as the first leaves nothing.
unsafe impl Allocator for Segment<'_> {
    fn allocate_segment(&mut self, minimum_size: u32) -> (NonNull<u8>, u32) {
        let words = core::mem::take(&mut self.words);
        assert!(
            minimum_size as usize <= words.len() && !words.is_empty(),
            "a message too long for its memory"
        );
        words.fill(0);
        (NonNull::from(&mut *words).cast(), words.len() as u32)
    }

    unsafe fn deallocate_segment(&mut self, _: NonNull<u8>, _: u32, _: u32) {
        // The message stays where it was written.
    }
}

/// A message's words as bytes.
pub fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: any bytes are valid `u8`s, and the slice covers exactly the
    // words' memory, which it borrows.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}

/// A message's words as bytes, to be written.
pub fn as_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as above, and any bytes are valid words.
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), size_of_val(words)) }
}

/// How many times over a message may be read, at most.
const READS: usize = 64;

/// How to read a message of `words` words from someone who isn't trusted.
///
/// Pointers in a message may lead to the same place, so a short message can
/// describe a huge one: a list of lists, all the same list. What is read, or
/// measured to be copied, is counted, and no more than `READS` times the
/// message's own length is.
pub fn reader_options(words: usize) -> ReaderOptions {
    let mut options = ReaderOptions::new();
    options.traversal_limit_in_words(Some(READS * words));
    options
}

/// A method of an interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Method {
    /// The interface's id in its schema.
    pub interface: u64,
    /// The method's ordinal.
    pub ordinal: u16,
}
