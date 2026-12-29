//! Writing a program's bootstrap message, the Cap'n Proto struct that it starts from, for
//! whoever starts a program that it knows only by its manifest
//! (`interfaces/system/component.capnp`), not from generated code: the resolver
//! (`user/programs/resolver`), and the device manager for drivers (`user/programs/devices`).
//!
//! It starts as the settings that somebody gave, a message of the same struct, and whoever
//! starts the program fills in the rest (`Message`). So this writes the encoding itself. A
//! message here is one segment of 64-bit words:
//!
//! | Words              | Contents                                        |
//! |--------------------|-------------------------------------------------|
//! | 0                  | the root pointer, to the struct                 |
//! | 1 ..               | the struct's data section: numbers              |
//! | then               | the struct's pointer section                    |
//! | then               | what the pointers point to: texts, lists, ...   |
//!
//! A pointer names its target by its distance in words, counted from the
//! word after the pointer, in its bits 2 to 31; bits 0 and 1 are its kind.
//!
//! No part of it needs sap: its tests run on the host.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

#[cfg(test)]
mod tests;

use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use capnp::message::{Reader, ReaderOptions, SegmentArray};

/// The bits of a pointer that say its kind, and the kinds.
const KIND: u64 = 3;
const STRUCT: u64 = 0;
const LIST: u64 = 1;

/// The element size of a list pointer whose elements are bytes, in place
/// (bits 32 to 34), and where its length goes.
const LIST_OF_BYTES: u64 = 2 << 32;
const LIST_LENGTH_SHIFT: u32 = 35;

/// Why a message can't be written: the end of a sentence about the settings.
pub type Error = &'static str;

/// A bootstrap message that is being written.
pub struct Message {
    words: Vec<u64>,
    /// The size of its struct, in words: of numbers, and of pointers.
    data: usize,
    pointers: usize,
}

impl Message {
    /// The message with `settings`, a flat message in canonical form or nothing, for a program
    /// whose bootstrap struct has `data` words of numbers and `pointers` pointers. It may have
    /// fields that the settings leave out.
    ///
    /// Canonical settings put the struct right after its pointer and everything
    /// it points to after it, in order, so the struct can grow in place: what
    /// follows moves by as much as the struct grows.
    pub fn new(data: usize, pointers: usize, settings: &[u8]) -> Result<Self, Error> {
        let mut words = if settings.is_empty() {
            vec![0; 1 + data + pointers]
        } else {
            grown(&to_words(settings), data, pointers)?
        };
        words[0] = ((data as u64) << 32) | ((pointers as u64) << 48);
        Ok(Message {
            words,
            data,
            pointers,
        })
    }

    /// Set the `UInt32` field that is number `offset` among those in the struct's numbers.
    pub fn set_number(&mut self, offset: usize, number: u32) -> Result<(), Error> {
        // Two of them to a word.
        if offset / 2 >= self.data {
            return Err("with a number outside the struct");
        }
        let word = &mut self.words[1 + offset / 2];

        // Not with a mask shifted by 0 or 32: LLVM (21 and 23, at least) gets the shift by 0
        // of a constant wrong for 32-bit Arm, and the other field was lost.
        let mut fields = [*word as u32, (*word >> 32) as u32];
        fields[offset % 2] = number;
        *word = u64::from(fields[0]) | u64::from(fields[1]) << 32;
        Ok(())
    }

    /// Where the pointer with number `pointer` is.
    fn place(&self, pointer: usize) -> Result<usize, Error> {
        if pointer >= self.pointers {
            return Err("with a pointer outside the struct");
        }
        Ok(1 + self.data + pointer)
    }

    /// Whether the field at the pointer with number `pointer` has a value: the settings gave
    /// one, or it was set.
    pub fn has(&self, pointer: usize) -> Result<bool, Error> {
        Ok(self.words[self.place(pointer)?] != 0)
    }

    /// Set the `Data` field at the pointer with number `pointer`.
    pub fn set_data(&mut self, pointer: usize, bytes: &[u8]) -> Result<(), Error> {
        let place = self.place(pointer)?;
        let offset = (self.words.len() - place - 1) as u64;
        let length = (bytes.len() as u64) << LIST_LENGTH_SHIFT;
        self.words[place] = LIST | (offset << 2) | LIST_OF_BYTES | length;
        self.words.extend(to_words(bytes));
        Ok(())
    }

