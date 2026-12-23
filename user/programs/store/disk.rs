//! The disk that a store is on, as the blocks of a volume (`sap_volume::Disk`), by
//! calls to its driver (`BlockDevice`) on a channel.
//!
//! If the driver is started again, calls on the channel fail, and what the store was
//! doing starts over, with a new channel.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ptr::NonNull;

use sap_interfaces::rpc::{block_device, devices};
use sap_ring::{as_bytes, as_bytes_mut};
use sap_rpc::{Connection, Error, Give, Import, Object, Stash, Window};
use sap_rt::channels::{MAX_ANSWER, Room};
use sap_rt::slots::{self, OwnedSlot};
use sap_volume::{BLOCK_WORDS, Block, DiskError};

/// Where the channel is mapped: addresses nothing else here uses.
const CHANNEL: usize = 0x3e_0000_0000;

/// For the longest call and answer.
const WORDS: usize = MAX_ANSWER + 32;

const BLOCK_SIZE: usize = size_of::<Block>();

/// A disk that a volume can be on.
pub struct Device {
    /// The capability to it, a `BlockDevice`.
    capability: OwnedSlot,
    /// The size of its own blocks, and how many it reads or writes in one call.
    block_size: usize,
    at_once: usize,
    /// How many blocks of a volume it has.
    count: u64,
}

/// How many disks the device manager at `devices` has.
pub fn count(devices: usize) -> Result<u32, Error> {
    let mut words = [0; 64];
    let reply = devices::Client(Object::new(devices)).block_devices(&mut words, |_, _| ())?;
    Ok(reply.get()?.get_count())
}

impl Device {
    /// The disk `number` of the device manager at `devices`; none if it isn't one
    /// that a volume can be on.
    pub fn new(devices: usize, number: u32) -> Result<Option<Self>, Error> {
        let arrives = OwnedSlot::empty().ok_or(Error::Malformed)?;
        let object = Object {
            capability: devices,
            window: Window {
                space: sap_process::process_slot::CNODE,
                first: arrives.number(),
                count: 1,
            },
        };
        let mut words = [0; 64];
        let reply = devices::Client(object)
            .block_device(&mut words, |mut params, _| params.set_number(number))?;
        let device = reply.get()?.device_slot(&reply.capabilities());
        let capability = device.and_then(OwnedSlot::take).ok_or(Error::Malformed)?;
        drop(reply);

        let object = Object::new(capability.number());
        let about = block_device::Client(object).info(&mut words, |_, _| ())?;
        let about = about.get()?;
        let block_size = about.get_block_size() as usize;
        let is_usable = block_size.is_power_of_two()
            && (size_of::<u64>()..=BLOCK_SIZE).contains(&block_size)
            && about.get_max_count() > 0
            && !about.get_read_only();
        Ok(is_usable.then(|| Device {
            capability,
            block_size,
            at_once: (about.get_max_count() as usize).min(BLOCK_SIZE / block_size),
            count: about.get_count() / (BLOCK_SIZE / block_size) as u64,
        }))
    }
}

impl Device {
    /// Ask the driver something, for the time that takes.
    pub fn ask(&self) {
        let mut words = [0; 64];
        let object = Object::new(self.capability.number());
        let _ = block_device::Client(object).info(&mut words, |_, _| ());
    }
}

/// The channel to the driver of a disk, there from the first time it is used to
/// the first time something fails: the driver may have been started again, and a
/// new channel is to that one.
pub struct Channel {
    /// Both are there for as long as the program runs.
    room: &'static Room,
    buffer: NonNull<[u64]>,
    /// The connection over it, which has the only reference to `buffer`, and the
    /// disk on it.
    opened: Option<(Connection<'static>, Import)>,
    /// For the messages of a call.
    words: Vec<u64>,
}

impl Channel {
    pub fn new() -> Self {
        let first = slots::alloc_range(Room::slots(1)).expect("store: slots");
        let room = Room::new(first, CHANNEL, 1).expect("store: room for a channel");
        Channel {
            room: Box::leak(Box::new(room)),
            buffer: NonNull::from(Box::leak(vec![0; WORDS].into_boxed_slice())),
            opened: None,
            words: vec![0; WORDS],
        }
    }

