//! Building a component's bootstrap message: the Cap'n Proto struct a
//! program starts from, with the settings the request gives it, the index of
//! each of its imports, the hashes of the images of the programs it names, and the
//! manifests of those that drive devices, if it wants them.
//!
//! The resolver knows a program's bootstrap struct only from its manifest
//! (sizes, and which fields are which of these), not from generated
//! code, so it writes the encoding itself. A message here is one segment of
//! 64-bit words:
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

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use capnp::message::{Builder, Reader, ReaderOptions, SegmentArray, SingleSegmentAllocator};
use capnp::traits::HasStructSize;
use capnp::{any_pointer, struct_list};
use sap_interfaces::component_capnp::{NO_IMPORT, manifest};
use sap_rt::channels::MAX_CALL;

use crate::catalog::Programs;
use crate::plan::{Planned, Route};
use crate::{Refused, refused, text};

/// The bits of a pointer that say its kind, and the kinds.
const KIND: u64 = 3;
const STRUCT: u64 = 0;
const LIST: u64 = 1;

/// The element size of a list pointer whose elements are bytes, in place
/// (bits 32 to 34), and where its length goes.
const LIST_OF_BYTES: u64 = 2 << 32;
const LIST_LENGTH_SHIFT: u32 = 35;

/// The bootstrap message of `planned`: its settings, with every import field
/// set to the import's index, every image-hash field to the hash of that
/// program's image, and every field for drivers to their manifests. Its
/// imports are the routes the resolver gives it, in the manifest's order,
/// without those that are none.
pub fn build(planned: &Planned, programs: &Programs) -> Result<Vec<u8>, Refused> {
    let manifest = planned.program.manifest;
    let size = StructSize {
        data: manifest.get_data_words() as usize,
        pointers: manifest.get_pointers() as usize,
    };
    let bad = |why: &str| {
        let why = format!("{}: settings {why}", planned.name);
        refused(why)
    };
    // Before there is memory for it: a manifest can say anything. Its description wouldn't
    // fit a call on the composition.
    if size.data + size.pointers > MAX_CALL {
        return Err(refused(format!(
            "{}: too large a bootstrap struct",
            planned.name
        )));
    }

    let mut message = if planned.settings.is_empty() {
        vec![0; 1 + size.data + size.pointers]
    } else {
        grow_settings(planned.settings, &size).map_err(bad)?
    };
    message[0] = ((size.data as u64) << 32) | ((size.pointers as u64) << 48);

    set_imports(&mut message, manifest, &planned.routes, &size).map_err(bad)?;

    // Hashes, after everything else.
    let hashes = manifest
        .get_image_hashes()
        .map_err(|_| bad("with a malformed manifest"))?;
    for field in hashes {
        let name = text(field.get_program()).ok_or_else(|| bad("with a malformed manifest"))?;
        let program = programs.find(name)?;
        let hash = program
            .manifest
            .get_image_hash()
            .map_err(|_| bad("with a malformed manifest"))?;
        let pointer = field.get_pointer() as usize;
        if pointer >= size.pointers {
            return Err(bad("with a hash outside the struct"));
        }
        append_bytes(&mut message, 1 + size.data + pointer, hash);
    }

    let lists = manifest
        .get_driver_lists()
        .map_err(|_| bad("with a malformed manifest"))?;
    for pointer in lists {
        let pointer = pointer as usize;
        if pointer >= size.pointers {
            return Err(bad("with drivers outside the struct"));
        }
        let drivers = drivers(programs).map_err(|_| bad("with a malformed driver"))?;
        append_message(&mut message, 1 + size.data + pointer, &drivers);
    }

    Ok(message.iter().flat_map(|word| word.to_le_bytes()).collect())
}

/// The size of a struct: its data and pointer sections, in words.
struct StructSize {
    data: usize,
    pointers: usize,
}

