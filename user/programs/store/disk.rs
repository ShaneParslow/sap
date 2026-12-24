//! The disk that a store is on, as the blocks of a volume (`sap_volume::Disk`), by
//! calls to its driver (`BlockDevice`) on a channel.
//!
//! If the driver is started again, calls on the channel fail, and what the store was
//! doing starts over, with a new channel.

use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::rpc::{block_device, devices};
use sap_ring::{as_bytes, as_bytes_mut};
use sap_rpc::{Connection, Error, Give, Import, Object, Window};
use sap_rt::channels::{MAX_ANSWER, ToServer};
use sap_rt::slots::OwnedSlot;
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
    driver: ToServer,
    /// The disk on it, if it is open.
    disk: Option<Import>,
    /// For the messages of a call.
    words: Vec<u64>,
}

impl Channel {
    pub fn new() -> Self {
        let driver = ToServer::new(CHANNEL, Window::NONE);
        Channel {
            driver: driver.expect("store: room for a channel"),
            disk: None,
            words: vec![0; WORDS],
        }
    }

    /// Have `run` use `device`, which has to be the same as long as nothing fails.
    pub fn with<R>(
        &mut self,
        device: &Device,
        run: impl FnOnce(&mut Disk<'_, '_>) -> Result<R, sap_volume::Error>,
    ) -> Result<R, sap_volume::Error> {
        if self.disk.is_none() {
            self.open(device.capability.number())
                .map_err(|_| sap_volume::Error::Disk)?;
        }
        let object = self.disk.as_ref().ok_or(sap_volume::Error::Disk)?;
        let words = &mut self.words;
        let done = self.driver.with(|connection| {
            run(&mut Disk {
                device,
                connection,
                object,
                words,
            })
        });
        let done = done.ok_or(sap_volume::Error::Disk)?;
        if done.is_err() {
            self.close();
        }
        done
    }

    /// Open it, to the disk whose capability is in slot `disk`.
    fn open(&mut self, disk: usize) -> Result<(), Error> {
        self.close();
        self.driver.open(disk).map_err(|_| Error::Closed)?;
        let words = &mut self.words;
        let adopted = self
            .driver
            .with(|connection| connection.adopt(Give::copy(disk), words));
        self.disk = Some(adopted.ok_or(Error::Closed)??);
        Ok(())
    }

    /// Give the channel back.
    pub fn close(&mut self) {
        self.disk = None;
        self.driver.close();
    }
}

/// A disk with a channel to its driver.
pub struct Disk<'a, 'c> {
    device: &'a Device,
    connection: &'a mut Connection<'c>,
    /// The disk, on the connection.
    object: &'a Import,
    words: &'a mut [u64],
}

impl Disk<'_, '_> {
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

impl sap_volume::Disk for Disk<'_, '_> {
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
