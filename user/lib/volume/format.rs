//! What the blocks of a volume look like. All numbers are 64-bit words,
//! little-endian.
//!
//! ```text
//! superblock (places 0 and 1), of 64 words, the rest of the block zero:
//!   magic, version, the volume's identity (2), its size in blocks, the number
//!   of the commit, the level of the root, the pointer to it (5; place 0 if there
//!   are no records), the user's own words (8), zeros, the hash of the 60 words
//!   before it (4)
//!
//! pointer: a place, the hash of the block there (4)
//!
//! node: its level | the number of its entries << 32, then the entries
//!   level 0, a leaf: records, each
//!     number, words of the head | words of the body << 16, the head, then
//!     the body, or, if it is long, the pointers to the blocks it is in
//!   level n: the first number in a node of level n - 1, the pointer to that node
//! ```

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::Error;

/// The words of a block, of 4 KiB.
pub const BLOCK_WORDS: usize = 512;

pub type Block = [u64; BLOCK_WORDS];
pub type Hash = [u64; 4];

/// How many words of a superblock are the volume's user's.
pub const EXTRA_WORDS: usize = 8;

/// The longest head of a record.
pub const MAX_HEAD: usize = 128;

/// "sapvolum".
const MAGIC: u64 = u64::from_le_bytes(*b"sapvolum");
const VERSION: u64 = 1;

/// Where the superblocks are.
pub const SUPERBLOCKS: u64 = 2;

/// The words of a superblock that its hash is of; it follows them. All of it is
/// in the block's first 512 bytes, which most disks write whole or not at all.
const SUPERBLOCK_WORDS: usize = 60;

/// The words of a pointer.
const POINTER_WORDS: usize = 5;

/// The words of a record before its head, and of an entry of a node above
/// the leaves.
const RECORD_WORDS: usize = 2;
const ENTRY_WORDS: usize = 1 + POINTER_WORDS;

/// How many nodes one above them leads to.
pub const FAN_OUT: usize = (BLOCK_WORDS - 1) / ENTRY_WORDS;

/// The most words a record takes in a leaf, so that at least two fit. A body
/// that would make it longer is in blocks of its own.
const MAX_RECORD: usize = (BLOCK_WORDS - 1) / 2;

/// The longest body, in blocks: as many as a leaf has room for pointers to.
const MAX_BODY_BLOCKS: usize = (MAX_RECORD - RECORD_WORDS - MAX_HEAD) / POINTER_WORDS;

/// The highest level of a root: more than a disk has room for.
const MAX_LEVEL: u64 = 12;

/// A block, by its place and what is in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pointer {
    pub place: u64,
    pub hash: Hash,
}

impl Pointer {
    fn words(&self) -> [u64; POINTER_WORDS] {
        let [a, b, c, d] = self.hash;
        [self.place, a, b, c, d]
    }

    fn from_words(words: &[u64]) -> Self {
        Pointer {
            place: words[0],
            hash: [words[1], words[2], words[3], words[4]],
        }
    }
}

/// A node, as the one above it has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The number of the first record under it.
    pub first: u64,
    pub node: Pointer,
}

/// The hash of `words`, as they are on the disk.
pub fn hash(words: &[u64]) -> Hash {
    // SAFETY: the same memory, as bytes, which need no alignment and can have any
    // value.
    let bytes =
        unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), size_of_val(words)) };
    let hash = blake3::hash(bytes);
    let mut words = [0; 4];
    for (word, bytes) in words.iter_mut().zip(hash.as_bytes().as_chunks().0) {
        *word = u64::from_le_bytes(*bytes);
    }
    words
}

/// A block of zeros.
pub fn new_block() -> Box<Block> {
    Box::new([0; BLOCK_WORDS])
}

/// What leads to everything else in a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub identity: [u64; 2],
    /// The volume's size, in blocks.
    pub count: u64,
    /// The commits are numbered from 1.
    pub commit: u64,
    /// The level of the root, and where it is; none if there are no records.
    pub level: u64,
    pub root: Option<Pointer>,
    pub extra: [u64; EXTRA_WORDS],
}

impl Superblock {
    pub fn write(&self, block: &mut Block) {
        block.fill(0);
        block[0] = MAGIC;
        block[1] = VERSION;
        block[2..4].copy_from_slice(&self.identity);
        block[4] = self.count;
        block[5] = self.commit;
        block[6] = self.level;
        if let Some(root) = self.root {
            block[7..12].copy_from_slice(&root.words());
        }
        block[12..12 + EXTRA_WORDS].copy_from_slice(&self.extra);
        let hash = hash(&block[..SUPERBLOCK_WORDS]);
        block[SUPERBLOCK_WORDS..SUPERBLOCK_WORDS + 4].copy_from_slice(&hash);
    }

    /// The superblock in `block`: `NoVolume` if there is none, or only part of one.
    pub fn read(block: &Block) -> Result<Self, Error> {
        let is_whole =
            block[SUPERBLOCK_WORDS..SUPERBLOCK_WORDS + 4] == hash(&block[..SUPERBLOCK_WORDS]);
        if block[0] != MAGIC || !is_whole {
            return Err(Error::NoVolume);
        }
        if block[1] != VERSION {
            return Err(Error::Unsupported);
        }
        if block[6] > MAX_LEVEL {
            return Err(Error::Damaged);
        }

        let root = Pointer::from_words(&block[7..12]);
        let mut extra = [0; EXTRA_WORDS];
        extra.copy_from_slice(&block[12..12 + EXTRA_WORDS]);
        Ok(Superblock {
            identity: [block[2], block[3]],
            count: block[4],
            commit: block[5],
            level: block[6],
            root: (root.place != 0).then_some(root),
            extra,
        })
    }
}

