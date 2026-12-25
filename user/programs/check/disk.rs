//! The device manager (`user/programs/devices`) and its driver of virtio block
//! devices, on the machine's first disk: reading and writing, calls that must
//! fail, and stopping it all at any time and starting it again.
//!
//! Check starts the manager itself, to be able to stop it. What was on the disk
//! is there afterwards.

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::rpc::{block_device, devices};
use sap_ring::as_bytes_mut;
use sap_rpc::{Caller, Error, Kind, Object, Window};
use sap_rt::channels::MAX_ANSWER;
use sap_rt::slots::OwnedSlot;
use sap_rt::{account, println, slots};

use crate::Env;
use crate::channels::{microseconds, time, with_channel};
use crate::components::devices_capnp::devices_bootstrap;
use crate::processes::{Component, Ended, To, start, stop, wait};
use crate::store::is_refused;

/// For the longest call and answer.
const WORDS: usize = MAX_ANSWER + 32;
/// The size of a block, which check counts on.
const BLOCK: usize = 512;
/// The longest that a call may take on average, in tenths of a microsecond: half
/// a tick of the kernel's timer, and many times what one takes. A driver that is
/// woken at the next tick, not by its interrupt, takes longer.
const LONGEST: u64 = 50_000;
/// What `on_channel` leaves on the disk.
const CHANNEL_SEED: u64 = 100;

/// A device manager that runs, with the drivers of all but serial ports: the
/// capability to end it, and to call it.
pub struct Manager {
    handle: usize,
    pub devices: usize,
}

impl Manager {
    pub fn start(info: &Env) -> Self {
        let mut scratch = [0u64; 32];
        let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
        let mut message = Builder::new(&mut allocator);
        let mut root = message.init_root::<devices_bootstrap::Builder>();
        root.set_endpoint(0);
        root.set_machine(1);
        root.set_supervisor(2);
        root.set_log(3);
        root.set_virtio_block(&info.virtio_block_hash);
        root.set_virtio_random(&info.virtio_random_hash);
        root.set_virtio_ethernet(&info.virtio_ethernet_hash);

        let bootstrap = message.get_segments_for_output()[0].to_vec();
        let component = Component {
            routes: &[
                To::Serve,
                To::Passed(0),
                To::Supervisor,
                To::Client("log", "log"),
            ],
            exports: &["devices"],
            reservation: 10 << 20,
            stack_pages: 16,
            ..Component::new("devices", &info.devices_hash, &bootstrap)
        };
        let started = start(info, &component, &[info.machine]);
        let (handle, devices) = started.expect("start the device manager");
        Manager { handle, devices }
    }

    /// How many disks there are.
    pub fn count(&self) -> u32 {
        let mut words = [0; 64];
        let count = devices::Client(Object::new(self.devices)).block_devices(&mut words, |_, _| ());
        let count = count.expect("how many disks");
        count.get().expect("results").get_count()
    }

    /// How many Ethernet devices there are.
    pub fn ethernet_devices(&self) -> u32 {
        let mut words = [0; 64];
        let mut devices = devices::Client(Object::new(self.devices));
        let count = devices.ethernet_devices(&mut words, |_, _| ());
        let count = count.expect("how many Ethernet devices");
        count.get().expect("results").get_count()
    }

    /// The disk with number `number`.
    fn disk(&self, number: u32) -> Result<OwnedSlot, Error> {
        let arrives = OwnedSlot::empty().expect("a slot");
        let window = Window {
            space: sap_process::process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        };
        let object = Object {
            capability: self.devices,
            window,
        };
        let mut words = [0; 64];
        let reply = devices::Client(object)
            .block_device(&mut words, |mut params, _| params.set_number(number))?;
        let device = reply.get()?.device_slot(&reply.capabilities());
        let device = device.and_then(OwnedSlot::take);
        Ok(device.expect("a disk"))
    }

    /// End it, and its drivers with it.
    pub fn stop(self) {
        stop(self.handle);
        assert_eq!(wait(self.handle), Ok(Ended::Stopped));
        let _ = slots::slot(self.devices).delete();
        slots::free_range(self.handle, 2);
    }
}