/// The settings message `settings` with its struct grown to `size`, the
/// bootstrap struct's, as the program that reads it may have fields the
/// settings leave out. Or why it can't be.
///
/// Canonical settings put the struct right after its pointer and everything
/// it points to after it, in order, so the struct can grow in place: what
/// follows moves by as much as the struct grows. The root pointer is left
/// for the caller.
fn grow_settings(settings: &[u8], size: &StructSize) -> Result<Vec<u64>, &'static str> {
    let settings = to_words(settings);
    let segment = [sap_ring::as_bytes(&settings)];
    let reader = Reader::new(SegmentArray::new(&segment), ReaderOptions::new());
    if !reader.is_canonical().unwrap_or(false) {
        return Err("that aren't a canonical message");
    }

    let (data, pointers) = root_struct(&settings).ok_or("that aren't a struct")?;
    let is_empty = data.is_empty() && pointers.is_empty();
    // An empty struct's pointer may point anywhere (canonically, at itself).
    let misplaced = !is_empty && data.start != 1;
    if misplaced || data.len() > size.data || pointers.len() > size.pointers {
        return Err("of another struct");
    }

    // The root pointer's word, then the data section, padded with zeros.
    let mut message = vec![0; 1];
    message.extend_from_slice(&settings[data]);
    message.resize(1 + size.data, 0);

    // The pointer section, padded too. The data section's growth moves a
    // pointer as much as its target; the pointer section's moves only the
    // target.
    let growth = size.pointers - pointers.len();
    let moved = settings[pointers.clone()].iter();
    message.extend(moved.map(|&pointer| retarget(pointer, growth)));
    message.resize(1 + size.data + size.pointers, 0);

    // What the pointers point to.
    if !is_empty {
        message.extend_from_slice(&settings[pointers.end..]);
    }
    Ok(message)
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

/// Set each import field `manifest` declares to the import's index among those of
/// `routes` that aren't none, in the data section of `message`. Or why it can't
/// be.
fn set_imports(
    message: &mut [u64],
    manifest: manifest::Reader,
    routes: &[Route],
    size: &StructSize,
) -> Result<(), &'static str> {
    let imports = manifest
        .get_imports()
        .map_err(|_| "with a malformed manifest")?;
    let mut next = 0..;
    for (import, route) in imports.iter().zip(routes) {
        let index = match route {
            Route::None => NO_IMPORT,
            _ => next.next().expect("a number for each"),
        };
        // Two 32-bit fields to a word.
        let offset = import.get_offset() as usize;
        if offset / 2 >= size.data {
            return Err("with an import outside the struct");
        }
        let word = &mut message[1 + offset / 2];

        // Not with a mask shifted by 0 or 32: LLVM (21 and 23, at least) gets the shift by 0
        // of a constant wrong for 32-bit Arm, and the other field was lost.
        let mut fields = [*word as u32, (*word >> 32) as u32];
        fields[offset % 2] = index;
        *word = u64::from(fields[0]) | u64::from(fields[1]) << 32;
    }
    Ok(())
}

/// Add `bytes` to the end of `message` as a list, and point the pointer at
/// word `pointer` at it.
fn append_bytes(message: &mut Vec<u64>, pointer: usize, bytes: &[u8]) {
    let start = message.len();
    message.extend(to_words(bytes));

    let offset = (start - pointer - 1) as u64;
    let length = (bytes.len() as u64) << LIST_LENGTH_SHIFT;
    message[pointer] = LIST | (offset << 2) | LIST_OF_BYTES | length;
}

/// The manifests of those of `programs` that drive devices, as a message of its own whose
/// root is the list.
fn drivers(programs: &Programs) -> capnp::Result<Vec<u64>> {
    let drivers: Vec<manifest::Reader> = programs.drivers().collect();
    // The root pointer and the list's tag; and each manifest, which the list may have a
    // larger struct for.
    let mut length = 2;
    for driver in &drivers {
        let struct_size = manifest::Builder::STRUCT_SIZE.total();
        length += driver.total_size()?.word_count as usize + struct_size as usize;
    }

    let mut scratch = vec![0; length];
    let mut allocator = SingleSegmentAllocator::new(sap_ring::as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let root = message.init_root::<any_pointer::Builder>();
    let mut list: struct_list::Builder<manifest::Owned> = root.initn_as(drivers.len() as u32);
    for (index, driver) in drivers.into_iter().enumerate() {
        list.set_with_caveats(index as u32, driver)?;
    }

    // Copied, as the allocator clears its memory in the end.
    Ok(to_words(message.get_segments_for_output()[0]))
}

/// Add what `other` has to the end of `message`, and point the pointer at word `pointer` at
/// what the root pointer of `other` points to. Pointers in between name places by distances,
/// which stay the same.
fn append_message(message: &mut Vec<u64>, pointer: usize, other: &[u64]) {
    // The root pointer counts from the word after itself, which is the first one added.
    let growth = message.len() - pointer - 1;
    message[pointer] = retarget(other[0], growth);
    message.extend_from_slice(&other[1..]);
}