/// Write the node of `level` that leads to `entries`, at most `FAN_OUT`.
pub fn write_node(level: u64, entries: &[Entry], block: &mut Block) {
    block.fill(0);
    block[0] = level | (entries.len() as u64) << 32;
    let (places, _) = block[1..].as_chunks_mut::<ENTRY_WORDS>();
    for (entry, place) in entries.iter().zip(places) {
        place[0] = entry.first;
        place[1..].copy_from_slice(&entry.node.words());
    }
}

/// How many entries the node in `block` has, if it is one of `level`.
fn entries(level: u64, block: &Block) -> Result<usize, Error> {
    let count = (block[0] >> 32) as usize;
    let is_node = block[0] & u64::from(u32::MAX) == level && (1..BLOCK_WORDS).contains(&count);
    is_node.then_some(count).ok_or(Error::Damaged)
}

/// The nodes that the one in `block`, of `level`, above 0, leads to.
pub fn read_node(level: u64, block: &Block) -> Result<Vec<Entry>, Error> {
    let count = entries(level, block)?;
    if count > FAN_OUT {
        return Err(Error::Damaged);
    }
    let (places, _) = block[1..].as_chunks::<ENTRY_WORDS>();
    let read = places.iter().take(count).map(|words| Entry {
        first: words[0],
        node: Pointer::from_words(&words[1..]),
    });
    Ok(read.collect())
}

/// Whether a record's body, of `body` words, is in blocks of its own.
pub fn is_apart(head: usize, body: usize) -> bool {
    RECORD_WORDS + head + body > MAX_RECORD
}

/// A leaf that is being filled.
pub struct Leaf {
    pub block: Box<Block>,
    /// The words used.
    len: usize,
    /// The number of the first record.
    pub first: u64,
}

impl Leaf {
    pub fn new() -> Self {
        Leaf {
            block: new_block(),
            len: 1,
            first: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 1
    }

    /// Whether it is less than half full.
    pub fn is_small(&self) -> bool {
        self.len < BLOCK_WORDS / 2
    }

    pub fn clear(&mut self) {
        self.block.fill(0);
        self.len = 1;
    }

    /// Add the record `number`, whose body has `body_words` words: the body
    /// itself, or the pointers to it if there are any. False, and nothing is
    /// added, if there is no room.
    pub fn add(&mut self, number: u64, head: &[u64], body: &[u64], apart: &[Pointer]) -> bool {
        assert!(head.len() <= MAX_HEAD, "volume: too long a head");
        assert!(apart.len() <= MAX_BODY_BLOCKS, "volume: too long a body");
        let inline = if apart.is_empty() { body } else { &[] };
        let len = RECORD_WORDS + head.len() + inline.len() + apart.len() * POINTER_WORDS;
        let Some(place) = self.block.get_mut(self.len..self.len + len) else {
            return false;
        };

        place[0] = number;
        place[1] = head.len() as u64 | (body.len() as u64) << 16;
        let (place_of_head, rest) = place[RECORD_WORDS..].split_at_mut(head.len());
        place_of_head.copy_from_slice(head);
        let (place_of_body, rest) = rest.split_at_mut(inline.len());
        place_of_body.copy_from_slice(inline);
        let (places, _) = rest.as_chunks_mut::<POINTER_WORDS>();
        for (pointer, place) in apart.iter().zip(places) {
            place.copy_from_slice(&pointer.words());
        }

        if self.is_empty() {
            self.first = number;
        }
        self.len += len;
        self.block[0] += 1 << 32;
        true
    }
}

/// A record in a leaf.
pub struct Record<'a> {
    pub number: u64,
    pub head: &'a [u64],
    /// The words of the body, wherever it is.
    pub body_words: usize,
    /// The body, unless it is in blocks of its own.
    pub inline: &'a [u64],
    /// The words of the pointers to those.
    apart: &'a [u64],
}

impl Record<'_> {
    pub fn apart(&self) -> impl Iterator<Item = Pointer> {
        let (pointers, _) = self.apart.as_chunks::<POINTER_WORDS>();
        pointers.iter().map(|words| Pointer::from_words(words))
    }
}

/// The records of the leaf in `block`.
pub fn read_leaf(block: &Block) -> Result<Vec<Record<'_>>, Error> {
    let mut rest = &block[1..];
    let mut take = |len: usize| {
        let (taken, after) = rest.split_at_checked(len).ok_or(Error::Damaged)?;
        rest = after;
        Ok::<_, Error>(taken)
    };

    let mut records = Vec::new();
    for _ in 0..entries(0, block)? {
        let start = take(RECORD_WORDS)?;
        let head_words = (start[1] & 0xffff) as usize;
        let body_words = (start[1] >> 16) as usize;
        if head_words > MAX_HEAD || body_words > MAX_BODY_BLOCKS * BLOCK_WORDS {
            return Err(Error::Damaged);
        }

        let head = take(head_words)?;
        let is_apart = is_apart(head_words, body_words);
        let inline = take(if is_apart { 0 } else { body_words })?;
        let blocks = if is_apart {
            body_words.div_ceil(BLOCK_WORDS)
        } else {
            0
        };
        records.push(Record {
            number: start[0],
            head,
            body_words,
            inline,
            apart: take(blocks * POINTER_WORDS)?,
        });
    }
    Ok(records)
}
