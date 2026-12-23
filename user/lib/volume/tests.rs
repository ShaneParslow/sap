//! Volumes on a disk in memory that can lose power, or fail, at any write.

use std::collections::BTreeMap;
use std::vec::Vec;

use crate::format::{BLOCK_WORDS, Block, is_apart};
use crate::{Changes, Disk, DiskError, EXTRA_WORDS, Error, Records, Volume, is_blank};

const COUNT: usize = 1024;
const IDENTITY: [u64; 2] = [7, 8];

/// Numbers that look random, the same on every run (SplitMix64).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
}

#[derive(Clone)]
struct TestDisk {
    /// What is there for good.
    blocks: Vec<Block>,
    /// What was written since the last flush, in order.
    pending: Vec<(u64, Block)>,
    /// How many more writes and flushes work.
    left: usize,
    writes: usize,
}

impl TestDisk {
    fn new(count: usize) -> Self {
        TestDisk {
            blocks: vec![[0; BLOCK_WORDS]; count],
            pending: Vec::new(),
            left: usize::MAX,
            writes: 0,
        }
    }

    fn step(&mut self) -> Result<(), DiskError> {
        self.left = self.left.checked_sub(1).ok_or(DiskError)?;
        Ok(())
    }

    /// Lose power: of what wasn't flushed, some blocks are there, some aren't, and
    /// one is there in part.
    fn lose_power(&mut self, random: &mut Random) {
        let torn = random.below(self.pending.len() as u64 + 1) as usize;
        for (i, (place, block)) in std::mem::take(&mut self.pending).into_iter().enumerate() {
            let words = match random.below(2) {
                _ if i == torn => random.below(65) as usize * 8,
                0 => 0,
                _ => BLOCK_WORDS,
            };
            self.blocks[place as usize][..words].copy_from_slice(&block[..words]);
        }
        self.left = usize::MAX;
    }
}

impl Disk for TestDisk {
    fn count(&self) -> u64 {
        self.blocks.len() as u64
    }

    fn read(&mut self, place: u64, block: &mut Block) -> Result<(), DiskError> {
        let written = self.pending.iter().rev().find(|(at, _)| *at == place);
        *block = written.map_or(self.blocks[place as usize], |(_, block)| *block);
        Ok(())
    }

    fn write(&mut self, place: u64, block: &Block) -> Result<(), DiskError> {
        self.step()?;
        assert!(place < self.count());
        self.pending.push((place, *block));
        self.writes += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.step()?;
        for (place, block) in self.pending.drain(..) {
            self.blocks[place as usize] = block;
        }
        Ok(())
    }
}

/// Records, each with its head and its body.
#[derive(Clone, Default, PartialEq, Debug)]
struct Model(BTreeMap<u64, (Vec<u64>, Vec<u64>)>);

impl Records for Model {
    fn next(&self, from: u64, head: &mut Vec<u64>) -> Option<(u64, &[u64])> {
        let (&number, (its_head, body)) = self.0.range(from..).next()?;
        head.extend_from_slice(its_head);
        Some((number, body))
    }
}

impl Model {
    fn words(&self) -> u64 {
        let each = |(head, body): &(Vec<u64>, Vec<u64>)| (head.len() + body.len()) as u64;
        self.0.values().map(each).sum()
    }

    /// What the records take in leaves.
    fn words_in_leaves(&self) -> usize {
        let each = |(head, body): &(Vec<u64>, Vec<u64>)| {
            let is_apart = is_apart(head.len(), body.len());
            let blocks = body.len().div_ceil(BLOCK_WORDS);
            2 + head.len() + if is_apart { 5 * blocks } else { body.len() }
        };
        self.0.values().map(each).sum()
    }