/// Read `count` blocks from `first` on.
fn read(disk: impl Caller, words: &mut [u64], first: u64, count: u32) -> Result<Vec<u8>, Error> {
    let reply = block_device::Client(disk).read(words, |mut params, _| {
        params.set_first(first);
        params.set_count(count);
    })?;
    Ok(reply.get()?.get_data().expect("results").to_vec())
}

fn write(disk: impl Caller, words: &mut [u64], first: u64, data: &[u8]) -> Result<(), Error> {
    let reply = block_device::Client(disk).write(words, |mut params, _| {
        params.set_first(first);
        params.set_data(data);
    });
    reply.map(drop)
}

fn flush(disk: impl Caller, words: &mut [u64]) {
    let reply = block_device::Client(disk).flush(words, |_, _| ());
    reply.map(drop).expect("flush");
}

/// `count` blocks that differ from each other and by `seed`.
fn blocks(seed: u64, count: usize) -> Vec<u8> {
    let words = (0..count * BLOCK / 8).map(|i| sap_interfaces::echo::pattern(seed, i));
    words.flat_map(u64::to_le_bytes).collect()
}

/// That a call was refused, and the driver lives.
fn refused<T>(what: &str, result: Result<T, Error>) {
    assert!(is_refused(result, Kind::Failed), "{what}");
}

pub fn check_disk(info: &Env) {
    let manager = Manager::start(info);
    let count = manager.count();
    refused("a disk there isn't", manager.disk(count));
    if count == 0 {
        manager.stop();
        println!("missing device: a disk");
        return;
    }

    let mut words = vec![0; WORDS];
    let disk = manager.disk(0).expect("the first disk");
    let object = || Object::new(disk.number());
    let (size, max) = {
        let about = block_device::Client(object()).info(&mut words, |_, _| ());
        let about = about.expect("about the disk");
        let about = about.get().expect("results");
        assert_eq!(about.get_block_size() as usize, BLOCK);
        assert!(!about.get_read_only(), "a disk to write to");
        (about.get_count(), about.get_max_count())
    };

    // What check writes over: the last blocks, a call's worth.
    let first = size - u64::from(max);
    let saved: Vec<Vec<u8>> = (first..size)
        .map(|block| read(object(), &mut words, block, 1).expect("read"))
        .collect();
    by_kernel(object, &mut words, first, size);
    on_channel(info, disk.number(), first, max);
    drop(disk);
    manager.stop();

    // Whatever they were doing, another manager and driver take over; and
    // nothing of them is left.
    let mut used = [0; 3];
    for (round, used) in used.iter_mut().enumerate() {
        let manager = Manager::start(info);
        let disk = manager.disk(0).expect("the disk");
        stopped_while_writing(disk.number(), first, round as u64, max);
        manager.stop();
        let gone = read(Object::new(disk.number()), &mut words, first, 1);
        assert!(gone.is_err(), "a disk without a driver");
        drop(disk);
        *used = account::usage(info.account).expect("usage").used;
    }
    assert_eq!(used[1], used[2], "a manager leaves nothing behind");

    let manager = Manager::start(info);
    let disk = manager.disk(0).expect("the disk");
    let object = || Object::new(disk.number());
    // Each block has what one of the writes put there, and nothing else.
    let written: Vec<_> = (0..used.len() as u64)
        .map(|seed| blocks(seed, max as usize))
        .chain([blocks(CHANNEL_SEED, max as usize)])
        .collect();
    for (i, block) in (first..size).enumerate() {
        let found = read(object(), &mut words, block, 1).expect("read");
        let place = i * BLOCK..(i + 1) * BLOCK;
        let is_whole = written.iter().any(|data| data[place.clone()] == found);
        assert!(is_whole, "block {i} after drivers were stopped");
    }
    for (block, data) in (first..size).zip(&saved) {
        write(object(), &mut words, block, data).expect("put it back");
    }
    flush(object(), &mut words);
    drop(disk);
    manager.stop();
    println!("a disk keeps what is written, whatever becomes of its driver");
}

