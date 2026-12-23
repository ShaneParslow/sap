//! A volume that is open: finding the last commit, reading its records, and
//! making the next one. What the records are now, `Records` says at each commit;
//! this has only the nodes of the tree above them, to know what to write.
//!
//! What takes more memory the more records there are is asked for so that it can
//! fail. The rest is small, and has to be there: `Volume::memory` says how much
//! that is all in all.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use crate::format::{
    self, BLOCK_WORDS, Block, EXTRA_WORDS, Entry, FAN_OUT, Leaf, Pointer, SUPERBLOCKS, Superblock,
};
use crate::space::Places;
use crate::{Disk, DiskError, Error, Records};

/// The most numbers `Changes` keeps. With more, it is quicker to look at every
/// record, and it can't be that there is no memory to add one.
const MAX_CHANGES: usize = 128;

/// How many more entries a list of nodes gets room for when it is full. Not twice
/// as many, as usual, so that it takes little more memory than it needs.
const MORE_ENTRIES: usize = 256;

/// How many blocks from the start, and to the end, have to be zero for a disk to
/// count as blank. What partition tables and file systems begin with is there.
const BLANK_START: u64 = 256;
const BLANK_END: u64 = 16;

/// The records that were added, changed or removed since the last commit.
pub struct Changes {
    numbers: Vec<u64>,
    /// Whether it may be any of them.
    are_all: bool,
}

impl Default for Changes {
    fn default() -> Self {
        Self::new()
    }
}

impl Changes {
    pub fn new() -> Self {
        Changes {
            numbers: Vec::with_capacity(MAX_CHANGES),
            are_all: false,
        }
    }

