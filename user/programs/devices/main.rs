//! The device manager: finds the machine's devices, starts a driver for each it
//! knows, and gives out what the drivers serve
//! (`interfaces/system/devices.capnp`).
//!
//! - `machine` has the capability to all devices, and makes from it what one
//!   driver needs: a device's registers, its interrupt, and memory for DMA.
//! - `device` serves that to the driver, when it asks (`interfaces/system/device.capnp`).
//! - `tree` finds the board's own devices in the device tree.
//! - `virtio` finds the virtio devices there, and looks at what each is, which only
//!   the device itself says.
//! - `settings` has what drivers get for single devices from whoever started this.
//! - `driver` knows which program drives what, and starts one, through the supervisor.
//!
//! What it gives to drivers stays its own, or the machine's. So a driver that
//! fails is started again by the supervisor, and gets the same when it asks. When
//! this program itself is started again, it takes everything back and starts over,
//! but for the memory that devices have: their new drivers reset them first.
//!
//! TODO: hear of a driver that keeps failing, which the supervisor gives up on:
//! its device is still given out, and calls on it fail.
//! TODO: the disk of the D1, and buses to find devices on (PCI).

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod device;
mod driver;
mod machine;
mod settings;
mod tree;
mod virtio;

/// Generated from the component schema of `devices`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod devices_capnp {
        include!(concat!(env!("OUT_DIR"), "/devices/devices_capnp.rs"));
    }
}

use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::devices_capnp::devices_bootstrap;
use sap_interfaces::devices_capnp::devices as methods;
use sap_interfaces::rpc::{self, devices};
use sap_process::process_slot;
use sap_rpc::{Exception, Give, Gives, Listener, NoChannels, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, print, println, startup, untyped};

use crate::device::Devices;
use crate::driver::Drivers;
use crate::machine::Machine;
use crate::settings::Settings;
use crate::tree::Found;

/// How many devices of one kind fit an answer by the kernel, two to a word, with room for
/// what else is in it.
/// TODO: list more in parts, for a machine that has so many.
const MOST_LISTED: usize = MAX_MESSAGE_LENGTH;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<devices_bootstrap::Reader>()
        .expect("devices: bootstrap message");
    let import = |index| startup::import(startup, index).expect("devices: no such import");
    print::set_log(import(bootstrap.get_log()));

    // Whoever starts this may leave some out, and those devices are left alone.
    let drivers = bootstrap.get_drivers().and_then(Drivers::new);
    let drivers = drivers.expect("devices: the drivers' manifests");
    let supervisor = import(bootstrap.get_supervisor());
    let machine = import(bootstrap.get_machine());
    let endpoint = import(bootstrap.get_endpoint());

    let mut devices = find(machine, &drivers);
    let settings = bootstrap.get_settings().and_then(Settings::new);
    let settings = settings.expect("devices: the settings of devices");
    settings.report_unknown(&devices);
    let mut service = Service::start(&devices, endpoint, supervisor, &drivers, &settings);

    let listener = Listener {
        endpoint,
        reply: new_reply(),
        space: process_slot::CNODE,
        // The devices it gives are the drivers' objects, not its own.
        outgoing: 0,
        // No call on it brings capabilities.
        window: Window::NONE,
    };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut NoChannels, &mut answer, |request, answer| {
        if let Some(mut called) = devices.called(request.badge) {
            return rpc::device::serve(&mut called, request, answer);
        }
        devices::serve(&mut service, request, answer)
    });
    panic!("devices: receive: {error:?}");
}

/// A new reply object, from a page of the program's account.
fn new_reply() -> usize {
    let page = slots::alloc().expect("devices: a slot");
    account::allocate(process_slot::ACCOUNT, 12, slot(page))
        .expect("devices: a page of its account");

    let reply = slots::alloc().expect("devices: a slot");
    untyped::retype(page, object::REPLY, 0, slot(reply), 1).expect("devices: reply object");
    reply
}

/// The devices of the machine at `machine` that one of `drivers` is for. One that can't be had
/// is reported and left out.
fn find(machine: usize, drivers: &Drivers) -> Devices {
    let mut machine = Machine::open(machine).expect("devices: the machine");
    let mut found = virtio::devices(&mut machine, drivers);
    found.extend(tree::devices(&mut machine, drivers));
    Devices::new(machine, found)
}

/// A device that is given out: what its driver serves.
struct Served {
    /// The id of the interface that it has.
    interface: u64,
    capability: usize,
}

/// All of them, by their numbers.
struct Service(Vec<Served>);

impl Service {
    /// Start for each of `devices` the one of `drivers` that is for it, with its `settings`
    /// and the supervisor at `supervisor`. A driver calls its device, by a capability to
    /// `endpoint`, and waits until this program listens there. A device whose driver can't be
    /// started is reported and left out.
    fn start(
        devices: &Devices,
        endpoint: usize,
        supervisor: usize,
        drivers: &Drivers,
        settings: &Settings,
    ) -> Self {
        let mut served = Vec::new();
        for (number, device) in devices.found().iter().enumerate() {
            let driver = drivers.get(device.matched.driver);
            let capability = devices.capability(endpoint, number);
            let capability = capability.expect("devices: a capability for a driver");

            // Among the devices that have the same driver.
            let earlier = &devices.found()[..number];
            let has_same = |other: &&Found| other.matched.driver == device.matched.driver;
            let instance = earlier.iter().filter(has_same).count();

            let started = settings.of(device).and_then(|settings| {
                let bootstrap = driver.bootstrap(device, &settings)?;
                driver.start(supervisor, &bootstrap, capability, instance)
            });
            let path = device.node.path();
            match started {
                Ok(capability) => {
                    println!("{}{instance} drives {path}", driver.name);
                    served.push(Served {
                        interface: driver.interface,
                        capability,
                    });
                }
                Err(error) => println!("{} for {path}: {error:?}", driver.name),
            }
        }
        Service(served)
    }
}

impl devices::Server for Service {
    fn list(
        &mut self,
        _: &Request,
        params: methods::list_params::Reader,
        results: methods::list_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let interface = params.get_interface();
        let numbered = self.0.iter().enumerate();
        let numbers = numbered.filter(|(_, served)| served.interface == interface);
        let numbers: Vec<usize> = numbers.map(|(number, _)| number).collect();
        if numbers.len() > MOST_LISTED {
            return Err(Exception::failed("more devices than fit an answer"));
        }

        let mut list = results.init_devices(numbers.len() as u32);
        for (index, number) in numbers.into_iter().enumerate() {
            list.set(index as u32, number as u32);
        }
        Ok(())
    }

    fn open(
        &mut self,
        _: &Request,
        params: methods::open_params::Reader,
        mut results: methods::open_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let device = self.0.get(params.get_device() as usize);
        let device = device.ok_or_else(|| Exception::failed("no such device"))?;
        results.give_device(gives, Give::copy(device.capability));
        Ok(())
    }
}
