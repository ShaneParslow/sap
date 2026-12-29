//! Keeping the graph on a disk: finding the volume (`sap_volume`) it is in, reading
//! it when the store starts, and saving what changed.
//!
//! What the store needs to know besides the refs and accounts (`records`) is in
//! the volume's own words: from which number new objects get theirs, and which
//! account is the top one.

use sap_interfaces::block_capnp::block_device;
use sap_rt::timer::Alarm;
use sap_rt::{println, sys};
use sap_volume::{EXTRA_WORDS, Error, Volume, is_blank};

use crate::disk::{Channel, Device};
use crate::graph::Graph;
use crate::records;

/// How often to save, at most, unless asked to, in seconds; and how long to wait
/// at most after it failed, which is longer each time.
const INTERVAL: u64 = 1;
const LONGEST_INTERVAL: u64 = 64;

/// How many numbers new objects can get until the next time the graph is saved, and
/// with how few left it is saved to have more.
const NUMBERS: u64 = 1 << 20;
const FEW_NUMBERS: u64 = NUMBERS / 2;

/// More than there can be: a badge has no room for more (`object`).
const MAX_NUMBER: u64 = 1 << 56;

/// What part of the disk accounts may use. It has room for the last two times it
/// was saved and the next, each of which can take about twice what the accounts
/// are charged for.
const PART: u64 = 8;

/// How often to try with a driver that fails: it may have been started again.
const TRIES: usize = 3;

/// Why a store can't start with the disks there are.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the message that says so")]
pub enum NoStore {
    /// The device manager, or a disk's driver, doesn't answer.
    Devices(sap_rpc::Error),
    /// No disk has a volume, or could have been given one.
    NoVolume,
    Volume(Error),
}

/// Where the graph is saved.
pub struct Saved {
    device: Device,
    channel: Channel,
    volume: Volume,
    /// When it was last saved, or that was last tried, since the store started;
    /// and how many times that has failed since it last worked.
    last: Option<u64>,
    failed: u32,
    /// What tells the store that it is time to save, by the server's timer.
    alarm: Alarm,
    timer_hz: u64,
}

impl Saved {
    /// Find the volume among the disks of the device manager at `devices`, or make
    /// one on a blank disk if `may_make`; and the graph in it, whose lasting
    /// accounts may use `limit` bytes together. It is saved by itself by the server's timer, at
    /// `timer`.
    pub fn open(
        devices: usize,
        may_make: bool,
        limit: u64,
        timer: usize,
        timer_hz: u64,
    ) -> Result<(Self, Graph), NoStore> {
        let mut channel = Channel::new();
        let disks = sap_devices::list(devices, block_device::TYPE_ID).map_err(NoStore::Devices)?;
        let mut blank = None;
        for number in disks {
            let device = sap_devices::open(devices, number).and_then(Device::new);
            let device = device.map_err(NoStore::Devices)?;
            let Some(device) = device else {
                continue;
            };
            // The one to the disk before.
            channel.close();
            match channel.with(&device, |disk| Volume::open(disk)) {
                Ok(volume) => {
                    println!(
                        "the volume on disk {number}, saved {} time(s)",
                        volume.commit_number()
                    );
                    let mut saved = Saved::new(device, channel, volume, timer, timer_hz);
                    let graph = saved.read(limit).map_err(NoStore::Volume)?;
                    return Ok((saved, graph));
                }

                Err(Error::NoVolume) => {
                    if !may_make || blank.is_some() {
                        continue;
                    }
                    let is_blank = channel.with(&device, |disk| Ok(is_blank(disk)?));
                    if is_blank.map_err(NoStore::Volume)? {
                        blank = Some((number, device));
                    }
                }

                // Not one to pass over: it may be the one that was meant.
                Err(error) => return Err(NoStore::Volume(error)),
            }
        }

        let (number, device) = blank.ok_or(NoStore::NoVolume)?;
        println!("a new volume on disk {number}, which was blank");
        channel.close();
        let identity = new_identity(&device);
        let made = channel.with(&device, |disk| {
            Volume::create(disk, identity, [0; EXTRA_WORDS])
        });
        let volume = made.map_err(NoStore::Volume)?;
        let limit = limit.min(volume.capacity() / PART);
        let mut graph = Graph::new(limit);
        graph.end_of_numbers = graph.next;
        Ok((Saved::new(device, channel, volume, timer, timer_hz), graph))
    }

    fn new(device: Device, channel: Channel, volume: Volume, timer: usize, timer_hz: u64) -> Self {
        Saved {
            device,
            channel,
            volume,
            last: None,
            failed: 0,
            alarm: Alarm::new(timer),
            timer_hz,
        }
    }

