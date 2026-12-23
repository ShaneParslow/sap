//! Values of a type that whoever holds them doesn't know, as a store does: a
//! struct in an `AnyPointer` field, copied out of one message and into
//! another with the capabilities in it.
//!
//! A copy is in Cap'n Proto's canonical form, so the same value always has
//! the same words, however its sender laid it out: one segment without a
//! segment table, a pointer to the struct and then the struct, everything in
//! the order the pointers to it are met, and every struct without the zeros
//! at the end of its data and pointers. That form has no capabilities. Here
//! the pointer that is one is zero, and the capability is kept beside the
//! words, with where in them it goes.
//!
//! The accessors of `AnyPointer` fields are generated (`tools/bindings`):
//! `x_opaque` on readers and `set_x_opaque` on builders, which use
//! `Request::opaque`, `place` and `Gives::set_opaque`.

use capnp::{any_pointer, data};

use crate::Exception;
use crate::message::as_bytes;

/// How deep the pointers of a value may go, as in capnp-rust's readers.
const MAX_DEPTH: usize = 64;

/// The kinds of pointers, their low two bits.
const STRUCT: u64 = 0;
const LIST: u64 = 1;
const OTHER: u64 = 3;

/// The size of a list's elements, as its pointer has it: in bits for those
/// that are data, then pointers, then structs.
const DATA_BITS: [usize; 6] = [0, 1, 8, 16, 32, 64];
const POINTERS: u64 = 6;
const STRUCTS: u64 = 7;

/// A pointer to a struct with nothing in it: to just before itself, as a zero
/// offset would make it a null pointer.
const EMPTY_STRUCT: u64 = 0xffff_fffc;

/// Copy the struct that word `field` of `message` points to into `out`: how
/// many words it takes. For each capability in it, `capability` gets its index
/// in the message's table and where in `out` its pointer is, and may refuse it.
///
/// `message` isn't trusted. Pointers in it may lead to the same place, so a
/// short message can describe a huge value: one longer than `out` is refused,
/// and each word of `out` takes at most one look at the whole message.
pub(crate) fn copy(
    message: &[u64],
    field: usize,
    out: &mut [u64],
    capability: impl FnMut(u32, usize) -> Result<(), Exception>,
) -> Result<usize, Exception> {
    let root = message.get(field).copied().map_or(0, u64::from_le);
    if root == 0 || root & 3 != STRUCT {
        return Err(Exception::failed("a value that isn't a struct"));
    }

    let mut copy = Copy {
        message,
        out,
        len: 0,
        capability,
    };
    let to = copy.take(1)?;
    copy.pointer(field, to, MAX_DEPTH)?;
    Ok(copy.len)
}

/// Put the words `value` of a copy into the message that `field` is in: the
/// address they start at, for `Gives::set_opaque`, which has the field point to
/// what is in them.
pub fn place(field: any_pointer::Builder<'_>, value: &[u64]) -> usize {
    let bytes = as_bytes(value);
    let place = field.initn_as::<data::Builder<'_>>(bytes.len() as u32);
    place.copy_from_slice(bytes);
    place.as_ptr().addr()
}

/// The pointer `root`, first of a copy that starts at word `start` of a
/// message, moved to word `field` of the message.
pub(crate) fn moved_root(root: u64, start: usize, field: usize) -> u64 {
    let root = u64::from_le(root);
    if root == EMPTY_STRUCT {
        return root.to_le();
    }
    let target = (start + 1).wrapping_add_signed(offset(root));
    (pointer_to(target, field) | root & !0xffff_ffff).to_le()
}

/// The words between a pointer and what it points to.
fn offset(pointer: u64) -> isize {
    // Signed, in the upper 30 bits of the low half.
    (pointer as u32 as i32 >> 2) as isize
}

/// The low half of a struct pointer at word `from` to word `target`.
fn pointer_to(target: usize, from: usize) -> u64 {
    let offset = target.wrapping_sub(from + 1) as u32;
    u64::from(offset << 2)
}

/// A struct's size, from the upper half of a pointer to it: its data and its
/// pointers, in words.
fn struct_size(pointer: u64) -> (usize, usize) {
    let data = (pointer >> 32) as u16;
    let pointers = (pointer >> 48) as u16;
    (usize::from(data), usize::from(pointers))
}

fn struct_bits(data: usize, pointers: usize) -> u64 {
    (data as u64) << 32 | (pointers as u64) << 48
}

fn malformed() -> Exception {
    Exception::failed("a malformed value")
}

/// A copy being made.
struct Copy<'a, F> {
    message: &'a [u64],
    out: &'a mut [u64],
    /// The words of `out` in use.
    len: usize,
    capability: F,
}

