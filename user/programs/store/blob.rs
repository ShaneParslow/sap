//! Blobs: bytes that are made in parts, and then never change (`Blob` in
//! `interfaces/system/blob.capnp`).
//!
//! One that isn't finished is only in memory, and is gone with the store: nothing can
//! link to it. All of its size is counted on its account from the start, so it won't fail
//! for that in the middle.
//!
//! Its numbers are the blob's own and, right after it, one for each of its pieces, which
//! are records of their own on a disk (`records`).

use alloc::boxed::Box;
use alloc::vec::Vec;

use sap_interfaces::store_capnp::BLOB_COST;
use sap_ring::{as_bytes, as_bytes_mut};

use crate::graph::{Error, Graph};
use crate::object::{BLOB, TEMPORARY, is_temporary};
use crate::value::Hash;

/// The bytes of a piece, but for the last one: as many as one of a volume's records has
/// room for, about, rounded down to a power of two.
pub const PIECE: usize = 32 * 1024;

pub struct Blob {
    pub account: u64,
    /// How many bytes it has, or is to have.
    pub size: u64,
    /// Once it is finished.
    pub hash: Hash,
    /// All of `PIECE` bytes but the last one, which ends with the word that the last byte
    /// is in.
    pub pieces: Vec<Box<[u64]>>,
    /// While it is written.
    writing: Option<Writing>,
    /// As a ref's.
    pub is_reached: bool,
}

struct Writing {
    /// How many bytes there are, and their hash so far.
    written: u64,
    hasher: Box<blake3::Hasher>,
}

impl Blob {
    /// One that is finished, without its pieces yet.
    pub fn finished(account: u64, size: u64, hash: Hash) -> Self {
        Blob {
            account,
            size,
            hash,
            pieces: Vec::new(),
            writing: None,
            is_reached: false,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.writing.is_none()
    }

    /// What it costs its account.
    pub fn cost(&self) -> u64 {
        cost(self.size).expect("store: a blob that was paid for")
    }

    /// The words of piece `index`.
    pub fn piece_words(&self, index: usize) -> usize {
        let before = index as u64 * PIECE as u64;
        let bytes = self.size.saturating_sub(before).min(PIECE as u64);
        bytes.div_ceil(8) as usize
    }

    /// The bytes from `offset` on: `length` at most, and only from one piece.
    pub fn read(&self, offset: u64, length: usize) -> &[u8] {
        let left = self.size.saturating_sub(offset);
        if left == 0 {
            return &[];
        }
        let piece = as_bytes(&self.pieces[(offset / PIECE as u64) as usize]);
        let start = (offset % PIECE as u64) as usize;
        let length = length
            .min(PIECE - start)
            .min(left.min(PIECE as u64) as usize);
        &piece[start..start + length]
    }

    /// Room for the next `length` bytes, which aren't more than are missing.
    fn make_room(&mut self, written: u64, length: usize) -> Result<(), Error> {
        while ((self.pieces.len() * PIECE) as u64) < written + length as u64 {
            let words = self.piece_words(self.pieces.len());
            let mut piece = Vec::new();
            let has_memory =
                piece.try_reserve_exact(words).is_ok() && self.pieces.try_reserve(1).is_ok();
            if !has_memory {
                return Err(Error::OutOfMemory);
            }
            piece.resize(words, 0);
            self.pieces.push(piece.into_boxed_slice());
        }
        Ok(())
    }
}

/// How many pieces a blob of `size` bytes has.
pub fn count_pieces(size: u64) -> u64 {
    size.div_ceil(PIECE as u64)
}

/// What a blob of `size` bytes costs: whole blocks of a disk, and something for itself.
/// None if that is more than any account has.
pub fn cost(size: u64) -> Option<u64> {
    const BLOCK: u64 = 4096;
    size.checked_next_multiple_of(BLOCK)?.checked_add(BLOB_COST)
}

impl Graph {
    /// A new blob of `account`'s, temporary if that is, to write `size` bytes into.
    pub fn create_blob(&mut self, account: u64, size: u64) -> Result<u64, Error> {
        let cost = cost(size).ok_or(Error::OverLimit)?;
        self.charge(account, cost)?;
        // One for itself, then its pieces': there are only so many until the next save.
        let count = 1 + count_pieces(size);
        if let Err(error) = self.check_numbers(count) {
            self.discharge(account, cost);
            return Err(error);
        }

        let number = self.numbers(count, BLOB | (account & TEMPORARY));
        let blob = Blob {
            writing: Some(Writing {
                written: 0,
                hasher: Box::new(blake3::Hasher::new()),
            }),
            ..Blob::finished(account, size, Hash::default())
        };
        self.put_blob(number, blob);
        Ok(number)
    }

    /// Have the blob `number`, whose account is there.
    pub fn put_blob(&mut self, number: u64, blob: Blob) {
        self.account_mut(blob.account).blobs.insert(number);
        self.blobs.insert(number, blob);
    }

    /// Add `data` to the end of the blob `number`, which isn't finished.
    pub fn write_blob(&mut self, number: u64, data: &[u8]) -> Result<(), Error> {
        let blob = self.blobs.get_mut(&number).ok_or(Error::Gone)?;
        let written = blob.writing.as_ref().ok_or(Error::Finished)?.written;
        if data.len() as u64 > blob.size - written {
            return Err(Error::TooMuch);
        }
        blob.make_room(written, data.len())?;

        let mut at = written as usize;
        let mut rest = data;
        while !rest.is_empty() {
            let piece = as_bytes_mut(&mut blob.pieces[at / PIECE]);
            let start = at % PIECE;
            let (now, later) = rest.split_at(rest.len().min(PIECE - start));
            piece[start..start + now.len()].copy_from_slice(now);
            at += now.len();
            rest = later;
        }

        let writing = blob.writing.as_mut().ok_or(Error::Finished)?;
        writing.hasher.update(data);
        writing.written = at as u64;
        Ok(())
    }

    /// The blob `number` has all its bytes, and is what it is from now on: its hash.
    /// Again, it is only that.
    pub fn finish_blob(&mut self, number: u64) -> Result<Hash, Error> {
        let blob = self.blobs.get_mut(&number).ok_or(Error::Gone)?;
        let Some(writing) = &blob.writing else {
            return Ok(blob.hash);
        };
        if writing.written != blob.size {
            return Err(Error::Unfinished);
        }
        blob.hash = *writing.hasher.finalize().as_bytes();
        blob.writing = None;
        let hash = blob.hash;
        self.note_blob(number);
        Ok(hash)
    }

    /// The blob `number`, once it is finished.
    pub fn blob(&self, number: u64) -> Result<&Blob, Error> {
        let blob = self.blobs.get(&number);
        blob.filter(|blob| blob.is_finished()).ok_or(Error::Gone)
    }

    /// Free the blob `number`, if it is there, which its account doesn't have any more:
    /// what it cost.
    pub fn remove_blob(&mut self, number: u64) -> u64 {
        self.note_blob(number);
        self.blobs.remove(&number).map_or(0, |blob| blob.cost())
    }

    /// Note that the blob `number` was finished or is about to be freed, with its pieces.
    fn note_blob(&mut self, number: u64) {
        let blob = self.blobs.get(&number);
        let is_saved = blob.is_some_and(Blob::is_finished) && !is_temporary(number);
        let pieces = blob.map_or(0, |blob| blob.pieces.len() as u64);
        if is_saved {
            for record in number..=number + pieces {
                self.note_change(record);
            }
        }
    }
}
