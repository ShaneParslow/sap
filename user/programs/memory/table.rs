//! Tables that grow and shrink: the manager's records of blocks (`crate::pool`)
//! and accounts (`crate::accounts`), each with two slots for its capabilities.
//!
//! A table is made of *shelves* of `ENTRIES` entries: a CNode for their slots
//! and a page for their records. So the slots a record needs come and go with
//! it, and neither takes the manager's own slots or heap. The CNodes aren't in
//! the manager's capability space: a slot is addressed through its CNode's
//! capability (`Table::slot`), which is all that moving, copying, revoking and
//! deleting take; for more, see `crate::hand`.
//!
//! An entry is named by its index, which it keeps until it is taken out. When to
//! add a shelf or take one away, and the memory for it, is `crate::room`'s to
//! decide.

use alloc::vec::Vec;
use core::num::NonZeroU32;
use core::ops::{Index, IndexMut, Range};

use sap_process::process_slot;
use sap_rt::abi::{attr, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::slots::{self, slot};
use sap_rt::sys::Error;
use sap_rt::{address, untyped, vspace};

/// The entries of a shelf.
pub const ENTRIES: usize = 64;

/// log2 of the slots of a shelf's CNode, two for each entry, and of its size.
const CNODE_RADIX: usize = 7;
pub const CNODE_BITS: u8 = 13;

/// log2 of the size of the page for a shelf's records.
pub const PAGE_BITS: u8 = 12;
const PAGE: usize = 1 << PAGE_BITS;

/// What an entry takes of its shelf's memory, in bytes.
pub const ENTRY_SIZE: usize = ((1 << CNODE_BITS) + PAGE) / ENTRIES;

const _: () = assert!(ENTRIES * 2 == 1 << CNODE_RADIX);

/// A number that fits a record: as small as `u32`, also in an `Option`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key(NonZeroU32);

impl Key {
    pub fn new(index: usize) -> Key {
        let number = u32::try_from(index + 1).ok().and_then(NonZeroU32::new);
        Key(number.expect("memory: an index beyond any table"))
    }

    pub fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// The two objects of a shelf, by the slots of their capabilities, which are
/// next to each other.
#[derive(Clone, Copy)]
pub struct Objects {
    first: usize,
}

impl Objects {
    /// Make them with `make`, which is called for each, the CNode first, with its
    /// type, its `size_bits` and the slot for it.
    pub fn new(
        mut make: impl FnMut(usize, usize, SlotRef) -> Result<(), Error>,
    ) -> Option<Objects> {
        let first = slots::alloc_range(2)?;
        let made = make(object::CNODE, CNODE_RADIX, slot(first))
            .and_then(|()| make(object::FRAME_4K, 0, slot(first + 1)));
        let objects = Objects { first };
        if made.is_err() {
            objects.delete();
            return None;
        }
        Some(objects)
    }

    fn cnode(self) -> usize {
        self.first
    }

    fn page(self) -> usize {
        self.first + 1
    }

    /// Delete their capabilities, the last ones, and so the objects.
    pub fn delete(self) {
        for index in [self.cnode(), self.page()] {
            let _ = slot(index).delete();
        }
        slots::free_range(self.first, 2);
    }
}

struct Shelf<T: 'static> {
    objects: Objects,
    records: &'static mut [Option<T>; ENTRIES],
    unused: usize,
    /// The chunks its objects are made from, by id; none for one that stays.
    chunks: Option<[u64; 2]>,
}

/// A shelf that was taken away: what is left to give back.
pub struct Removed {
    pub objects: Objects,
    pub chunks: [u64; 2],
}

pub struct Table<T: 'static> {
    /// Where the records of its shelves are mapped, one page after another.
    base: usize,
    shelves: Vec<Option<Shelf<T>>>,
    unused: usize,
}

impl<T> Table<T> {
    /// A table without shelves, whose records are mapped from `base` on, where
    /// nothing else is.
    pub fn new(base: usize) -> Self {
        const { assert!(size_of::<[Option<T>; ENTRIES]>() <= PAGE) };
        Table {
            base,
            shelves: Vec::new(),
            unused: 0,
        }
    }

    /// How many entries it has room for.
    pub fn unused(&self) -> usize {
        self.unused
    }

    /// One more than the largest index an entry can have now.
    pub fn end(&self) -> usize {
        self.shelves.len() * ENTRIES
    }

