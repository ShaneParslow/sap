//! Values of a type that whoever holds them doesn't know, as a store does, or a bridge
//! between two machines: a struct in an `AnyPointer` field, copied out of one message
//! and into another with the capabilities in it.
//!
//! A copy is in Cap'n Proto's canonical form, so the same value always has
//! the same words, however its sender laid it out: one segment without a
//! segment table, a pointer to the struct and then the struct, everything in
//! the order the pointers to it are met, and every struct without the zeros
//! at the end of its data and pointers. That form has no capabilities. Here
//! the pointer that is one is zero, and the capability is kept beside the
//! words, with where in them it goes.
//!
//! `copy` takes a value out of a message, and `place` and `moved_root` put one in.
//! Within sap that is done by what is generated for `AnyPointer` fields
//! (`tools/bindings`), over `sap_rpc::Request::opaque` and `Gives::set_opaque`.

#[cfg(test)]
mod tests;

use capnp::traits::IntoInternalStructReader;
use capnp::{any_pointer, data};

/// How deep the pointers of a value may go, as in capnp-rust's readers.
const MAX_DEPTH: usize = 64;

/// The kinds of pointers, their low two bits. A far one leads to a pointer in another
/// segment.
const STRUCT: u64 = 0;
const LIST: u64 = 1;
const FAR: u64 = 2;

/// The low half of a pointer that is a capability; the high half is its index in the
/// message's table.
pub const CAPABILITY: u64 = 3;

/// The size of a list's elements, as its pointer has it: in bits for those
/// that are data, then pointers, then structs.
const DATA_BITS: [usize; 6] = [0, 1, 8, 16, 32, 64];
const POINTERS: u64 = 6;
const STRUCTS: u64 = 7;

/// A pointer to a struct with nothing in it: to just before itself, as a zero
/// offset would make it a null pointer.
pub const EMPTY_STRUCT: u64 = 0xffff_fffc;

/// Why a value couldn't be copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// It is no struct, or left out.
    NotStruct,
    /// It takes more words than there is room for.
    TooLong,
    /// Its pointers lead out of the message, or too deep.
    Malformed,
}

impl Error {
    pub fn reason(self) -> &'static str {
        match self {
            Error::NotStruct => "a value that isn't a struct",
            Error::TooLong => "too long a value",
            Error::Malformed => "a malformed value",
        }
    }
}

/// A word of a message: which segment it is in, and its place there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub segment: usize,
    pub word: usize,
}

impl Place {
    /// `words` further on in the same segment.
    fn after(self, words: usize) -> Self {
        Place {
            word: self.word + words,
            ..self
        }
    }
}

/// The words of `of`'s pointer section, one per pointer field, as bytes.
pub fn pointers<'a>(of: impl IntoInternalStructReader<'a>) -> &'a [u8] {
    capnp::raw::get_list_bytes(capnp::raw::get_struct_pointer_section(of))
}

/// Where in the message with `segments` pointer field `field` of `of` is, a struct in
/// it. None if the struct is of an older version without that field.
pub fn place_of<'a>(
    segments: &[&[u64]],
    of: impl IntoInternalStructReader<'a>,
    field: usize,
) -> Option<Place> {
    let address = pointers(of).get(field * size_of::<u64>()..)?.first()?;
    let address = core::ptr::from_ref(address).addr();
    let mut places = segments.iter().enumerate();
    places.find_map(|(segment, words)| {
        let word = address.checked_sub(words.as_ptr().addr())? / size_of::<u64>();
        (word < words.len()).then_some(Place { segment, word })
    })
}

/// The pointer that is a capability, the one at `index` in its message's table.
pub fn capability(index: u32) -> u64 {
    (CAPABILITY | u64::from(index) << 32).to_le()
}

/// The word of the copy `value` that is pointer field `field` of the struct that its
/// word `at` points to. None if that is no struct, or has no such field.
pub fn field_of(value: &[u64], at: usize, field: usize) -> Option<usize> {
    let pointer = u64::from_le(*value.get(at)?);
    if pointer == 0 || pointer & 3 != STRUCT {
        return None;
    }
    let (data, pointers) = struct_size(pointer);
    let start = (at + 1).checked_add_signed(offset(pointer))?;
    let word = start + data + field;
    (field < pointers && word < value.len()).then_some(word)
}

