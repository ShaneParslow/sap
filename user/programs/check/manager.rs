//! The device manager (`user/programs/devices`) as check starts and stops it, for the checks
//! of devices, and for the time that others need on a machine with a watchdog.

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, Reader, ReaderOptions, SegmentArray, SingleSegmentAllocator};
use sap_interfaces::component_capnp::{DRIVER_PRIORITY, SERVICE_PRIORITY, manifest};
use sap_interfaces::rpc::{block_device, devices, ethernet_device, random, watchdog};
use sap_interfaces::{serial_capnp, watchdog_capnp};
use sap_ring::as_bytes_mut;
use sap_rpc::{Error, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::{self, OwnedSlot};
use sap_rt::{account, println};

use crate::Env;
use crate::components::check_capnp::check_bootstrap;
use crate::components::devices_capnp::devices_bootstrap;
use crate::processes::{Component, Ended, To, start, stop, wait};

/// How long a machine's watchdog waits before it resets it, in seconds: more than what check
/// does with one manager ever takes, so it means that check hangs.
const PATIENCE: u32 = 60;

/// Which drivers a device manager is given.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drivers {
    /// Those of all devices but serial ports.
    Most,
    /// Only the watchdog's.
    Watchdog,
}

impl Drivers {
    /// Whether the driver that declares `manifest` is among them.
    fn has(self, manifest: manifest::Reader) -> bool {
        let export = manifest.get_exports().expect("a driver's exports").get(0);
        match export.get_interface() {
            watchdog_capnp::watchdog::TYPE_ID => true,
            serial_capnp::serial_port::TYPE_ID => false,
            _ => self == Drivers::Most,
        }
    }
}

/// The bootstrap message of a device manager that has `drivers`, for the imports that
/// `Manager::start_with` gives it.
fn bootstrap(info: &Env, drivers: Drivers) -> capnp::Result<Vec<u8>> {
    let segments = [info.bootstrap];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let checks = reader.get_root::<check_bootstrap::Reader>()?;
    let known = checks.get_drivers()?;
    let given: Vec<manifest::Reader> = known.iter().filter(|known| drivers.has(*known)).collect();

    // It has little else than what check's has too.
    let mut words = vec![0u64; info.bootstrap.len() / size_of::<u64>() + 64];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut words));
    let mut message = Builder::new(&mut allocator);
    let mut root = message.init_root::<devices_bootstrap::Builder>();
    root.set_endpoint(0);
    root.set_machine(1);
    root.set_supervisor(2);
    root.set_log(3);
    let mut list = root.init_drivers(given.len() as u32);
    for (index, manifest) in given.into_iter().enumerate() {
        list.set_with_caveats(index as u32, manifest)?;
    }
    Ok(message.get_segments_for_output()[0].to_vec())
}

/// A device manager that runs: the capability to end it, and to call it.
pub struct Manager {
    handle: usize,
    pub devices: usize,
}

impl Manager {
    /// Start it with the drivers of all but serial ports, and have the machine's watchdog,
    /// if it has one, wait for `PATIENCE`.
    pub fn start(info: &Env) -> Self {
        Self::start_with(info, Drivers::Most)
    }

    fn start_with(info: &Env, drivers: Drivers) -> Self {
        let bootstrap = bootstrap(info, drivers).expect("the device manager's bootstrap message");
        let component = Component {
            routes: &[
                To::Serve,
                To::Passed(0),
                To::Supervisor,
                To::Client("log", "log"),
            ],
            exports: &["devices"],
            // For the drivers, of 2 MiB each.
            reservation: match drivers {
                Drivers::Most => 10 << 20,
                Drivers::Watchdog => 4 << 20,
            },
            stack_pages: 16,
            priority: SERVICE_PRIORITY,
            max_priority: DRIVER_PRIORITY,
            ..Component::new("devices", &info.devices_hash, &bootstrap)
        };
        let started = start(info, &component, &[info.machine]);
        let (handle, devices) = started.expect("start the device manager");
        let manager = Manager { handle, devices };
        if manager.watchdogs() > 0 {
            let watchdog = manager.watchdog(0).expect("the first watchdog");
            keep(&watchdog, PATIENCE);
        }
        manager
    }

