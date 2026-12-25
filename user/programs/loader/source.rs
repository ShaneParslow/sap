//! An image that is read from its source: a `Blob` (`interfaces/system/blob.capnp`) that
//! any program may serve, which nobody trusts. All of it is copied to memory that only
//! the loader has, and compared with the program's hash, before anything looks at it.
//!
//! That memory is the component's: it needs room for the image besides its process while
//! it is loaded. So does the channel to the source, which is opened in the component's
//! name. A source that never answers keeps one of the loader's threads waiting (`pool`),
//! until the component is stopped: then the supervisor hangs the channel up.

use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::rpc::blob;
use sap_rpc::{Connection, Give, Import, Object, Stash, Window};
use sap_rt::abi::{object, rights};
use sap_rt::account::Chunk;
use sap_rt::addresses::Addresses;
use sap_rt::channels::{MAX_ANSWER, Opened, Room};
use sap_rt::cnode::SlotRef;
use sap_rt::slots::{self, slot};
use sap_rt::{account, mapping, sys, untyped};

use crate::programs::Hash;

const PAGE: usize = 4096;
const PAGE_BITS: u32 = PAGE.ilog2();

/// Set aside in the component's account, and not used, for what the loader itself has for
/// it meanwhile: a thread, page tables, and the messages.
const RECORDS_BITS: u8 = 17;

/// Why there is no image.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the message that says so")]
pub enum Error {
    /// The component's account doesn't have the memory.
    Account(account::Error),
    /// The loader itself lacks something.
    NoSlot,
    Kernel(sys::Error),
    /// There is no channel to the source: it takes none, or is gone.
    Channel(sap_rt::channels::Error),
    /// It didn't answer as a `Blob` does, or ended, or the component was stopped.
    Call(sap_rpc::Error),
    /// It gave no bytes before the end, or more than it was asked for.
    BadAnswer,
    /// Its size, more than this machine has addresses for.
    TooLong(u64),
    /// What it gave has another hash.
    OtherHash(Hash),
}

impl From<account::Error> for Error {
    fn from(error: account::Error) -> Self {
        Error::Account(error)
    }
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

impl From<sap_rpc::Error> for Error {
    fn from(error: sap_rpc::Error) -> Self {
        Error::Call(error)
    }
}

/// Where an image is read from, and for whom. Capabilities are named by their slots.
pub struct Source {
    /// The `Blob`.
    pub blob: usize,
    /// The component's own capabilities to its parent and its account.
    pub parent: usize,
    pub account: usize,
}

/// An image that was read, in memory of the component's, until it is dropped.
pub struct Image {
    memory: Memory,
    len: usize,
}

impl Image {
    /// Read the one with `hash` from `source`.
    pub fn read(source: &Source, hash: &Hash) -> Result<Image, Error> {
        let mut memory = Memory::new(source.account);
        memory.allocate(RECORDS_BITS)?;

        let count = Room::slots(1);
        let first = slots::alloc_range(count).ok_or(Error::NoSlot)?;
        let len = Room::new(first, 1)
            .map_err(Error::Channel)
            .and_then(|room| read_into(&mut memory, source, &room));
        slots::free_range(first, count);

        let image = Image { memory, len: len? };
        let found = Hash(*blake3::hash(image.bytes()).as_bytes());
        if found != *hash {
            return Err(Error::OtherHash(found));
        }
        Ok(image)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.memory.bytes()[..self.len]
    }
}

/// Copy all that `source` has into `memory`, on a channel in `room`: how many bytes.
fn read_into(memory: &mut Memory, source: &Source, room: &Room) -> Result<usize, Error> {
    /// An answer, with the words around it.
    const WORDS: usize = MAX_ANSWER + 32;
    let mut buffer = vec![0; WORDS];
    let mut words = vec![0; WORDS];
    let opened = room.open_for(source.parent, 0, source.blob, &mut buffer);
    let Opened { channel, .. } = opened.map_err(Error::Channel)?;

    // Calls go through the channel alone: nothing would end one by the kernel, if the
    // source never answered.
    let server = Object {
        capability: 0,
        window: Window::NONE,
    };
    let mut connection = Connection::new(channel, server, Stash::none());
    let on_source = connection.adopt(Give::copy(source.blob), &mut words)?;

    let size = size(&mut connection, &on_source, &mut words)?;
    let len = usize::try_from(size).map_err(|_| Error::TooLong(size))?;
    memory.map(len.div_ceil(PAGE))?;

    // TODO: several calls at once, when a source is on another machine or core.
    let mut read = 0;
    while read < len {
        let mut blob = blob::Client(connection.object(&on_source));
        let reply = blob.read(&mut words, |mut params, _| {
            params.set_offset(read as u64);
            params.set_length((len - read) as u64);
        })?;
        let data = reply.get()?.get_data().map_err(|_| Error::BadAnswer)?;
        if data.is_empty() || data.len() > len - read {
            return Err(Error::BadAnswer);
        }
        memory.bytes_mut()[read..read + data.len()].copy_from_slice(data);
        read += data.len();
    }
    Ok(len)
}

/// How many bytes the blob `on_source` says it has.
fn size(
    connection: &mut Connection,
    on_source: &Import,
    words: &mut [u64],
) -> Result<u64, sap_rpc::Error> {
    let mut blob = blob::Client(connection.object(on_source));
    let reply = blob.describe(words, |_, _| ())?;
    Ok(reply.get()?.get_size())
}

/// Memory of an account, mapped in one piece, until it is dropped.
struct Memory {
    account: usize,
    /// Where it is mapped, once it is, and how many pages are, from the first on.
    addresses: Option<Addresses>,
    pages: usize,
    /// All that was allocated, each with the slot it is in.
    chunks: Vec<(Chunk, usize)>,
    /// The first of two slots, if anything is mapped: for a frame on its way, and with the
    /// CNode that has the others.
    slots: Option<usize>,
}

impl Memory {
    fn new(account: usize) -> Memory {
        Memory {
            account,
            addresses: None,
            pages: 0,
            chunks: Vec::new(),
            slots: None,
        }
    }