    /// Set the `Text` field at the pointer with number `pointer`.
    pub fn set_text(&mut self, pointer: usize, text: &str) -> Result<(), Error> {
        // They end with a zero byte.
        let bytes: Vec<u8> = text.bytes().chain([0]).collect();
        self.set_data(pointer, &bytes)
    }

    /// Set the field at the pointer with number `pointer` to the root of `other`, a message of
    /// one segment. Pointers in there name places by distances, which stay the same.
    pub fn set_message(&mut self, pointer: usize, other: &[u64]) -> Result<(), Error> {
        let place = self.place(pointer)?;
        let (&root, rest) = other.split_first().ok_or("with an empty message")?;
        // The root pointer counts from the word after itself, which is the first one added.
        self.words[place] = retarget(root, self.words.len() - place - 1);
        self.words.extend_from_slice(rest);
        Ok(())
    }

    /// The message, to start the program with.
    pub fn into_bytes(self) -> Vec<u8> {
        self.words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect()
    }
}

/// The message `settings` with its struct grown to `size` words of numbers and `pointers`
/// pointers, or why it can't be. The root pointer is left for the caller.
fn grown(settings: &[u64], size: usize, pointer_count: usize) -> Result<Vec<u64>, Error> {
    let segment = [as_bytes(settings)];
    let reader = Reader::new(SegmentArray::new(&segment), ReaderOptions::new());
    if !reader.is_canonical().unwrap_or(false) {
        return Err("that aren't a canonical message");
    }

    let (data, pointers) = root_struct(settings).ok_or("that aren't a struct")?;
    let is_empty = data.is_empty() && pointers.is_empty();
    // An empty struct's pointer may point anywhere (canonically, at itself).
    let misplaced = !is_empty && data.start != 1;
    if misplaced || data.len() > size || pointers.len() > pointer_count {
        return Err("of another struct");
    }

    // The root pointer's word, then the data section, padded with zeros.
    let mut message = vec![0; 1];
    message.extend_from_slice(&settings[data]);
    message.resize(1 + size, 0);

    // The pointer section, padded too. The data section's growth moves a
    // pointer as much as its target; the pointer section's moves only the
    // target.
    let growth = pointer_count - pointers.len();
    let moved = settings[pointers.clone()].iter();
    message.extend(moved.map(|&pointer| retarget(pointer, growth)));
    message.resize(1 + size + pointer_count, 0);

    // What the pointers point to.
    if !is_empty {
        message.extend_from_slice(&settings[pointers.end..]);
    }
    Ok(message)
}

/// The bytes of `words`.
fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: the same memory, as bytes, which have no invalid values.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}

/// `bytes` as little-endian words, the last one padded with zeros.
pub fn to_words(bytes: &[u8]) -> Vec<u64> {
    bytes
        .chunks(8)
        .map(|chunk| {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            u64::from_le_bytes(word)
        })
        .collect()
}

/// Where the root struct of `message` is: its data and pointer sections, as
/// word ranges. `None` if the root pointer isn't to a struct inside it.
fn root_struct(message: &[u64]) -> Option<(Range<usize>, Range<usize>)> {
    let pointer = *message.first()?;
    if pointer & KIND != STRUCT {
        return None;
    }

    let offset = ((pointer as u32 as i32) >> 2) as isize;
    let data_words = (pointer >> 32) as u16 as usize;
    let pointer_words = (pointer >> 48) as usize;

    let start = usize::try_from(1 + offset).ok()?;
    let data_end = start + data_words;
    let end = data_end + pointer_words;
    (end <= message.len()).then_some((start..data_end, data_end..end))
}

/// `pointer`, changed to name a target `by` words further from it.
fn retarget(pointer: u64, by: usize) -> u64 {
    // Null, or a capability, which names no place in the message.
    if pointer == 0 || !matches!(pointer & KIND, STRUCT | LIST) {
        return pointer;
    }

    let offset = ((pointer as u32 as i32) >> 2) + by as i32;
    let low = (offset << 2) as u32 as u64;
    (pointer & !0xffff_ffff) | low | (pointer & KIND)
}