    /// Run `check` while there is one, for checks that take longer than the machine's
    /// watchdog waits by itself. For those that don't use the machine's devices: no other
    /// driver runs, whose memory would come and go in check's account meanwhile.
    pub fn with<R>(info: &Env, check: impl FnOnce() -> R) -> R {
        let manager = Manager::start_with(info, Drivers::Watchdog);
        let result = check();
        manager.stop();
        result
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
    pub fn disk(&self, number: u32) -> Result<OwnedSlot, Error> {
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

    /// How many watchdogs there are.
    pub fn watchdogs(&self) -> u32 {
        let mut words = [0; 64];
        let count = devices::Client(Object::new(self.devices)).watchdogs(&mut words, |_, _| ());
        let count = count.expect("how many watchdogs");
        count.get().expect("results").get_count()
    }

    /// The watchdog with number `number`.
    pub fn watchdog(&self, number: u32) -> Result<OwnedSlot, Error> {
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
            .watchdog(&mut words, |mut params, _| params.set_number(number))?;
        let device = reply.get()?.device_slot(&reply.capabilities());
        let device = device.and_then(OwnedSlot::take);
        Ok(device.expect("a watchdog"))
    }

    /// Wait until each driver whose device uses memory by itself has all of it: until it
    /// answers a call.
    fn wait_for_memory(&self) {
        let arrives = OwnedSlot::empty().expect("a slot");
        let mut devices = devices::Client(Object {
            capability: self.devices,
            window: Window {
                space: sap_process::process_slot::CNODE,
                first: arrives.number(),
                count: 1,
            },
        });
        let mut words = [0; MAX_MESSAGE_LENGTH];

        for number in 0..self.count() {
            let disk = self.disk(number).expect("a disk");
            let about = block_device::Client(Object::new(disk.number()))
                .info(&mut words, |_, _| ())
                .map(drop);
            about.expect("about the disk");
        }
        for number in 0..self.ethernet_devices() {
            let device = {
                let reply = devices
                    .ethernet_device(&mut words, |mut params, _| params.set_number(number))
                    .expect("an Ethernet device");
                let results = reply.get().expect("results");
                let device = results.device_slot(&reply.capabilities());
                device.and_then(OwnedSlot::take).expect("its capability")
            };
            let about = ethernet_device::Client(Object::new(device.number()))
                .info(&mut words, |_, _| ())
                .map(drop);
            about.expect("about the Ethernet device");
        }
        let count = {
            let count = devices.random_devices(&mut words, |_, _| ());
            let count = count.expect("how many random devices");
            count.get().expect("results").get_count()
        };
        for number in 0..count {
            let device = {
                let reply = devices
                    .random_device(&mut words, |mut params, _| params.set_number(number))
                    .expect("a random device");
                let results = reply.get().expect("results");
                let device = results.device_slot(&reply.capabilities());
                device.and_then(OwnedSlot::take).expect("its capability")
            };
            let bytes = random::Client(Object::new(device.number()))
                .bytes(&mut words, |mut params, _| params.set_count(8))
                .map(drop);
            bytes.expect("random bytes");
        }
    }

    /// End it, and its drivers with it.
    pub fn stop(self) {
        stop(self.handle);
        assert_eq!(wait(self.handle), Ok(Ended::Stopped));
        let _ = slots::slot(self.devices).delete();
        slots::free_range(self.handle, 2);
    }
}

/// Have `watchdog` wait for `seconds` from now.
fn keep(watchdog: &OwnedSlot, seconds: u32) {
    let mut words = [0; 64];
    let mut watchdog = watchdog::Client(Object::new(watchdog.number()));
    let kept = watchdog.keep(&mut words, |mut params, _| params.set_seconds(seconds));
    kept.map(drop).expect("have the watchdog wait");
}

/// Devices keep the memory that they use by themselves when their drivers end. The next
/// drivers have it taken back before they get theirs, so the machine never has more of it in
/// use, however often drivers and device managers end.
pub fn check_memory_of_devices(info: &Env) {
    let held = [(); 4].map(|()| {
        let manager = Manager::start(info);
        manager.wait_for_memory();
        manager.stop();
        let books = account::machine_memory(info.memory_status);
        books.expect("the status").held
    });
    assert_eq!(held, [held[0]; 4], "what the machine holds");
    println!("devices have no more memory after several device managers than after one");
}