impl<F: FnMut(u32, usize) -> Result<(), Exception>> Copy<'_, F> {
    /// The next `words` words of `out`.
    fn take(&mut self, words: usize) -> Result<usize, Exception> {
        let start = self.len;
        let end = start
            .checked_add(words)
            .filter(|&end| end <= self.out.len());
        self.len = end.ok_or_else(|| Exception::failed("too long a value"))?;
        Ok(start)
    }

    /// The `words` words of the message from `start`.
    fn read(&self, start: usize, words: usize) -> Result<&[u64], Exception> {
        let end = start.checked_add(words).ok_or_else(malformed)?;
        self.message.get(start..end).ok_or_else(malformed)
    }

    /// Copy the pointer at word `from` of the message, which exists, to word
    /// `to` of the copy, and what it points to to the copy's end.
    fn pointer(&mut self, from: usize, to: usize, depth: usize) -> Result<(), Exception> {
        let pointer = u64::from_le(self.message[from]);
        if pointer == 0 {
            self.out[to] = 0;
            return Ok(());
        }
        if pointer as u32 == OTHER as u32 {
            self.out[to] = 0;
            return (self.capability)((pointer >> 32) as u32, to);
        }

        let depth = depth.checked_sub(1).ok_or_else(malformed)?;
        let target = (from + 1)
            .checked_add_signed(offset(pointer))
            .ok_or_else(malformed)?;
        let copied = match pointer & 3 {
            STRUCT => self.structure(pointer, target, to, depth)?,
            LIST => self.list(pointer, target, to, depth)?,
            // A pointer to another segment, or a kind there isn't yet.
            _ => return Err(malformed()),
        };
        self.out[to] = copied.to_le();
        Ok(())
    }

    /// Copy the struct at word `from` that `pointer` describes: the pointer to
    /// the copy, for word `to`.
    fn structure(
        &mut self,
        pointer: u64,
        from: usize,
        to: usize,
        depth: usize,
    ) -> Result<u64, Exception> {
        let size = struct_size(pointer);
        let (data, pointers) = self.used(from, size)?;
        if data + pointers == 0 {
            return Ok(EMPTY_STRUCT);
        }

        let at = self.take(data + pointers)?;
        self.fields(from, size, at, (data, pointers), depth)?;
        Ok(pointer_to(at, to) | struct_bits(data, pointers))
    }

    /// How much of the struct of `size` at word `from` is used: without the
    /// zeros at the end of its data, and of its pointers.
    fn used(&self, from: usize, size: (usize, usize)) -> Result<(usize, usize), Exception> {
        let words = self.read(from, size.0 + size.1)?;
        let (data, pointers) = words.split_at(size.0);
        let used = |words: &[u64]| words.iter().rposition(|&w| w != 0).map_or(0, |i| i + 1);
        Ok((used(data), used(pointers)))
    }

    /// Copy the struct of `size` at word `from` to word `at` of the copy, where
    /// it takes `used`. Both are there.
    fn fields(
        &mut self,
        from: usize,
        size: (usize, usize),
        at: usize,
        used: (usize, usize),
        depth: usize,
    ) -> Result<(), Exception> {
        let data = &self.message[from..from + used.0];
        self.out[at..at + used.0].copy_from_slice(data);
        for i in 0..used.1 {
            self.pointer(from + size.0 + i, at + used.0 + i, depth)?;
        }
        Ok(())
    }

    /// Copy the list at word `from` that `pointer` describes: the pointer to
    /// the copy, for word `to`.
    fn list(
        &mut self,
        pointer: u64,
        from: usize,
        to: usize,
        depth: usize,
    ) -> Result<u64, Exception> {
        let kind = pointer >> 32 & 7;
        let count = (pointer >> 35) as usize;
        let (at, count) = match kind {
            STRUCTS => self.structs(from, count, depth)?,
            POINTERS => (self.pointers(from, count, depth)?, count),
            _ => (self.data(from, DATA_BITS[kind as usize] * count)?, count),
        };
        Ok(LIST | pointer_to(at, to) | kind << 32 | (count as u64) << 35)
    }

    /// Copy `bits` bits of data from word `from`: where to.
    fn data(&mut self, from: usize, bits: usize) -> Result<usize, Exception> {
        let words = bits.div_ceil(64);
        self.read(from, words)?;
        let at = self.take(words)?;
        self.out[at..at + words].copy_from_slice(&self.message[from..from + words]);

        // What is after the last element isn't part of the list.
        let last = bits % 64;
        if last != 0 {
            let word = &mut self.out[at + words - 1];
            *word = (u64::from_le(*word) & ((1 << last) - 1)).to_le();
        }
        Ok(at)
    }

    /// Copy `count` pointers from word `from`: where to.
    fn pointers(&mut self, from: usize, count: usize, depth: usize) -> Result<usize, Exception> {
        self.read(from, count)?;
        let at = self.take(count)?;
        for i in 0..count {
            self.pointer(from + i, at + i, depth)?;
        }
        Ok(at)
    }

    /// Copy the list of structs of `words` words from word `from`, where its tag
    /// is, a struct pointer with their number in place of the offset: where
    /// to, and its words there. All of them get the size of what any uses.
    fn structs(
        &mut self,
        from: usize,
        words: usize,
        depth: usize,
    ) -> Result<(usize, usize), Exception> {
        let tag = u64::from_le(self.read(from, 1)?[0]);
        let count = (tag as u32 >> 2) as usize;
        let size = struct_size(tag);
        let step = size.0 + size.1;
        if tag & 3 != STRUCT || step * count > words {
            return Err(malformed());
        }
        let first = from + 1;
        self.read(first, words)?;

        // Structs with nothing in them take no words, however many there are.
        let mut used = (0, 0);
        for i in 0..if step == 0 { 0 } else { count } {
            let (data, pointers) = self.used(first + i * step, size)?;
            used = (used.0.max(data), used.1.max(pointers));
        }
        let used_step = used.0 + used.1;
        let used_words = used_step * count;

        let at = self.take(1 + used_words)?;
        self.out[at] = ((count as u64) << 2 | struct_bits(used.0, used.1)).to_le();
        for i in 0..if used_step == 0 { 0 } else { count } {
            let to = at + 1 + i * used_step;
            self.fields(first + i * step, size, to, used, depth)?;
        }
        Ok((at, used_words))
    }
}