    /// The graph in the volume.
    fn read(&mut self, limit: u64) -> Result<Graph, Error> {
        let [next, top, ..] = *self.volume.extra();
        if next > MAX_NUMBER {
            return Err(Error::Damaged);
        }
        let mut graph = Graph::empty(top, next);
        let volume = &self.volume;
        self.channel.with(&self.device, |disk| {
            volume.read(disk, |number, head, body| {
                records::add(&mut graph, number, head, body)?;
                if number == top {
                    // Its limit is the store's now, set when all are counted.
                    graph.set_limit(top, u64::MAX);
                }
                Ok(())
            })
        })?;
        records::check(&graph)?;

        let (used, _) = graph.usage(top).map_err(|_| Error::Damaged)?;
        let limit = limit.min(self.volume.capacity() / PART);
        graph.set_limit(top, limit.max(used));
        Ok(graph)
    }

    /// How much memory it takes to save the graph, about.
    pub fn memory(&self, graph: &Graph) -> usize {
        let used = graph.usage(graph.top()).map_or(0, |(used, _)| used);
        self.volume.memory(used)
    }

    /// Save the graph: what is on the disk is then what it is now.
    pub fn save(&mut self, graph: &mut Graph) -> Result<(), Error> {
        let done = self.commit(graph);
        self.tried(done)
    }

    fn commit(&mut self, graph: &mut Graph) -> Result<(), Error> {
        let mut extra = [0; EXTRA_WORDS];
        extra[0] = graph.next + NUMBERS;
        extra[1] = graph.top();
        if graph.changes.is_empty() && *self.volume.extra() == extra {
            return Ok(());
        }

        // Out while the graph is read.
        let mut changes = core::mem::take(&mut graph.changes);
        let volume = &mut self.volume;
        let mut tries = 0..TRIES;
        let done = loop {
            let done = self.channel.with(&self.device, |disk| {
                volume.commit(disk, graph, &mut changes, extra)
            });
            tries.next();
            if done != Err(Error::Disk) || tries.is_empty() {
                break done;
            }
        };
        graph.changes = changes;
        done?;
        graph.end_of_numbers = extra[0];
        Ok(())
    }

    /// Note that saving the graph was tried just now, and whether it is `done`.
    fn tried(&mut self, done: Result<(), Error>) -> Result<(), Error> {
        self.last = Some(sys::time());
        self.failed = match done {
            Ok(()) => 0,
            Err(_) => self.failed.saturating_add(1),
        };
        done
    }

    /// When to save the graph, a time that may have passed; none if that is what is
    /// on the disk. At once when the store has started: new objects need numbers
    /// that none had before, saved or not.
    fn due(&self, graph: &Graph) -> Option<u64> {
        let are_few = graph.end_of_numbers - graph.next < FEW_NUMBERS;
        if graph.changes.is_empty() && !are_few {
            return None;
        }
        let Some(last) = self.last else {
            return Some(0);
        };
        let longer = 1u64.checked_shl(self.failed).unwrap_or(u64::MAX);
        let interval = INTERVAL.saturating_mul(longer).min(LONGEST_INTERVAL);
        Some(last + interval * self.timer_hz)
    }

    /// Save the graph if it is time to, and if that fails, say so in the log;
    /// otherwise have the alarm signal when it is. `has_memory` says whether there
    /// is enough to save it.
    pub fn save_if_due(&mut self, graph: &mut Graph, has_memory: impl FnOnce() -> bool) {
        if self.due(graph).is_some_and(|due| due <= sys::time()) {
            let saved = if has_memory() {
                self.save(graph)
            } else {
                self.tried(Err(Error::OutOfMemory))
            };
            if let Err(error) = saved {
                println!("not saved: {error:?}");
            }
        }

        if let Some(due) = self.due(graph) {
            let set = self.alarm.signal_by(due);
            set.expect("store: its timer");
        }
    }
}

/// An identity for a new volume.
///
/// TODO: from a source of random numbers, once there is one: this only makes it
/// unlikely that two are the same, by the time, which a driver's answers vary.
fn new_identity(device: &Device) -> [u64; 2] {
    let mut hasher = blake3::Hasher::new();
    for _ in 0..16 {
        hasher.update(&sys::time().to_le_bytes());
        device.ask();
    }
    let hash = hasher.finalize();
    let (words, _) = hash.as_bytes().as_chunks();
    [words[0], words[1]].map(u64::from_le_bytes)
}
