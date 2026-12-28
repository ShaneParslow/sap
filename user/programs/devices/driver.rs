//! Starting a driver for a device, as a component of this program's
//! (`Supervisor.start` in `interfaces/system/supervisor.capnp`): started again
//! when it fails, and ended with this program.
//!
//! TODO: take a driver's limits from its manifest, through the
//! resolver, once a composition's exports can be had by who made it.

use alloc::format;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::component_capnp::{DRIVER_PRIORITY, limits};
use sap_interfaces::device_capnp::driver_bootstrap;
use sap_interfaces::native_capnp;
use sap_interfaces::rpc::supervisor;
use sap_interfaces::supervisor_capnp::{OnEnd, component};
use sap_interfaces::{
    block_capnp, ethernet_capnp, log_capnp, random_capnp, serial_capnp, watchdog_capnp,
};
use sap_process::process_slot;
use sap_ring::as_bytes_mut;
use sap_rpc::{Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, slot};
use sap_virtio::device;

/// The memory of a driver, in bytes.
const MEMORY: u64 = 2 << 20;

/// A kind of devices, as far as which driver they need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Virtio devices of this kind (`sap_virtio::device`).
    Virtio(u32),
    /// Those of the board's own that the device tree says are compatible with this.
    Named(&'static str),
}

/// A program that drives one kind of devices, and serves each as its one export.
pub struct Driver<'a> {
    /// The kind, and what it is called.
    pub kind: Kind,
    pub name: &'static str,
    /// The hash of its image.
    pub image_hash: &'a [u8],
    /// The id of the interface it serves the device with, and whether on channels too.
    pub interface: u64,
    takes_channels: bool,
}

/// The driver of virtio block devices, whose image has `image_hash`.
pub fn block(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::BLOCK),
        name: "disk",
        image_hash,
        interface: block_capnp::block_device::TYPE_ID,
        takes_channels: true,
    }
}

/// The driver of virtio network devices, whose image has `image_hash`.
pub fn ethernet(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::NETWORK),
        name: "ethernet",
        image_hash,
        interface: ethernet_capnp::ethernet_device::TYPE_ID,
        takes_channels: true,
    }
}

/// The driver of virtio serial ports, whose image has `image_hash`.
pub fn serial(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::CONSOLE),
        name: "serial",
        image_hash,
        interface: serial_capnp::serial_port::TYPE_ID,
        takes_channels: true,
    }
}

/// The driver of virtio entropy devices, whose image has `image_hash`.
pub fn random(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::ENTROPY),
        name: "random",
        image_hash,
        interface: random_capnp::random::TYPE_ID,
        takes_channels: false,
    }
}

/// The driver of the Ethernet device in SigmaStar's SSD202D, whose image has `image_hash`.
pub fn sigmastar_ethernet(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Named("mstar,msc313-emac"),
        name: "ethernet",
        image_hash,
        interface: ethernet_capnp::ethernet_device::TYPE_ID,
        takes_channels: true,
    }
}

/// The driver of the random number generator in SigmaStar's SSD202D, whose image has
/// `image_hash`.
pub fn sigmastar_random(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Named("mstar,msc313-rng"),
        name: "random",
        image_hash,
        interface: random_capnp::random::TYPE_ID,
        takes_channels: false,
    }
}

/// The drivers of the boards' watchdogs, which are one program, whose image has `image_hash`:
/// it finds out whose watchdog it has.
pub fn watchdogs(image_hash: &[u8]) -> [Driver<'_>; 2] {
    let of = |compatible| Driver {
        kind: Kind::Named(compatible),
        name: "watchdog",
        image_hash,
        interface: watchdog_capnp::watchdog::TYPE_ID,
        takes_channels: true,
    };
    // Of the D1, the one that resets all of it: it has two more, for one of its processors each.
    [of("allwinner,sun20i-d1-wdt-reset"), of("mstar,msc313e-wdt")]
}

/// The bootstrap message of every driver, for the imports that `Driver::describe` gives it.
fn bootstrap() -> Vec<u8> {
    let mut scratch = [0u64; 16];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut root = message.init_root::<driver_bootstrap::Builder>();
    root.set_endpoint(0);
    root.set_device(1);
    root.set_log(2);
    message.get_segments_for_output()[0].to_vec()
}

/// Why a driver couldn't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the messages that say so")]
pub enum Error {
    /// This program has no slots left.
    Slots,
    /// The supervisor refused, or didn't answer.
    Refused(sap_rpc::Error),
    /// It gave no capability to the device.
    Missing,
}

impl Driver<'_> {
    /// Whether whoever started this program named its image.
    pub fn is_there(&self) -> bool {
        !self.image_hash.is_empty()
    }

    /// Start it with the supervisor at `supervisor`, for the device that `device` is the
    /// capability to (`crate::device`), number `number` of its kind: the capability to what
    /// it serves.
    pub fn start(&self, supervisor: usize, device: usize, number: usize) -> Result<usize, Error> {
        // The handle, to stop it or wait for its end, isn't used: it ends with this
        // program.
        const COUNT: usize = 2;
        let first = slots::alloc_range(COUNT).ok_or(Error::Slots)?;
        let mut supervisor = supervisor::Client(Object {
            capability: supervisor,
            window: Window {
                space: process_slot::CNODE,
                first,
                count: COUNT,
            },
        });
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let started = supervisor.start(&mut words, |mut params, gives| {
            let component = params.reborrow().init_component();
            self.describe(component, number);
            let mut passed = params.init_passed(1).get(0);
            passed.give_capability(gives, Give::copy(device));
        });

        let device = started.map_err(Error::Refused).and_then(|started| {
            let exports = started.get().map_err(Error::Refused)?.get_exports();
            let device = exports.map_err(|_| Error::Missing)?.iter().next();
            let arrived = device.and_then(|device| device.capability_slot(&started.capabilities()));

            let device = slots::alloc().ok_or(Error::Slots)?;
            let moved = slot(device).move_from(slot(arrived.ok_or(Error::Missing)?));
            moved.map_err(|_| Error::Missing)?;
            Ok(device)
        });
        slots::free_range(first, COUNT);
        device
    }

    /// Write into `component` this driver for the device with number `number` of its kind,
    /// which is passed.
    fn describe(&self, mut component: component::Builder, number: usize) {
        component.set_name(format!("{}{number}", self.name));
        component.set_image_hash(self.image_hash);
        component.set_on_end(OnEnd::Restart);
        component.set_takes_channels(self.takes_channels);
        set_limits(component.reborrow().init_limits());
        // With the parameters that a native program has unless it says otherwise.
        component.set_format(native_capnp::FORMAT);
        component.set_bootstrap(&bootstrap());

        let mut export = component.reborrow().init_exports(1).get(0);
        export.set_name("device");
        export.set_interface(self.interface);

        let mut imports = component.init_imports(3);
        imports.reborrow().get(0).set_serve(());
        imports.reborrow().get(1).set_passed(0);
        let mut log = imports.get(2).init_client();
        log.set_component("log");
        log.set_name("log");
        log.set_interface(log_capnp::log::TYPE_ID);
    }
}

fn set_limits(mut limits: limits::Builder) {
    limits.set_priority(DRIVER_PRIORITY);
    let mut memory = limits.init_memory();
    memory.set_reservation(MEMORY);
    memory.set_limit(MEMORY);
}