/// Calls through the kernel, a block each, and those that can't be done.
fn by_kernel(disk: impl Fn() -> Object, words: &mut [u64], first: u64, size: u64) {
    let data = blocks(1, 2);
    let (one, other) = data.split_at(BLOCK);
    write(disk(), words, first, one).expect("write a block");
    write(disk(), words, first + 1, other).expect("write another");
    assert!(read(disk(), words, first, 1).expect("read") == one);
    assert!(read(disk(), words, first + 1, 1).expect("read") == other);
    flush(disk(), words);

    refused("a block past the end", read(disk(), words, size, 1));
    refused("one far past it", read(disk(), words, u64::MAX, 1));
    refused("some past it", read(disk(), words, size - 1, 2));
    refused("no blocks", read(disk(), words, first, 0));
    refused("more than fit", read(disk(), words, first, 2));
    refused("far more", read(disk(), words, 0, u32::MAX));
    refused("write past the end", write(disk(), words, size, one));
    refused("write nothing", write(disk(), words, first, &[]));
    for part in [&data[..BLOCK / 2], &data[BLOCK / 2..]] {
        refused("write a part of a block", write(disk(), words, first, part));
    }
    assert!(read(disk(), words, first, 1).expect("read") == one);
}

/// Calls on a channel, of as many blocks as one may have; and how long they take.
fn on_channel(info: &Env, disk: usize, first: u64, max: u32) {
    with_channel(disk, Window::NONE, |connection, on_disk, words| {
        let all = blocks(CHANNEL_SEED, max as usize);
        write(connection.object(on_disk), words, first, &all).expect("write");
        let found = read(connection.object(on_disk), words, first, max);
        assert!(found.expect("read") == all, "a call's worth of blocks");
        let found = read(Object::new(disk), words, first + 1, 1);
        assert!(found.expect("read") == all[BLOCK..2 * BLOCK], "one of them");
        let more = read(connection.object(on_disk), words, first - 1, max + 1);
        refused("more than a call may have", more);

        let times = [1, max].map(|count| {
            let data = &all[..count as usize * BLOCK];
            let write = time(info, |_| {
                write(connection.object(on_disk), words, first, data).expect("write");
            });
            let read = time(info, |_| {
                read(connection.object(on_disk), words, first, count).expect("read");
            });
            for took in [read, write] {
                assert!(took < LONGEST, "a call took {}", microseconds(took));
            }
            (microseconds(read), microseconds(write))
        });
        println!(
            "disk calls on a channel: read {}, write {}; {max} blocks {} and {}",
            times[0].0, times[0].1, times[1].0, times[1].1
        );
    });
}

/// Start writes, and return while they are under way.
fn stopped_while_writing(disk: usize, first: u64, seed: u64, max: u32) {
    with_channel(disk, Window::NONE, |connection, on_disk, words| {
        let data = blocks(seed, max as usize);
        for _ in 0..3 {
            let mut client = block_device::Client(connection.object(on_disk));
            let started = client.start_write(words, |mut params, _| {
                params.set_first(first);
                params.set_data(&data);
            });
            started.map(drop).expect("start a write");
        }
    });
}

/// Write `byte` all over what a store looks at first before it takes a disk for
/// blank, on the first disk of `manager`'s. It looks at the end as well, where
/// zeros are as long as there is no store.
pub fn fill(manager: &Manager, byte: u8) {
    const BLOCKS: u64 = (1 << 20) / BLOCK as u64;

    let disk = manager.disk(0).expect("the disk");
    let data = [byte; 8 * BLOCK];
    with_channel(disk.number(), Window::NONE, |connection, on_disk, words| {
        for first in (0..BLOCKS).step_by(8) {
            write(connection.object(on_disk), words, first, &data).expect("write");
        }
        flush(connection.object(on_disk), words);
    });
}

/// Whether what `fill` writes to is all `byte`.
pub fn is_filled(manager: &Manager, byte: u8) -> bool {
    let disk = manager.disk(0).expect("the disk");
    with_channel(disk.number(), Window::NONE, |connection, on_disk, words| {
        (0..256).all(|block| {
            let found = read(connection.object(on_disk), words, block * 8, 8);
            found.expect("read").iter().all(|&found| found == byte)
        })
    })
}
