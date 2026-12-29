//! The programs that drive devices (`Drivers`), which are known only by their manifests
//! (`interfaces/system/component.capnp`), and starting one for a device, as a component of
//! this program's (`Supervisor.start` in `interfaces/system/supervisor.capnp`): started
//! again when it fails, and ended with this program.
//!
//! A device is known by the names that a driver can say it drives: `virtio` and
//! `compatible`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use capnp::{ErrorKind, struct_list};
use sap_interfaces::component_capnp::manifest;
use sap_interfaces::device_capnp::driver_bootstrap;
use sap_interfaces::log_capnp;
use sap_interfaces::rpc::supervisor;
use sap_interfaces::supervisor_capnp::{OnEnd, component};
use sap_process::process_slot;
use sap_ring::as_bytes_mut;
use sap_rpc::{Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, slot};

/// The name of virtio devices of the kind with number `kind` (`sap_virtio::device`).
pub fn virtio(kind: u32) -> String {
    format!("virtio:{kind}")
}

/// The name of devices that the device tree says are compatible with `name`.
pub fn compatible(name: &str) -> String {
    format!("compatible:{name}")
}

/// A program that drives devices, and serves each with its first export.
pub struct Driver<'a> {
    pub name: &'a str,
    /// The id of the interface it serves the device with.
    pub interface: u64,
    /// The names of the devices it drives.
    drives: Vec<&'a str>,
    manifest: manifest::Reader<'a>,
}

impl<'a> Driver<'a> {
    /// The one that declares `manifest`.
    fn new(manifest: manifest::Reader<'a>) -> capnp::Result<Self> {
        let mut drives = Vec::new();
        for name in manifest.get_drives()? {
            drives.push(name?.to_str()?);
        }
        let export = manifest.get_exports()?.iter().next();
        let export = export.ok_or_else(|| capnp::Error::from_kind(ErrorKind::Failed))?;
        Ok(Driver {
            name: manifest.get_name()?.to_str()?,
            interface: export.get_interface(),
            drives,
            manifest,
        })
    }
}

/// All that this program can start, in the order in which they are asked.
pub struct Drivers<'a>(Vec<Driver<'a>>);

impl<'a> Drivers<'a> {
    /// Those with `manifests`.
    pub fn new(manifests: struct_list::Reader<'a, manifest::Owned>) -> capnp::Result<Self> {
        let drivers = manifests.iter().map(Driver::new);
        Ok(Drivers(drivers.collect::<capnp::Result<_>>()?))
    }

    /// The number of the driver for a device that has `names`, the most exact one first.
    pub fn for_device(&self, names: impl IntoIterator<Item = String>) -> Option<usize> {
        let mut names = names.into_iter();
        names.find_map(|name| {
            let drives = |driver: &Driver| driver.drives.contains(&name.as_str());
            self.0.iter().position(drives)
        })
    }

    /// The driver with number `number`, as `for_device` gave it.
    pub fn get(&self, number: usize) -> &Driver<'a> {
        &self.0[number]
    }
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
    /// The driver's manifest can't be read.
    Manifest(capnp::Error),
}

impl Driver<'_> {
    /// Start it with the supervisor at `supervisor`, for the device that `device` is the
    /// capability to (`crate::device`), as its instance number `number`: the capability to
    /// what it serves.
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
        let mut described = Ok(());
        let started = supervisor.start(&mut words, |mut params, gives| {
            let component = params.reborrow().init_component();
            described = self.describe(component, number);
            let mut passed = params.init_passed(1).get(0);
            passed.give_capability(gives, Give::copy(device));
        });

        let started = match described {
            Ok(()) => started.map_err(Error::Refused),
            Err(error) => Err(Error::Manifest(error)),
        };
        let device = started.and_then(|started| {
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

    /// Write into `component` instance `number` of this driver, for the device that is passed.
    fn describe(&self, mut component: component::Builder, number: usize) -> capnp::Result<()> {
        let manifest = self.manifest;
        component.set_name(format!("{}{number}", self.name));
        component.set_image_hash(manifest.get_image_hash()?);
        component.set_on_end(OnEnd::Restart);
        component.set_takes_channels(manifest.get_takes_channels());
        component.set_finishes(manifest.get_finishes());
        component.set_limits(manifest.get_limits()?)?;
        component.set_exports(manifest.get_exports()?)?;
        component.set_format(manifest.get_format());
        let mut parameters = component.reborrow().init_parameters();
        parameters.set_as(manifest.get_parameters())?;

        // As `bootstrap` numbers them.
        component.set_bootstrap(&bootstrap());
        let mut imports = component.init_imports(3);
        imports.reborrow().get(0).set_serve(());
        imports.reborrow().get(1).set_passed(0);
        let mut log = imports.get(2).init_client();
        log.set_component("log");
        log.set_name("log");
        log.set_interface(log_capnp::log::TYPE_ID);
        Ok(())
    }
}