/// Copy the struct that the word at `field` of the message with `segments` points to
/// into `out`: how many words it takes. For each capability in it, `capability` gets
/// its index in the message's table and where in `out` its pointer is, and may refuse
/// it.
///
/// The message isn't trusted. Pointers in it may lead to the same place, so a
/// short message can describe a huge value: one longer than `out` is refused,
/// and each word of `out` takes at most one look at the whole message.
pub fn copy<E: From<Error>>(
    segments: &[&[u64]],
    field: Place,
    out: &mut [u64],
    capability: impl FnMut(u32, usize) -> Result<(), E>,
) -> Result<usize, E> {
    let mut copy = Copy {
        segments,
        out,
        len: 0,
        capability,
    };
    let is_struct = match copy.read(field, 1)?[0] {
        0 => false,
        _ => copy.target(field)?.0 & 3 == STRUCT,
    };
    if !is_struct {
        return Err(Error::NotStruct.into());
    }

    let to = copy.take(1)?;
    copy.pointer(field, to, MAX_DEPTH)?;
    Ok(copy.len)
}

/// Put the words `value` of a copy into the message that `field` is in: the
/// address they start at. The field is then to be set to `moved_root`, and those of its
/// capabilities to theirs.
pub fn place(field: any_pointer::Builder<'_>, value: &[u64]) -> usize {
    let place = field.initn_as::<data::Builder<'_>>(size_of_val(value) as u32);
    let (words, _) = place.as_chunks_mut();
    for (word, value) in words.iter_mut().zip(value) {
        *word = value.to_ne_bytes();
    }
    place.as_ptr().addr()
}

/// The pointer `root`, first of a copy that starts at word `start` of a
/// message, moved to word `field` of the message.
pub fn moved_root(root: u64, start: usize, field: usize) -> u64 {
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

/// A copy being made.
struct Copy<'a, F> {
    segments: &'a [&'a [u64]],
    out: &'a mut [u64],
    /// The words of `out` in use.
    len: usize,
    capability: F,
}