    /// Have `run` use `device`, which has to be the same as long as nothing fails.
    pub fn with<R>(
        &mut self,
        device: &Device,
        run: impl FnOnce(&mut Disk<'_>) -> Result<R, sap_volume::Error>,
    ) -> Result<R, sap_volume::Error> {
        if self.opened.is_none() {
            self.open(device.capability.number())
                .map_err(|_| sap_volume::Error::Disk)?;
        }
        let (connection, object) = self.opened.as_mut().ok_or(sap_volume::Error::Disk)?;
        let done = run(&mut Disk {
            device,
            connection,
            object,
            words: &mut self.words,
        });
        if done.is_err() {
            self.close();
        }
        done
    }

    /// Open it, to the disk whose capability is in slot `disk`.
    fn open(&mut self, disk: usize) -> Result<(), Error> {
        self.close();
        // SAFETY: memory that is there for good, and the last reference made here
        // went with the connection that had it.
        let buffer = unsafe { self.buffer.as_mut() };
        let opened = self.room.open(0, disk, buffer);
        let opened = opened.map_err(|_| Error::Closed)?;
        let mut connection = opened.connect(Window::NONE, Stash::none());
        let object = connection.adopt(Give::copy(disk), &mut self.words)?;
        self.opened = Some((connection, object));
        Ok(())
    }

    /// Give the channel back.
    pub fn close(&mut self) {
        self.opened = None;
    }
}

/// A disk with a channel to its driver.
pub struct Disk<'a> {
    device: &'a Device,
    connection: &'a mut Connection<'static>,
    /// The disk, on the connection.
    object: &'a Import,
    words: &'a mut [u64],
}

impl Disk<'_> {
    /// The parts that a volume's block at `place` is read or written in: the bytes
    /// of each, and the number of its first block on the device.
    fn parts(&self, place: u64) -> impl Iterator<Item = (core::ops::Range<usize>, u64)> + use<> {
        let Device {
            block_size,
            at_once,
            ..
        } = *self.device;
        let first = place * (BLOCK_SIZE / block_size) as u64;
        let len = at_once * block_size;
        (0..BLOCK_SIZE).step_by(len).map(move |start| {
            let end = (start + len).min(BLOCK_SIZE);
            (start..end, first + (start / block_size) as u64)
        })
    }
}

impl sap_volume::Disk for Disk<'_> {
    fn count(&self) -> u64 {
        self.device.count
    }

    fn read(&mut self, place: u64, block: &mut [u64; BLOCK_WORDS]) -> Result<(), DiskError> {
        let bytes = as_bytes_mut(block);
        for (part, first) in self.parts(place) {
            let count = (part.len() / self.device.block_size) as u32;
            let mut client = block_device::Client(self.connection.object(self.object));
            let reply = client.read(self.words, |mut params, _| {
                params.set_first(first);
                params.set_count(count);
            });
            let reply = reply.map_err(|_| DiskError)?;
            let results = reply.get().map_err(|_| DiskError)?;
            let data = results.get_data().map_err(|_| DiskError)?;
            if data.len() != part.len() {
                return Err(DiskError);
            }
            bytes[part].copy_from_slice(data);
        }
        Ok(())
    }

    fn write(&mut self, place: u64, block: &[u64; BLOCK_WORDS]) -> Result<(), DiskError> {
        for (part, first) in self.parts(place) {
            let mut client = block_device::Client(self.connection.object(self.object));
            let written = client.write(self.words, |mut params, _| {
                params.set_first(first);
                params.set_data(&as_bytes(block)[part]);
            });
            written.map(drop).map_err(|_| DiskError)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        let mut client = block_device::Client(self.connection.object(self.object));
        let flushed = client.flush(self.words, |_, _| ());
        flushed.map(drop).map_err(|_| DiskError)
    }
}
