//! Volumes: a set of numbered records, kept on a disk so that it survives a loss
//! of power at any moment. The store (`user/programs/store`) keeps its refs and
//! accounts in one; this library knows nothing of what is in a record.
//!
//! The records are the leaves of a tree of blocks (`format`), in the order of
//! their numbers. Whatever points to a block has the block's hash too, up to the
//! root, which one of two *superblocks* at fixed places points to. So the
//! superblock's hash is that of everything in the volume, and a block that isn't
//! what was written is noticed when it is read.
//!
//! Nothing in use is written over. A *commit* (`Volume::commit`) writes the blocks
//! that changed, and those above them, to free places; once they are on the disk
//! for good, it writes the older of the superblocks. The volume is what the newer
//! superblock leads to, so it goes from one commit to the next in one step: if
//! power fails, it is as of the last commit, and there is nothing to repair.
//!
//! The places that the last two commits use are both left alone, so the older
//! superblock leads to a whole volume as well.
//!
//! Which places are free isn't on the disk: it follows from the tree, which is
//! read when the volume is opened.
//!
//! TODO: keep only part of this in memory, and update what is in use, not count
//! it again at each commit, once volumes are larger than memory.
//!
//! Its tests run on the host, on a disk that loses power at each of its writes:
//! `cargo test -p sap-volume --target x86_64-unknown-linux-gnu`.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::collections::TryReserveError;

mod format;
mod space;
#[cfg(test)]
mod tests;
mod volume;

pub use format::{BLOCK_WORDS, Block, EXTRA_WORDS, MAX_HEAD};
pub use volume::{Changes, Volume, is_blank};

#[cfg(target_endian = "big")]
compile_error!("sap-volume writes numbers as they are in memory, which has to be little-endian");

/// The disk failed, or can't be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskError;

/// Where a volume is: blocks of `BLOCK_WORDS` words, by number.
pub trait Disk {
    /// How many blocks it has.
    fn count(&self) -> u64;

    fn read(&mut self, place: u64, block: &mut Block) -> Result<(), DiskError>;

    /// Write a block. It may be on the disk for good only after the next `flush`,
    /// and until then, blocks can get there in any order, or partly.
    fn write(&mut self, place: u64, block: &Block) -> Result<(), DiskError>;

    /// Return once everything written so far is there for good.
    fn flush(&mut self) -> Result<(), DiskError>;
}

/// The records, as they are to be on the disk: each a number, a short *head*, and
/// a *body*, of at most 100 KiB. Numbers are below `u64::MAX`.
pub trait Records {
    /// The first record numbered `from` or higher: its number and its body. Its
    /// head, of at most `MAX_HEAD` words, is added to `head`.
    fn next(&self, from: u64, head: &mut alloc::vec::Vec<u64>) -> Option<(u64, &[u64])>;
}

/// Why a volume can't be opened, or a commit made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Disk,
    /// There is no volume on the disk.
    NoVolume,
    /// One of a later version of the format, or larger than the disk.
    Unsupported,
    /// Something in it isn't what was written.
    Damaged,
    /// There is no room for the commit.
    Full,
    /// The program has too little memory for it.
    OutOfMemory,
}

impl From<TryReserveError> for Error {
    fn from(_: TryReserveError) -> Self {
        Error::OutOfMemory
    }
}

impl From<DiskError> for Error {
    fn from(DiskError: DiskError) -> Self {
        Error::Disk
    }
}