    /// Add, change or remove a few records.
    fn change(&mut self, random: &mut Random, changes: &mut Changes, next: &mut u64) {
        let count = match random.below(20) {
            0 => 200,
            n => n % 6,
        };
        for _ in 0..count {
            let is_full = self.words() > 80_000;
            let number = if random.below(2) == 0 && !is_full {
                *next += 1 + random.below(3);
                *next
            } else {
                let near = random.below(*next + 1);
                let Some((&number, _)) = self.0.range(near..).next() else {
                    continue;
                };
                number
            };
            changes.add(number);
            if is_full || random.below(6) == 0 {
                self.0.remove(&number);
                continue;
            }
            let body = match random.below(40) {
                0 => random.below(2000),
                1 => 250 + random.below(8),
                2 => 512 * random.below(3),
                _ => random.below(80),
            };
            // Now and then blocks that are the same.
            let same = random.below(4) == 0;
            let mut word = || if same { 5 } else { random.next() };
            let body: Vec<u64> = (0..body).map(|_| word()).collect();
            let head = random.below(129);
            let head = (0..head).map(|_| random.next()).collect();
            self.0.insert(number, (head, body));
        }
    }
}

fn read(volume: &Volume, disk: &mut TestDisk) -> Result<Model, Error> {
    let mut model = Model::default();
    volume.read(disk, |number, head, body| {
        let old = model.0.insert(number, (head.to_vec(), body.to_vec()));
        assert!(old.is_none());
        Ok(())
    })?;
    Ok(model)
}

/// A volume with enough records for three levels, and what `Model::change` needs
/// to go on from there.
fn grown(random: &mut Random) -> (TestDisk, Volume, Model, u64) {
    let (mut disk, mut volume) = create(COUNT);
    let (mut model, mut changes, mut next) = (Model::default(), Changes::new(), 0);
    while model.words() < 70_000 {
        model.change(random, &mut changes, &mut next);
    }
    let done = volume.commit(&mut disk, &model, &mut changes, extra(0));
    done.unwrap();
    assert_eq!(volume.levels(), 3);
    (disk, volume, model, next)
}

fn extra(words: u64) -> [u64; EXTRA_WORDS] {
    [words; EXTRA_WORDS]
}

fn create(count: usize) -> (TestDisk, Volume) {
    let mut disk = TestDisk::new(count);
    let volume = Volume::create(&mut disk, IDENTITY, extra(0)).unwrap();
    (disk, volume)
}

#[test]
fn blank_and_foreign_disks() {
    let mut disk = TestDisk::new(COUNT);
    assert_eq!(is_blank(&mut disk), Ok(true));
    assert_eq!(Volume::open(&mut disk).err(), Some(Error::NoVolume));
    for place in [0, 1, 16, 255, COUNT - 1] {
        let mut disk = TestDisk::new(COUNT);
        disk.blocks[place][511] = 1;
        assert_eq!(is_blank(&mut disk), Ok(false), "block {place}");
    }

    let (mut disk, volume) = create(COUNT);
    assert_eq!(volume.identity(), IDENTITY);
    assert_eq!(is_blank(&mut disk), Ok(false));
    disk.blocks.truncate(COUNT / 2);
    assert_eq!(Volume::open(&mut disk).err(), Some(Error::Unsupported));
}

