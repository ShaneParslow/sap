//! The device manager: finds the machine's devices, starts a driver for each it
//! knows, and gives out what the drivers serve
//! (`interfaces/system/devices.capnp`).
//!
//! - `machine` has the capability to all devices, and makes from it what one
//!   driver needs: a device's registers, its interrupt, and memory for DMA.
//! - `tree` finds the board's own devices in the device tree.
//! - `virtio` finds the virtio devices there, and looks at what each is, which only
//!   the device itself says.
//! - `driver` starts a driver, through the supervisor.
//!
//! What it gives to drivers stays its own, or the machine's. So a driver that
//! fails is started again with the same, by the supervisor; and when this
//! program itself is started again, it takes everything back, resets the
//! devices, and starts over.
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

mod driver;
mod machine;
mod tree;
mod virtio;

/// Generated from the component schemas of `devices` and of the drivers
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod devices_capnp {
        include!(concat!(env!("OUT_DIR"), "/devices/devices_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod sigmastar_ethernet_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/sigmastar-ethernet/sigmastar_ethernet_capnp.rs"
        ));
    }
    #[allow(clippy::all, dead_code)]
    pub mod sigmastar_random_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/sigmastar-random/sigmastar_random_capnp.rs"
        ));
    }
    #[allow(clippy::all, dead_code)]
    pub mod virtio_block_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-block/virtio_block_capnp.rs"
        ));
    }
    #[allow(clippy::all, dead_code)]
    pub mod virtio_ethernet_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-ethernet/virtio_ethernet_capnp.rs"
        ));
    }
    #[allow(clippy::all, dead_code)]
    pub mod virtio_random_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-random/virtio_random_capnp.rs"
        ));
    }
    #[allow(clippy::all, dead_code)]
    pub mod virtio_serial_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-serial/virtio_serial_capnp.rs"
        ));
    }
    #[allow(clippy::all, dead_code)]
    pub mod watchdog_capnp {
        include!(concat!(env!("OUT_DIR"), "/watchdog/watchdog_capnp.rs"));
    }
}

use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::devices_capnp::devices_bootstrap;
use sap_interfaces::devices_capnp::devices as methods;
use sap_interfaces::rpc::devices;
use sap_interfaces::{block_capnp, ethernet_capnp, random_capnp, serial_capnp, watchdog_capnp};
use sap_process::process_slot;
use sap_rpc::{Exception, Give, Gives, Listener, NoChannels, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, print, println, startup, untyped};

