//! Cap'n Proto messages in a stream of bytes. Each begins with a table: how many
//! segments it has, less one, and then each one's length in words, in 32 bits each,
//! with 32 more to make whole words of them. The segments follow.

use alloc::vec::Vec;

use sap_message::{as_bytes, as_bytes_mut};

use crate::Error;

const WORD: usize = size_of::<u64>();

/// The bytes received that aren't a whole message yet.
pub struct Input {
    /// The first `length` bytes of these.
    words: Vec<u64>,
    length: usize,
    /// How many words a message may have, with its table.
    longest: usize,
}

/// A whole message.
pub struct Message {
    /// The table, and then the segments.
    words: Vec<u64>,
    /// How many words each segment has.
    lengths: Vec<usize>,
}

impl Message {
    pub fn segments(&self) -> Vec<&[u64]> {
        let mut rest = &self.words[table_words(self.lengths.len())..];
        let lengths = self.lengths.iter();
        let segments = lengths.map(|&length| {
            let (segment, after) = rest.split_at(length);
            rest = after;
            segment
        });
        segments.collect()
    }
}

/// How many words the table of a message with `segments` segments has.
fn table_words(segments: usize) -> usize {
    segments / 2 + 1
}

impl Input {
    /// Nothing yet, of messages with up to `longest` words.
    pub fn new(longest: usize) -> Self {
        Input {
            words: Vec::new(),
            length: 0,
            longest,
        }
    }

    /// Add `bytes` to what is there.
    pub fn add(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let end = self.length + bytes.len();
        let words = end.div_ceil(WORD);
        let more = words.saturating_sub(self.words.len());
        let reserved = self.words.try_reserve(more);
        reserved.map_err(|_| Error::OutOfMemory)?;
        self.words.resize(words, 0);

        as_bytes_mut(&mut self.words)[self.length..end].copy_from_slice(bytes);
        self.length = end;
        Ok(())
    }

    /// The first message, if all of it is there.
    pub fn next(&mut self) -> Result<Option<Message>, Error> {
        let Some(lengths) = self.lengths()? else {
            return Ok(None);
        };
        let words = table_words(lengths.len()) + lengths.iter().sum::<usize>();
        if self.length < words * WORD {
            return Ok(None);
        }

        let rest = self.words.split_off(words);
        self.length -= words * WORD;
        Ok(Some(Message {
            words: core::mem::replace(&mut self.words, rest),
            lengths,
        }))
    }

    /// The lengths of the first message's segments, once its table is there.
    fn lengths(&self) -> Result<Option<Vec<usize>>, Error> {
        let bytes = &as_bytes(&self.words)[..self.length];
        let (numbers, _) = bytes.as_chunks();
        let mut numbers = numbers.iter().map(|&number| u32::from_le_bytes(number));
        let Some(last) = numbers.next() else {
            return Ok(None);
        };

        // The other machine says any number, and here a `usize` may be no larger.
        let segments = (last as usize).checked_add(1).ok_or(Error::TooLong)?;
        let table = table_words(segments);
        if table > self.longest {
            return Err(Error::TooLong);
        }
        if bytes.len() < table * WORD {
            return Ok(None);
        }
        let lengths: Vec<usize> = numbers.take(segments).map(|n| n as usize).collect();
        let words = lengths.iter().copied().fold(table, usize::saturating_add);
        if words > self.longest {
            return Err(Error::TooLong);
        }
        Ok(Some(lengths))
    }
}

/// Append the message with the one segment `words` to `output`.
pub fn append(output: &mut Vec<u8>, words: &[u64]) {
    output.extend(0u32.to_le_bytes());
    output.extend((words.len() as u32).to_le_bytes());
    output.extend(as_bytes(words));
}