/// Whatever is committed is read back, after opening it again too.
#[test]
fn commits_are_read_back() {
    for seed in 0..12 {
        let random = &mut Random(seed);
        let (mut disk, mut volume) = create(COUNT);
        let (mut model, mut changes, mut next) = (Model::default(), Changes::new(), 0);
        let mut most_levels = 0;
        for round in 1..230 {
            let before = model.clone();
            model.change(random, &mut changes, &mut next);
            if round == 200 {
                // Most of them go.
                let gone = |&number: &u64| number % 4 != 0;
                before.0.keys().copied().filter(gone).for_each(|number| {
                    model.0.remove(&number);
                    changes.add(number);
                });
            }
            let done = volume.commit(&mut disk, &model, &mut changes, extra(round));
            done.unwrap();
            assert!(changes.is_empty());
            if round % 7 == 0 {
                volume = Volume::open(&mut disk).unwrap();
            }
            assert_eq!(volume.extra(), &extra(round));
            assert_eq!(volume.commit_number(), round + 1);
            assert_eq!(read(&volume, &mut disk).unwrap(), model, "seed {seed}");
            most_levels = most_levels.max(volume.levels());

            // Nothing is taken that isn't used, and leaves are about half full.
            let opened = Volume::open(&mut disk).unwrap();
            assert_eq!(volume.used(), opened.used());
            let most = model.words_in_leaves() / 240 + 2;
            assert!(volume.leaves() <= most, "{} leaves", volume.leaves());

            // The commit before is whole, too.
            let mut older = disk.clone();
            older.blocks[(volume.commit_number() % 2) as usize][5] ^= 1;
            let opened = Volume::open(&mut older).unwrap();
            assert_eq!(opened.commit_number(), round);
            assert_eq!(read(&opened, &mut older).unwrap(), before);
        }
        assert_eq!(most_levels, 3);
    }
}

/// Power fails at every one of a commit's writes and flushes in turn: the volume
/// is as before the commit or as after it, never anything else, and goes on.
#[test]
fn power_fails_at_any_time() {
    let mut cuts = 0;
    for seed in 0..10 {
        let random = &mut Random(1000 + seed);
        let (mut disk, mut volume) = create(COUNT);
        let (mut model, mut changes, mut next) = (Model::default(), Changes::new(), 0);
        if seed % 2 == 1 {
            (disk, volume, model, next) = grown(random);
        }
        let mut older_model = Model::default();
        for round in 1..15 {
            let before = model.clone();
            model.change(random, &mut changes, &mut next);

            for left in 0.. {
                let mut cut = disk.clone();
                cut.left = left;
                let mut cut_volume = Volume::open(&mut cut).unwrap();
                let all = &mut all_changes();
                let done = cut_volume.commit(&mut cut, &model, all, extra(round));
                cut.lose_power(random);

                let mut opened = Volume::open(&mut cut).unwrap();
                let found = read(&opened, &mut cut).unwrap();
                let is_new = opened.extra() == &extra(round);
                assert_eq!(found, if is_new { &model } else { &before }.clone());
                assert!(is_new || done.is_err(), "a finished commit was lost");

                // Until its superblock is written over, the commit before the last
                // is whole, too.
                let last = (volume.commit_number() % 2) as usize;
                if cut.blocks[1 - last] == disk.blocks[1 - last] && round > 1 {
                    let mut older = cut.clone();
                    older.blocks[last][5] ^= 1;
                    let opened = Volume::open(&mut older).unwrap();
                    assert_eq!(read(&opened, &mut older).unwrap(), older_model);
                }

                // What is there can be built on.
                let all = &mut all_changes();
                opened.commit(&mut cut, &model, all, extra(99)).unwrap();
                assert_eq!(read(&opened, &mut cut).unwrap(), model);
                cuts += 1;
                if done.is_ok() {
                    break;
                }
            }
            let done = volume.commit(&mut disk, &model, &mut changes, extra(round));
            done.unwrap();
            older_model = before;
        }
    }
    assert!(cuts > 1000, "only {cuts} cuts");
}

fn all_changes() -> Changes {
    let mut changes = Changes::new();
    (0..1000).for_each(|number| changes.add(number));
    changes
}