use crate::driver::{Driver, Kind};
use crate::machine::Machine;
use crate::tree::Found;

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

    let block = bootstrap.get_virtio_block();
    let ethernet = bootstrap.get_virtio_ethernet();
    let serial = bootstrap.get_virtio_serial();
    let random = bootstrap.get_virtio_random();
    let watchdog = bootstrap.get_watchdog();
    let sigmastar_ethernet = bootstrap.get_sigmastar_ethernet();
    let sigmastar_random = bootstrap.get_sigmastar_random();
    // Whoever starts this may leave some out, and those devices are left alone.
    let drivers = [
        driver::block(block.expect("devices: a driver's hash")),
        driver::ethernet(ethernet.expect("devices: a driver's hash")),
        driver::serial(serial.expect("devices: a driver's hash")),
        driver::random(random.expect("devices: a driver's hash")),
        driver::sigmastar_ethernet(sigmastar_ethernet.expect("devices: a driver's hash")),
        driver::sigmastar_random(sigmastar_random.expect("devices: a driver's hash")),
    ];
    let watchdogs = driver::watchdogs(watchdog.expect("devices: a driver's hash"));
    let drivers = drivers.into_iter().chain(watchdogs);
    let drivers: Vec<Driver> = drivers.filter(Driver::is_there).collect();
    let supervisor = import(bootstrap.get_supervisor());
    let machine = import(bootstrap.get_machine());
    let mut service = Service::start(machine, supervisor, &drivers);

    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: new_reply(),
        space: process_slot::CNODE,
        // The devices it gives are the drivers' objects, not its own.
        outgoing: 0,
        // No call on it brings capabilities.
        window: Window::NONE,
    };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut NoChannels, &mut answer, |request, answer| {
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

/// The capabilities to the devices, by their numbers.
#[derive(Default)]
struct Service {
    disks: Vec<usize>,
    ethernet_devices: Vec<usize>,
    serial_ports: Vec<usize>,
    random_devices: Vec<usize>,
    watchdogs: Vec<usize>,
}

impl Service {
    /// Find the devices of the machine at `machine`, and start for each the one of
    /// `drivers` that is for its kind, with the supervisor at `supervisor`. A device that
    /// can't be had is reported and left out.
    fn start(machine: usize, supervisor: usize, drivers: &[Driver]) -> Self {
        let mut machine = Machine::open(machine).expect("devices: the machine");
        let kinds: Vec<Kind> = drivers.iter().map(|driver| driver.kind).collect();
        let mut found = virtio::devices(&mut machine, &kinds);
        found.extend(tree::devices(&mut machine, &kinds));
        let found = found.iter().filter_map(|device| {
            let driver = drivers.iter().find(|driver| driver.kind == device.kind);
            let driver = driver.expect("devices: only kinds with a driver are looked for");
            if !driver.fits(device) {
                let (name, address) = (driver.name, device.address());
                println!("the {name} at {address:#x}: not as its driver needs it");
                return None;
            }
            driver.stop(device);
            Some((driver, device))
        });
        let found: Vec<(&Driver, &Found)> = found.collect();
        // Each was reset or stopped, so nothing writes to the memory for DMA any more.
        let mut memory = machine.dma_memory().expect("devices: memory for DMA");

        let mut service = Service::default();
        for (driver, device) in found {
            let devices = service.devices(driver.interface);
            match driver.start(supervisor, &machine, &mut memory, device, devices.len()) {
                Ok(device) => devices.push(device),
                Err(error) => {
                    println!("the {} at {:#x}: {error:?}", driver.name, device.address());
                }
            }
        }
        println!(
            "{} disks, {} Ethernet devices, {} serial ports, {} random devices, {} watchdogs",
            service.disks.len(),
            service.ethernet_devices.len(),
            service.serial_ports.len(),
            service.random_devices.len(),
            service.watchdogs.len()
        );
        service
    }

    /// The devices that are served with the interface `interface`.
    fn devices(&mut self, interface: u64) -> &mut Vec<usize> {
        match interface {
            block_capnp::block_device::TYPE_ID => &mut self.disks,
            ethernet_capnp::ethernet_device::TYPE_ID => &mut self.ethernet_devices,
            serial_capnp::serial_port::TYPE_ID => &mut self.serial_ports,
            random_capnp::random::TYPE_ID => &mut self.random_devices,
            watchdog_capnp::watchdog::TYPE_ID => &mut self.watchdogs,
            _ => unreachable!("a driver of a kind of devices that this doesn't serve"),
        }
    }
}

impl devices::Server for Service {
    fn block_devices(
        &mut self,
        _: &Request,
        _: methods::block_devices_params::Reader,
        mut results: methods::block_devices_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_count(self.disks.len() as u32);
        Ok(())
    }

    fn block_device(
        &mut self,
        _: &Request,
        params: methods::block_device_params::Reader,
        mut results: methods::block_device_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let disk = numbered(&self.disks, params.get_number())?;
        results.give_device(gives, disk);
        Ok(())
    }

    fn serial_ports(
        &mut self,
        _: &Request,
        _: methods::serial_ports_params::Reader,
        mut results: methods::serial_ports_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_count(self.serial_ports.len() as u32);
        Ok(())
    }

    fn serial_port(
        &mut self,
        _: &Request,
        params: methods::serial_port_params::Reader,
        mut results: methods::serial_port_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let port = numbered(&self.serial_ports, params.get_number())?;
        results.give_port(gives, port);
        Ok(())
    }

    fn random_devices(
        &mut self,
        _: &Request,
        _: methods::random_devices_params::Reader,
        mut results: methods::random_devices_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_count(self.random_devices.len() as u32);
        Ok(())
    }

    fn random_device(
        &mut self,
        _: &Request,
        params: methods::random_device_params::Reader,
        mut results: methods::random_device_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let device = numbered(&self.random_devices, params.get_number())?;
        results.give_device(gives, device);
        Ok(())
    }

    fn ethernet_devices(
        &mut self,
        _: &Request,
        _: methods::ethernet_devices_params::Reader,
        mut results: methods::ethernet_devices_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_count(self.ethernet_devices.len() as u32);
        Ok(())
    }

    fn ethernet_device(
        &mut self,
        _: &Request,
        params: methods::ethernet_device_params::Reader,
        mut results: methods::ethernet_device_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let device = numbered(&self.ethernet_devices, params.get_number())?;
        results.give_device(gives, device);
        Ok(())
    }

    fn watchdogs(
        &mut self,
        _: &Request,
        _: methods::watchdogs_params::Reader,
        mut results: methods::watchdogs_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_count(self.watchdogs.len() as u32);
        Ok(())
    }

    fn watchdog(
        &mut self,
        _: &Request,
        params: methods::watchdog_params::Reader,
        mut results: methods::watchdog_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let device = numbered(&self.watchdogs, params.get_number())?;
        results.give_device(gives, device);
        Ok(())
    }
}

/// The device `number` of `devices`, to give.
fn numbered(devices: &[usize], number: u32) -> Result<Give, Exception> {
    let device = devices.get(number as usize);
    let device = device.ok_or_else(|| Exception::failed("no such device"))?;
    Ok(Give::copy(*device))
}