    /// Add the record `number`. Takes no memory.
    pub fn add(&mut self, number: u64) {
        if self.are_all || self.numbers.contains(&number) {
            return;
        }
        if self.numbers.len() == MAX_CHANGES {
            self.are_all = true;
        } else {
            self.numbers.push(number);
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.are_all && self.numbers.is_empty()
    }

    fn clear(&mut self) {
        self.numbers.clear();
        self.are_all = false;
    }

    fn has(&self, number: u64) -> bool {
        self.are_all || self.numbers.contains(&number)
    }

    /// Whether any is in the range from `first` up to `end`, if there is one.
    fn has_any(&self, first: u64, end: Option<u64>) -> bool {
        let is_inside = |&number: &u64| number >= first && end.is_none_or(|end| number < end);
        self.are_all || self.numbers.iter().any(is_inside)
    }
}

/// The tree of a commit, without the records.
struct Tree {
    /// The nodes of each level, from the leaves up to the root, in order. No level
    /// if there are no records.
    levels: Vec<Vec<Entry>>,
    /// Where the bodies are that are in blocks of their own, by record.
    bodies: BTreeMap<u64, Box<[Pointer]>>,
    /// The places of all of it, the superblocks among them.
    places: Places,
}

pub struct Volume {
    /// Of the last commit.
    superblock: Superblock,
    /// Which of the two places it is in.
    place: u64,
    tree: Tree,
    /// The places that the commit before it uses.
    previous: Places,
    /// Whether a commit failed: what of it is on the disk isn't known, and `tree`
    /// may be partly the one it was to be.
    has_failed: bool,
}

/// Whether there is nothing on `disk`: neither a volume nor, as far as can be
/// told, anything else. Reads the first MiB and a little at the end.
pub fn is_blank(disk: &mut impl Disk) -> Result<bool, DiskError> {
    let count = disk.count();
    let mut block = format::new_block();
    let end = count.saturating_sub(BLANK_END).max(BLANK_START);
    for place in (0..BLANK_START.min(count)).chain(end..count) {
        disk.read(place, &mut block)?;
        if block.iter().any(|&word| word != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Volume {
    /// Make an empty volume on all of `disk`, over whatever is there.
    /// `identity` should be no other volume's.
    pub fn create(
        disk: &mut impl Disk,
        identity: [u64; 2],
        extra: [u64; EXTRA_WORDS],
    ) -> Result<Self, Error> {
        let count = disk.count();
        if count <= SUPERBLOCKS {
            return Err(Error::Full);
        }

        // Nothing of another volume's may be found next to the first commit.
        for place in 0..SUPERBLOCKS {
            disk.write(place, &format::new_block())?;
        }
        let mut volume = Volume {
            superblock: Superblock {
                identity,
                count,
                commit: 0,
                level: 0,
                root: None,
                extra,
            },
            place: 0,
            tree: Tree::empty(count)?,
            previous: Places::none(count)?,
            has_failed: false,
        };
        volume.write_superblock(disk, volume.superblock)?;
        Ok(volume)
    }

    /// Open the volume on `disk`, as of its last commit.
    ///
    /// If that one's tree is damaged, it is the commit before it, which says so
    /// (`commit`) by a lower number only.
    pub fn open(disk: &mut impl Disk) -> Result<Self, Error> {
        let mut block = format::new_block();
        let mut found = [Err(Error::NoVolume); SUPERBLOCKS as usize];
        for (place, found) in (0..).zip(&mut found) {
            disk.read(place, &mut block)?;
            *found = Superblock::read(&block);
            if found.is_ok_and(|superblock| superblock.count > disk.count()) {
                *found = Err(Error::Unsupported);
            }
        }
        if found.contains(&Err(Error::Unsupported)) {
            return Err(Error::Unsupported);
        }

        let mut newest: Vec<(u64, Superblock)> = (0..)
            .zip(found)
            .filter_map(|(place, found)| Some((place, found.ok()?)))
            .collect();
        newest.sort_by_key(|(_, superblock)| core::cmp::Reverse(superblock.commit));

        let mut opened: Option<Volume> = None;
        let mut why = Error::NoVolume;
        for (place, superblock) in newest {
            match (Tree::read(disk, &superblock), &mut opened) {
                (Ok(tree), None) => {
                    opened = Some(Volume {
                        superblock,
                        place,
                        tree,
                        previous: Places::none(superblock.count)?,
                        has_failed: false,
                    });
                }
                (Ok(tree), Some(volume)) => volume.previous = tree.places,
                (Err(error @ (Error::Disk | Error::OutOfMemory)), _) => return Err(error),
                (Err(error), _) => why = error,
            }
        }
        opened.ok_or(why)
    }

    pub fn identity(&self) -> [u64; 2] {
        self.superblock.identity
    }

    /// The number of the last commit.
    pub fn commit_number(&self) -> u64 {
        self.superblock.commit
    }

    /// The user's own words, as of the last commit.
    pub fn extra(&self) -> &[u64; EXTRA_WORDS] {
        &self.superblock.extra
    }

    /// How many bytes there are for records, all in all.
    pub fn capacity(&self) -> u64 {
        (self.tree.places.count() - SUPERBLOCKS) * size_of::<Block>() as u64
    }

    /// The most memory that a commit takes besides what the volume has, about, if
    /// the records take `bytes` in all.
    pub fn memory(&self, bytes: u64) -> usize {
        // Some blocks, and the lists of nodes that are at most a few.
        const FIXED: usize = 8 * size_of::<Block>();

        // For every leaf, which is about half full or more, and every body in blocks
        // of its own, which is about as long: where it is, twice.
        let nodes = bytes as usize / (size_of::<Block>() / 2) * 256;
        FIXED + 4 * self.tree.places.memory() + nodes
    }

    /// How many levels its tree has.
    #[cfg(test)]
    pub fn levels(&self) -> usize {
        self.tree.levels.len()
    }

    #[cfg(test)]
    pub fn leaves(&self) -> usize {
        self.tree.levels.first().map_or(0, Vec::len)
    }

    /// The places the last commit uses.
    #[cfg(test)]
    pub fn used(&self) -> Vec<u64> {
        let places = &self.tree.places;
        (0..places.count()).filter(|&at| places.has(at)).collect()
    }

    /// Read every record: `add` gets its number, head and body, and can stop it
    /// with an error. The volume has to be as it was opened.
    pub fn read(
        &self,
        disk: &mut impl Disk,
        mut add: impl FnMut(u64, &[u64], &[u64]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut block = format::new_block();
        let mut part = format::new_block();
        let mut body = Vec::new();
        for leaf in self.tree.levels.first().into_iter().flatten() {
            read_block(disk, &leaf.node, &mut block)?;
            for record in format::read_leaf(&block)? {
                body.clear();
                body.extend_from_slice(record.inline);
                for pointer in record.apart() {
                    read_block(disk, &pointer, &mut part)?;
                    let left = record.body_words - body.len();
                    body.extend_from_slice(&part[..left.min(BLOCK_WORDS)]);
                }
                add(record.number, record.head, &body)?;
            }
        }
        Ok(())
    }

    /// Make the volume what `records` and `extra` say, for good. `changes` has the
    /// numbers of the records that aren't as in the last commit, and is empty
    /// afterwards.
    ///
    /// If it fails, the volume is as of the last commit, or, if the disk failed at
    /// the very end, of this one. It can be tried again.
    pub fn commit(
        &mut self,
        disk: &mut impl Disk,
        records: &impl Records,
        changes: &mut Changes,
        extra: [u64; EXTRA_WORDS],
    ) -> Result<(), Error> {
        if self.has_failed {
            changes.are_all = true;
            *self = Volume::open(disk)?;
        }

        self.has_failed = true;
        let mut superblock = Superblock {
            extra,
            ..self.superblock
        };
        self.update(disk, records, changes, &mut superblock)?;
        self.write_superblock(disk, superblock)?;
        self.has_failed = false;
        changes.clear();
        Ok(())
    }

    /// Write the blocks of a tree with `changes`, to free places, and what leads
    /// to it into `superblock`.
    fn update(
        &mut self,
        disk: &mut impl Disk,
        records: &impl Records,
        changes: &Changes,
        superblock: &mut Superblock,
    ) -> Result<(), Error> {
        let mut writer = Writer {
            disk,
            // Neither those of the last two commits, nor ones written now.
            taken: [
                self.tree.places.copy()?,
                self.previous.copy()?,
                Places::none(superblock.count)?,
            ],
            next: SUPERBLOCKS,
        };

        let mut old = core::mem::take(&mut self.tree.levels).into_iter();
        let old_leaves = old.next().unwrap_or_default();
        let mut done = Vec::new();
        done.try_reserve_exact(old_leaves.len() + 1)?;
        let leaves = Leaves {
            writer: &mut writer,
            records,
            changes,
            old: &old_leaves,
            bodies: &mut self.tree.bodies,
            done,
            leaf: Leaf::new(),
        };
        let mut level = leaves.write()?;

        let mut levels = Vec::new();
        while level.len() > 1 {
            let number = levels.len() as u64 + 1;
            let above = writer.nodes_above(number, &level, &old.next().unwrap_or_default())?;
            levels.push(level);
            level = above;
        }
        superblock.level = levels.len() as u64;
        superblock.root = level.first().map(|root| root.node);
        levels.push(level);
        self.tree.levels = levels;
        Ok(())
    }

    /// Make `superblock`, which leads to `self.tree`, that of the next commit: once
    /// what it leads to is on the disk for good, over the older one.
    fn write_superblock(
        &mut self,
        disk: &mut impl Disk,
        mut superblock: Superblock,
    ) -> Result<(), Error> {
        superblock.commit += 1;
        let place = SUPERBLOCKS - 1 - self.place;
        let mut block = format::new_block();
        superblock.write(&mut block);
        let places = self.tree.count_places(superblock.count)?;

        disk.flush()?;
        disk.write(place, &block)?;
        disk.flush()?;

        self.superblock = superblock;
        self.place = place;
        self.previous = core::mem::replace(&mut self.tree.places, places);
        Ok(())
    }
}

impl Tree {
    fn empty(count: u64) -> Result<Self, Error> {
        let mut tree = Tree {
            levels: Vec::new(),
            bodies: BTreeMap::new(),
            places: Places::none(count)?,
        };
        for place in 0..SUPERBLOCKS {
            tree.places.add(place);
        }
        Ok(tree)
    }

    /// Read the tree that `superblock` leads to. Bodies in blocks of their own are
    /// only located.
    fn read(disk: &mut impl Disk, superblock: &Superblock) -> Result<Self, Error> {
        let mut tree = Tree::empty(superblock.count)?;
        let Some(root) = superblock.root else {
            return Ok(tree);
        };

        let mut block = format::new_block();
        let mut level = vec![Entry {
            first: 0,
            node: root,
        }];
        for number in (1..=superblock.level).rev() {
            let mut below = Vec::new();
            for entry in &level {
                read_block(disk, &entry.node, &mut block)?;
                let mut nodes = format::read_node(number, &block)?;
                below.try_reserve_exact(nodes.len())?;
                below.append(&mut nodes);
            }
            tree.levels.insert(0, level);
            level = below;
        }

        let mut last = None;
        for leaf in &level {
            read_block(disk, &leaf.node, &mut block)?;
            for record in format::read_leaf(&block)? {
                if last.replace(record.number) >= Some(record.number) {
                    return Err(Error::Damaged);
                }
                let apart: Box<[Pointer]> = record.apart().collect();
                if !apart.is_empty() {
                    tree.bodies.insert(record.number, apart);
                }
            }
        }
        tree.levels.insert(0, level);
        tree.places = tree.count_places(superblock.count)?;
        Ok(tree)
    }

    /// The places of everything in it: `Damaged` if two things are in one, or
    /// something is outside the volume.
    fn count_places(&self, count: u64) -> Result<Places, Error> {
        let mut places = Tree::empty(count)?.places;
        let nodes = self.levels.iter().flatten().map(|entry| &entry.node);
        for pointer in nodes.chain(self.bodies.values().flatten()) {
            if !places.is_inside(pointer.place) || !places.add(pointer.place) {
                return Err(Error::Damaged);
            }
        }
        Ok(places)
    }
}

/// Read the block `pointer` leads to, and check that it is that.
fn read_block(disk: &mut impl Disk, pointer: &Pointer, block: &mut Block) -> Result<(), Error> {
    if pointer.place >= disk.count() {
        return Err(Error::Damaged);
    }
    disk.read(pointer.place, block)?;
    let is_right = format::hash(block) == pointer.hash;
    is_right.then_some(()).ok_or(Error::Damaged)
}

/// Writes the blocks of a commit.
struct Writer<'a, D> {
    disk: &'a mut D,
    /// The places it can't write to, the last set being those it wrote to.
    taken: [Places; 3],
    /// Where to look for a free one.
    next: u64,
}

impl<D: Disk> Writer<'_, D> {
    /// Write `block` to a free place, unless it is what `old` leads to.
    fn write(&mut self, block: &Block, old: Option<&Pointer>) -> Result<Pointer, Error> {
        let hash = format::hash(block);
        if let Some(old) = old
            && old.hash == hash
        {
            return Ok(*old);
        }

        let count = self.taken[0].count();
        let is_free = |place: &u64| self.taken.iter().all(|taken| !taken.has(*place));
        let place = (self.next..count).find(is_free).ok_or(Error::Full)?;
        self.next = place + 1;
        self.taken[2].add(place);
        self.disk.write(place, block)?;
        Ok(Pointer { place, hash })
    }

    /// Write the nodes of level `number` that lead to those in `below`. `old` has
    /// the last commit's.
    fn nodes_above(
        &mut self,
        number: u64,
        below: &[Entry],
        old: &[Entry],
    ) -> Result<Vec<Entry>, Error> {
        let mut block = format::new_block();
        let mut nodes = Vec::with_capacity(below.len().div_ceil(FAN_OUT));
        for entries in below.chunks(FAN_OUT) {
            format::write_node(number, entries, &mut block);
            let old = old.get(nodes.len()).map(|old| &old.node);
            nodes.push(Entry {
                first: entries[0].first,
                node: self.write(&block, old)?,
            });
        }
        Ok(nodes)
    }
}

/// Writes the leaves of a commit, from the first to the last.
struct Leaves<'a, 'w, D, R> {
    writer: &'a mut Writer<'w, D>,
    records: &'a R,
    changes: &'a Changes,
    /// The last commit's leaves.
    old: &'a [Entry],
    /// Where the last commit's bodies are, and for what is written already, this
    /// one's.
    bodies: &'a mut BTreeMap<u64, Box<[Pointer]>>,
    /// Those that are done, and the one being filled.
    done: Vec<Entry>,
    leaf: Leaf,
}

impl<D: Disk, R: Records> Leaves<'_, '_, D, R> {
    /// Write what isn't as in the last commit.
    ///
    /// An old leaf stands for the numbers from its first record's up to the next
    /// leaf's first; the first leaf, for all before that. If there is a change
    /// among them, those records are written anew, to as many leaves as they
    /// take, and if the last one of them isn't half full, the next old leaf's
    /// records go in there too. So every leaf but the volume's last is at least
    /// about half full.
    fn write(mut self) -> Result<Vec<Entry>, Error> {
        let old = self.old;
        let mut from = 0;
        for index in 0..old.len().max(1) {
            let end = old.get(index + 1).map(|next| next.first);
            if self.leaf.is_empty() && !self.changes.has_any(from, end) {
                if let Some(&leaf) = old.get(index) {
                    self.add_done(leaf)?;
                }
            } else {
                self.add_records(from, end)?;
                if !self.leaf.is_small() || end.is_none() {
                    self.finish_leaf()?;
                }
            }
            from = end.unwrap_or(from);
        }
        Ok(self.done)
    }

    fn add_done(&mut self, leaf: Entry) -> Result<(), Error> {
        if self.done.len() == self.done.capacity() {
            self.done.try_reserve_exact(MORE_ENTRIES)?;
        }
        self.done.push(leaf);
        Ok(())
    }

    /// Add the records numbered from `from` up to `end`, if there is one.
    fn add_records(&mut self, mut from: u64, end: Option<u64>) -> Result<(), Error> {
        let mut head = Vec::with_capacity(format::MAX_HEAD);
        loop {
            head.clear();
            let next = self.records.next(from, &mut head);
            let next = next.filter(|(number, _)| end.is_none_or(|end| *number < end));

            // Those before it are gone, with their bodies.
            let until = next.map(|(number, _)| number).or(end);
            while let Some((&gone, _)) = self.bodies.range(from..until.unwrap_or(u64::MAX)).next() {
                self.bodies.remove(&gone);
            }
            let Some((number, body)) = next else {
                return Ok(());
            };

            self.write_body(number, head.len(), body)?;
            let apart = self.bodies.get(&number).map_or(&[][..], |apart| apart);
            if !self.leaf.add(number, &head, body, apart) {
                self.finish_leaf()?;
                let apart = self.bodies.get(&number).map_or(&[][..], |apart| apart);
                let has_room = self.leaf.add(number, &head, body, apart);
                assert!(has_room, "volume: a record that no leaf has room for");
            }
            from = number + 1;
        }
    }

    /// Write the body of the record `number`, if it is to be in blocks of its own
    /// and isn't there yet, and note where it is.
    fn write_body(&mut self, number: u64, head_words: usize, body: &[u64]) -> Result<(), Error> {
        if !format::is_apart(head_words, body.len()) {
            self.bodies.remove(&number);
            return Ok(());
        }
        let old = self.bodies.get(&number).map_or(&[][..], |old| old);
        if !old.is_empty() && !self.changes.has(number) {
            return Ok(());
        }

        let mut block = format::new_block();
        let mut apart = Vec::with_capacity(body.len().div_ceil(BLOCK_WORDS));
        for part in body.chunks(BLOCK_WORDS) {
            block[..part.len()].copy_from_slice(part);
            block[part.len()..].fill(0);
            apart.push(self.writer.write(&block, old.get(apart.len()))?);
        }
        self.bodies.insert(number, apart.into());
        Ok(())
    }

    /// Write the leaf being filled, if there is anything in it, and start another.
    fn finish_leaf(&mut self) -> Result<(), Error> {
        if self.leaf.is_empty() {
            return Ok(());
        }
        let first = self.leaf.first;
        let same = self.old.binary_search_by_key(&first, |old| old.first);
        let same = same.ok().map(|index| &self.old[index].node);
        let node = self.writer.write(&self.leaf.block, same)?;
        self.add_done(Entry { first, node })?;
        self.leaf.clear();
        Ok(())
    }
}