    /// Take 2^`bits` bytes: the slot of the capability to them.
    fn allocate(&mut self, bits: u8) -> Result<usize, Error> {
        let at = slots::alloc().ok_or(Error::NoSlot)?;
        let chunk = account::allocate(self.account, bits, slot(at));
        let chunk = chunk.inspect_err(|_| slots::free(at))?;
        self.chunks.push((chunk, at));
        Ok(at)
    }

    /// Map `count` pages of it, all zero, which is done once.
    ///
    /// Their capabilities have to be somewhere for as long as they are mapped: in a CNode
    /// made of the same memory, so that they take no slots of the loader's.
    fn map(&mut self, count: usize) -> Result<(), Error> {
        /// The kernel makes no smaller ones.
        const LEAST: usize = 4;
        /// log2 of the bytes that a slot takes.
        const SLOT_SIZE_BITS: usize = 6;
        let radix = count.next_power_of_two().max(LEAST).ilog2() as usize;
        let bits = (radix + SLOT_SIZE_BITS).max(PAGE_BITS as usize);
        let memory = self.allocate(bits as u8)?;

        let frame = slots::alloc_range(2).ok_or(Error::NoSlot)?;
        self.slots = Some(frame);
        let cnode = frame + 1;
        untyped::retype(memory, object::CNODE, radix, slot(cnode), 1)?;

        // All memory before the addresses, whose page tables are the loader's: whoever
        // says that an image is long has to have as much.
        let mut left = count;
        let mut chunks = Vec::new();
        while left > 0 {
            // The largest piece that isn't too large.
            let bits = left.ilog2();
            chunks.push((self.allocate((bits + PAGE_BITS) as u8)?, 1 << bits));
            left -= 1 << bits;
        }

        let addresses = self.addresses.insert(Addresses::new(count)?);
        for (chunk, pages) in chunks {
            for _ in 0..pages {
                untyped::retype(chunk, object::FRAME_4K, 0, slot(frame), 1)?;
                let at = addresses.page(self.pages);
                mapping::map(frame, at, rights::READ | rights::WRITE)?;
                let kept = SlotRef {
                    root: cnode,
                    index: self.pages,
                    depth: radix,
                };
                kept.move_from(slot(frame))?;
                self.pages += 1;
            }
        }
        Ok(())
    }

    fn bytes(&self) -> &[u8] {
        let Some(addresses) = &self.addresses else {
            return &[];
        };
        let start = sap_rt::address::mapped::<u8>(addresses.start());
        // SAFETY: `map` mapped these pages, which are there until this is dropped, and
        // nobody else has them.
        unsafe { core::slice::from_raw_parts(start, self.pages * PAGE) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        let Some(addresses) = &self.addresses else {
            return &mut [];
        };
        let start = sap_rt::address::mapped::<u8>(addresses.start());
        // SAFETY: as in `bytes`, and `self` is borrowed for as long.
        unsafe { core::slice::from_raw_parts_mut(start, self.pages * PAGE) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // The frames, their mappings and the CNode go with it, before the addresses do.
        for (chunk, at) in self.chunks.drain(..) {
            let _ = account::release(self.account, chunk.id);
            let _ = slot(at).delete();
            slots::free(at);
        }
        if let Some(first) = self.slots {
            for at in [first, first + 1] {
                let _ = slot(at).delete();
            }
            slots::free_range(first, 2);
        }
    }
}
