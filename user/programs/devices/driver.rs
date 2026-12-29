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

use capnp::{ErrorKind, struct_list};
use sap_bootstrap::Message;
use sap_interfaces::component_capnp::manifest;
use sap_interfaces::log_capnp;
use sap_interfaces::rpc::supervisor;
use sap_interfaces::supervisor_capnp::{OnEnd, component};
use sap_process::process_slot;
use sap_rpc::{Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, slot};

use crate::machine::MemoryTerms;
use crate::tree::Found;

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
    /// The names of the devices it drives, and the memory for each.
    drives: Vec<&'a str>,
    memory: MemoryTerms,
    manifest: manifest::Reader<'a>,
}

impl<'a> Driver<'a> {
    /// The one that declares `manifest`.
    fn new(manifest: manifest::Reader<'a>) -> capnp::Result<Self> {
        let mut drives = Vec::new();
        for name in manifest.get_drives()? {
            drives.push(name?.to_str()?);
        }
        let memory = manifest.get_device_memory()?;
        let export = manifest.get_exports()?.iter().next();
        let export = export.ok_or_else(|| capnp::Error::from_kind(ErrorKind::Failed))?;
        Ok(Driver {
            name: manifest.get_name()?.to_str()?,
            interface: export.get_interface(),
            drives,
            memory: MemoryTerms {
                reservation: memory.get_reservation(),
                limit: memory.get_limit(),
            },
            manifest,
        })
    }
}

/// Which driver a device has.
#[derive(Clone)]
pub struct Match {
    /// The driver's number (`Drivers::get`).
    pub driver: usize,
    /// By which of the names that it drives.
    pub name: String,
    /// How much memory the driver declares for the device.
    pub memory: MemoryTerms,
}

/// All that this program can start, in the order in which they are asked.
pub struct Drivers<'a>(Vec<Driver<'a>>);

impl<'a> Drivers<'a> {
    /// Those with `manifests`.
    pub fn new(manifests: struct_list::Reader<'a, manifest::Owned>) -> capnp::Result<Self> {
        let drivers = manifests.iter().map(Driver::new);
        Ok(Drivers(drivers.collect::<capnp::Result<_>>()?))
    }

    /// The driver for a device that has `names`, the most exact one first.
    pub fn for_device(&self, names: impl IntoIterator<Item = String>) -> Option<Match> {
        let mut names = names.into_iter();
        names.find_map(|name| {
            let drives = |driver: &Driver| driver.drives.contains(&name.as_str());
            let driver = self.0.iter().position(drives)?;
            Some(Match {
                driver,
                name,
                memory: self.0[driver].memory,
            })
        })
    }

    /// The driver with number `number`, as `for_device` gave it.
    pub fn get(&self, number: usize) -> &Driver<'a> {
        &self.0[number]
    }
}

/// The most bytes of a bootstrap message: with the rest of what is said about a driver, they
/// fit a call by the kernel.
/// TODO: start one with more on a channel to the supervisor, once a driver has such settings.
const LONGEST_BOOTSTRAP: usize = 256;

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
    /// What its settings are.
    Settings(sap_bootstrap::Error),
}

impl From<capnp::Error> for Error {
    fn from(error: capnp::Error) -> Self {
        Error::Manifest(error)
    }
}

impl From<sap_bootstrap::Error> for Error {
    fn from(error: sap_bootstrap::Error) -> Self {
        Error::Settings(error)
    }
}

impl Driver<'_> {
    /// The bootstrap message for the device `found`: `settings`, a message in canonical form or
    /// nothing, with what the device tree has for those that aren't given.
    pub fn bootstrap(&self, found: &Found, settings: &[u8]) -> Result<Vec<u8>, Error> {
        let manifest = self.manifest;
        let (data, pointers) = (manifest.get_data_words(), manifest.get_pointers());
        let mut message = Message::new(data.into(), pointers.into(), settings)?;

        // As every driver's starts (`DriverBootstrap`), by the build's check; the imports are
        // those of `describe`.
        for import in 0..3 {
            message.set_number(import, import as u32)?;
        }
        message.set_text(0, &found.matched.name)?;

        for field in manifest.get_properties()? {
            let pointer = field.get_pointer().into();
            if message.has(pointer)? {
                continue;
            }
            let name = field.get_property()?.to_str().map_err(capnp::Error::from)?;
            if let Some(value) = found.node.property(name) {
                message.set_data(pointer, value)?;
            }
        }

        let message = message.into_bytes();
        if message.len() > LONGEST_BOOTSTRAP {
            return Err(Error::Settings("that are too long"));
        }
        Ok(message)
    }

    /// Start it with the supervisor at `supervisor` and with `bootstrap`, for the device that
    /// `device` is the capability to (`crate::device`), as its instance number `number`: the
    /// capability to what it serves.
    pub fn start(
        &self,
        supervisor: usize,
        bootstrap: &[u8],
        device: usize,
        number: usize,
    ) -> Result<usize, Error> {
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
            described = self.describe(component, bootstrap, number);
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

    /// Write into `component` instance `number` of this driver, which starts with `bootstrap`,
    /// for the device that is passed.
    fn describe(
        &self,
        mut component: component::Builder,
        bootstrap: &[u8],
        number: usize,
    ) -> capnp::Result<()> {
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

        component.set_bootstrap(bootstrap);
        // As `bootstrap` numbers them.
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