    /// Every entry, by index.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &T)> {
        (0..self.end()).filter_map(|index| Some((index, self.get(index)?)))
    }

    pub fn get(&self, index: usize) -> Option<&T> {
        let shelf = self.shelves.get(index / ENTRIES)?.as_ref()?;
        shelf.records[index % ENTRIES].as_ref()
    }

    fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        let shelf = self.shelves.get_mut(index / ENTRIES)?.as_mut()?;
        shelf.records[index % ENTRIES].as_mut()
    }

    /// The indices of the entries of `shelf`, used or not.
    pub fn entries_of(shelf: usize) -> Range<usize> {
        shelf * ENTRIES..(shelf + 1) * ENTRIES
    }

    /// One of the two slots of entry `index`.
    pub fn slot(&self, index: usize, which: usize) -> SlotRef {
        let shelf = self.shelves[index / ENTRIES].as_ref();
        SlotRef {
            root: shelf.expect("memory: a shelf").objects.cnode(),
            index: index % ENTRIES * 2 + which,
            depth: CNODE_RADIX,
        }
    }

    /// Put `record` into the first unused entry; its index.
    pub fn insert(&mut self, record: T) -> Option<usize> {
        self.insert_outside(None, record)
    }

    /// Put `record` into the first unused entry that isn't on `shelf`; its index.
    pub fn insert_outside(&mut self, shelf: Option<usize>, record: T) -> Option<usize> {
        let mut shelves = self.shelves.iter_mut().enumerate();
        let (number, shelf) = shelves.find_map(|(number, candidate)| {
            let candidate = candidate.as_mut()?;
            (candidate.unused > 0 && Some(number) != shelf).then_some((number, candidate))
        })?;

        let place = shelf.records.iter().position(Option::is_none)?;
        shelf.records[place] = Some(record);
        shelf.unused -= 1;
        self.unused -= 1;
        Some(number * ENTRIES + place)
    }

    /// Take entry `index` out. Its slots should be empty.
    pub fn take(&mut self, index: usize) -> T {
        let shelf = self.shelves[index / ENTRIES].as_mut();
        let shelf = shelf.expect("memory: a shelf");
        let record = shelf.records[index % ENTRIES].take();
        shelf.unused += 1;
        self.unused += 1;
        record.expect("memory: an entry")
    }

    /// Add a shelf made of `objects`, which come from `chunks`, or stay if there
    /// are none. If it fails, nothing has changed.
    pub fn add_shelf(&mut self, objects: Objects, chunks: Option<[u64; 2]>) -> Result<(), Error> {
        let free = self.shelves.iter().position(Option::is_none);
        let number = free.unwrap_or(self.shelves.len());
        let address = self.base + number * PAGE;
        map(objects.page(), address)?;

        let records: *mut Option<T> = address::mapped(address);
        for place in 0..ENTRIES {
            // SAFETY: the page is mapped, writable, large enough (checked in
            // `new`) and aligned, and nothing refers to it yet.
            unsafe { records.add(place).write(None) };
        }
        // SAFETY: the records were just written. Nothing else refers to the page
        // until the shelf is gone (`remove_shelf`), and with it this reference.
        let records = unsafe { &mut *records.cast::<[Option<T>; ENTRIES]>() };

        let shelf = Some(Shelf {
            objects,
            records,
            unused: ENTRIES,
            chunks,
        });
        match self.shelves.get_mut(number) {
            Some(free) => *free = shelf,
            None => self.shelves.push(shelf),
        }
        self.unused += ENTRIES;
        Ok(())
    }

    /// The shelf with the fewest entries among those that can go, and how many
    /// entries of it are unused.
    pub fn emptiest_shelf(&self) -> Option<(usize, usize)> {
        let shelves = self.shelves.iter().enumerate();
        shelves
            .filter_map(|(number, shelf)| Some((number, shelf.as_ref()?)))
            .filter(|(_, shelf)| shelf.chunks.is_some())
            .map(|(number, shelf)| (number, shelf.unused))
            .max_by_key(|&(_, unused)| unused)
    }

    /// Take `shelf` away, which must be one that can go, and empty. Its memory is
    /// still mapped, but nothing refers to it any more.
    pub fn remove_shelf(&mut self, shelf: usize) -> Removed {
        let removed = self.shelves[shelf].take().expect("memory: a shelf");
        assert!(removed.unused == ENTRIES, "memory: a shelf in use");
        self.unused -= ENTRIES;
        while let Some(None) = self.shelves.last() {
            self.shelves.pop();
        }
        Removed {
            objects: removed.objects,
            chunks: removed.chunks.expect("memory: a shelf that stays"),
        }
    }
}

impl<T> Index<usize> for Table<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        self.get(index).expect("memory: an entry")
    }
}

impl<T> IndexMut<usize> for Table<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        self.get_mut(index).expect("memory: an entry")
    }
}

/// Map the frame in slot `page` at `address`, to read and write. The page tables
/// for it come from the manager's own memory and stay: one does for 512 shelves.
fn map(page: usize, address: usize) -> Result<(), Error> {
    let read_write = rights::READ | rights::WRITE;
    let new_table = || {
        let full = Error(sap_rt::abi::error::NOT_ENOUGH_MEMORY);
        let table = slots::alloc().ok_or(full)?;
        let from = process_slot::UNTYPED;
        let made = untyped::retype(from, object::PAGE_TABLE, 0, slot(table), 1);
        if let Err(error) = made {
            slots::free(table);
            return Err(error);
        }
        Ok(table)
    };
    vspace::map_frame_with_tables(
        page,
        process_slot::VSPACE,
        address,
        read_write,
        attr::EXECUTE_NEVER,
        new_table,
    )
}