/// The disk fails for a while, and the same volume commits again afterwards.
#[test]
fn a_disk_that_fails_and_recovers() {
    for seed in 0..10 {
        let random = &mut Random(2000 + seed);
        let (mut disk, mut volume, mut model, mut next) = grown(random);
        let mut changes = Changes::new();
        for round in 1..150 {
            model.change(random, &mut changes, &mut next);
            disk.left = random.below(30) as usize;
            let mut done = volume.commit(&mut disk, &model, &mut changes, extra(round));
            while done.is_err() {
                assert_eq!(done, Err(Error::Disk));
                model.change(random, &mut changes, &mut next);
                disk.left = random.below(300) as usize;
                done = volume.commit(&mut disk, &model, &mut changes, extra(round));
            }
            disk.left = usize::MAX;
            assert_eq!(read(&volume, &mut disk).unwrap(), model);
            let opened = Volume::open(&mut disk).unwrap();
            assert_eq!(read(&opened, &mut disk).unwrap(), model);
        }
    }
}

/// A block of the last commit's that changed by itself is noticed: the volume is
/// then as of the commit before, or reading it fails, but nothing wrong is read.
#[test]
fn damage_is_noticed() {
    let random = &mut Random(3000);
    let (mut disk, mut volume, mut model, mut next) = grown(random);
    let mut changes = Changes::new();
    let mut before = model.clone();
    for round in 1..10 {
        before = model.clone();
        model.change(random, &mut changes, &mut next);
        let done = volume.commit(&mut disk, &model, &mut changes, extra(round));
        done.unwrap();
    }

    let mut noticed = 0;
    for place in 0..COUNT {
        let mut damaged = disk.clone();
        let bit = random.below(64 * BLOCK_WORDS as u64);
        damaged.blocks[place][bit as usize / 64] ^= 1 << (bit % 64);
        let found = Volume::open(&mut damaged).and_then(|volume| read(&volume, &mut damaged));
        match found {
            Ok(found) if found == model => {}
            Ok(found) => {
                assert!(
                    found == before,
                    "neither commit, with block {place} damaged"
                );
                noticed += 1;
            }
            Err(error) => {
                assert_eq!(error, Error::Damaged);
                noticed += 1;
            }
        }
    }
    assert!(noticed > 100, "only {noticed} noticed");
}

/// A small change writes little, and one that is none, two flushes and the
/// superblock.
#[test]
fn only_changes_are_written() {
    let (mut disk, mut volume) = create(COUNT);
    let mut changes = Changes::new();
    let mut model = Model::default();
    for number in 1..3000 {
        model.0.insert(number, (vec![number; 8], vec![number; 20]));
        changes.add(number);
    }
    volume
        .commit(&mut disk, &model, &mut changes, extra(1))
        .unwrap();

    disk.writes = 0;
    model.0.get_mut(&1500).unwrap().1[3] = 0;
    changes.add(1500);
    volume
        .commit(&mut disk, &model, &mut changes, extra(2))
        .unwrap();
    // The leaf, the node above it, the root and the superblock.
    assert_eq!(disk.writes, 4);

    disk.writes = 0;
    let all = &mut all_changes();
    volume.commit(&mut disk, &model, all, extra(3)).unwrap();
    assert_eq!(disk.writes, 1);
}

/// A commit there is no room for changes nothing, and with less in it, the next
/// one works.
#[test]
fn a_full_disk() {
    let (mut disk, mut volume) = create(40);
    let mut changes = Changes::new();
    let mut model = Model::default();
    let mut last = Model::default();
    let error = loop {
        let number = model.0.len() as u64 + 1;
        model.0.insert(number, (vec![number], vec![number; 700]));
        changes.add(number);
        match volume.commit(&mut disk, &model, &mut changes, extra(number)) {
            Ok(()) => last = model.clone(),
            Err(error) => break error,
        }
    };
    assert_eq!(error, Error::Full);
    let opened = Volume::open(&mut disk).unwrap();
    assert_eq!(read(&opened, &mut disk).unwrap(), last);

    let number = model.0.len() as u64;
    model.0.remove(&number);
    model.0.remove(&1);
    changes.add(number);
    changes.add(1);
    volume
        .commit(&mut disk, &model, &mut changes, extra(0))
        .unwrap();
    assert_eq!(read(&volume, &mut disk).unwrap(), model);
}