impl<E: From<Error>, F: FnMut(u32, usize) -> Result<(), E>> Copy<'_, F> {
    /// The next `words` words of `out`.
    fn take(&mut self, words: usize) -> Result<usize, Error> {
        let start = self.len;
        let end = start
            .checked_add(words)
            .filter(|&end| end <= self.out.len());
        self.len = end.ok_or(Error::TooLong)?;
        Ok(start)
    }

    /// The `words` words of the message from `start`.
    fn read(&self, start: Place, words: usize) -> Result<&[u64], Error> {
        let segment = self.segments.get(start.segment).ok_or(Error::Malformed)?;
        let end = start.word.checked_add(words).ok_or(Error::Malformed)?;
        segment.get(start.word..end).ok_or(Error::Malformed)
    }

    /// The pointer at `from`, which exists and isn't zero, and what it points to. Of a
    /// far pointer, the pointer it leads to.
    fn target(&self, from: Place) -> Result<(u64, Place), Error> {
        let pointer = u64::from_le(self.read(from, 1)?[0]);
        if pointer & 3 != FAR {
            return Ok((pointer, near(pointer, from)?));
        }

        // Bit 2 says that the pointer didn't fit where what it is to lies either: there
        // is another far one to that, and then a pointer with only what it is.
        let pad = far(pointer);
        if pointer & 4 == 0 {
            let pointer = u64::from_le(self.read(pad, 1)?[0]);
            if pointer & 3 == FAR {
                return Err(Error::Malformed);
            }
            return Ok((pointer, near(pointer, pad)?));
        }
        let pads = self.read(pad, 2)?;
        let (to, tag) = (u64::from_le(pads[0]), u64::from_le(pads[1]));
        if to & 7 != FAR || tag & 3 == FAR {
            return Err(Error::Malformed);
        }
        Ok((tag, far(to)))
    }

    /// Copy the pointer at `from`, which exists, to word `to` of the copy, and what it
    /// points to to the copy's end.
    fn pointer(&mut self, from: Place, to: usize, depth: usize) -> Result<(), E> {
        if self.read(from, 1)?[0] == 0 {
            self.out[to] = 0;
            return Ok(());
        }
        let (pointer, target) = self.target(from)?;
        if pointer as u32 == CAPABILITY as u32 {
            self.out[to] = 0;
            return (self.capability)((pointer >> 32) as u32, to);
        }

        let depth = depth.checked_sub(1).ok_or(Error::Malformed)?;
        let copied = match pointer & 3 {
            STRUCT => self.structure(pointer, target, to, depth)?,
            LIST => self.list(pointer, target, to, depth)?,
            // A kind there isn't yet.
            _ => return Err(Error::Malformed.into()),
        };
        self.out[to] = copied.to_le();
        Ok(())
    }

    /// Copy the struct at `from` that `pointer` describes: the pointer to
    /// the copy, for word `to`.
    fn structure(&mut self, pointer: u64, from: Place, to: usize, depth: usize) -> Result<u64, E> {
        let size = struct_size(pointer);
        let (data, pointers) = self.used(from, size)?;
        if data + pointers == 0 {
            return Ok(EMPTY_STRUCT);
        }

        let at = self.take(data + pointers)?;
        self.fields(from, size, at, (data, pointers), depth)?;
        Ok(pointer_to(at, to) | struct_bits(data, pointers))
    }

    /// How much of the struct of `size` at `from` is used: without the
    /// zeros at the end of its data, and of its pointers.
    fn used(&self, from: Place, size: (usize, usize)) -> Result<(usize, usize), Error> {
        let words = self.read(from, size.0 + size.1)?;
        let (data, pointers) = words.split_at(size.0);
        let used = |words: &[u64]| words.iter().rposition(|&w| w != 0).map_or(0, |i| i + 1);
        Ok((used(data), used(pointers)))
    }

    /// Copy the struct of `size` at `from` to word `at` of the copy, where
    /// it takes `used`. Both are there.
    fn fields(
        &mut self,
        from: Place,
        size: (usize, usize),
        at: usize,
        used: (usize, usize),
        depth: usize,
    ) -> Result<(), E> {
        self.words(from, at, used.0)?;
        for i in 0..used.1 {
            self.pointer(from.after(size.0 + i), at + used.0 + i, depth)?;
        }
        Ok(())
    }

    /// Copy `words` words of data from `from` to word `at` of the copy, which is there.
    fn words(&mut self, from: Place, at: usize, words: usize) -> Result<(), Error> {
        // Not `read`, which would borrow the copy too.
        let segment = self.segments.get(from.segment).ok_or(Error::Malformed)?;
        let data = segment.get(from.word..from.word + words);
        self.out[at..at + words].copy_from_slice(data.ok_or(Error::Malformed)?);
        Ok(())
    }

    /// Copy the list at `from` that `pointer` describes: the pointer to
    /// the copy, for word `to`.
    fn list(&mut self, pointer: u64, from: Place, to: usize, depth: usize) -> Result<u64, E> {
        let kind = pointer >> 32 & 7;
        let count = (pointer >> 35) as usize;
        let (at, count) = match kind {
            STRUCTS => self.structs(from, count, depth)?,
            POINTERS => (self.pointers(from, count, depth)?, count),
            _ => (self.data(from, DATA_BITS[kind as usize] * count)?, count),
        };
        Ok(LIST | pointer_to(at, to) | kind << 32 | (count as u64) << 35)
    }

    /// Copy `bits` bits of data from `from`: where to.
    fn data(&mut self, from: Place, bits: usize) -> Result<usize, Error> {
        let words = bits.div_ceil(64);
        self.read(from, words)?;
        let at = self.take(words)?;
        self.words(from, at, words)?;

        // What is after the last element isn't part of the list.
        let last = bits % 64;
        if last != 0 {
            let word = &mut self.out[at + words - 1];
            *word = (u64::from_le(*word) & ((1 << last) - 1)).to_le();
        }
        Ok(at)
    }

    /// Copy `count` pointers from `from`: where to.
    fn pointers(&mut self, from: Place, count: usize, depth: usize) -> Result<usize, E> {
        self.read(from, count)?;
        let at = self.take(count)?;
        for i in 0..count {
            self.pointer(from.after(i), at + i, depth)?;
        }
        Ok(at)
    }

    /// Copy the list of structs of `words` words from `from`, where its tag
    /// is, a struct pointer with their number in place of the offset: where
    /// to, and its words there. All of them get the size of what any uses.
    fn structs(&mut self, from: Place, words: usize, depth: usize) -> Result<(usize, usize), E> {
        let tag = u64::from_le(self.read(from, 1)?[0]);
        let count = (tag as u32 >> 2) as usize;
        let size = struct_size(tag);
        let step = size.0 + size.1;
        if tag & 3 != STRUCT || step * count > words {
            return Err(Error::Malformed.into());
        }
        let first = from.after(1);
        self.read(first, words)?;

        // Structs with nothing in them take no words, however many there are.
        let mut used = (0, 0);
        for i in 0..if step == 0 { 0 } else { count } {
            let (data, pointers) = self.used(first.after(i * step), size)?;
            used = (used.0.max(data), used.1.max(pointers));
        }
        let used_step = used.0 + used.1;
        let used_words = used_step * count;

        let at = self.take(1 + used_words)?;
        self.out[at] = ((count as u64) << 2 | struct_bits(used.0, used.1)).to_le();
        for i in 0..if used_step == 0 { 0 } else { count } {
            let to = at + 1 + i * used_step;
            self.fields(first.after(i * step), size, to, used, depth)?;
        }
        Ok((at, used_words))
    }
}

/// What the near pointer `pointer` at `from` points to.
fn near(pointer: u64, from: Place) -> Result<Place, Error> {
    let word = (from.word + 1).checked_add_signed(offset(pointer));
    Ok(Place {
        word: word.ok_or(Error::Malformed)?,
        ..from
    })
}

/// Where the far pointer `pointer` leads.
fn far(pointer: u64) -> Place {
    Place {
        segment: (pointer >> 32) as usize,
        word: (pointer as u32 >> 3) as usize,
    }
}
