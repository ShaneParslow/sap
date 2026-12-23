//! The device manager: finds the machine's devices, starts a driver for each it
//! knows, and gives out what the drivers serve
//! (`interfaces/system/devices.capnp`).
//!
//! - `machine` has the capability to all devices, and makes from it what one
//!   driver needs: a device's registers, its interrupt, and memory for DMA.
//! - `virtio` finds the virtio devices in the device tree and looks at what each
//!   is, which only the device itself says.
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
mod virtio;

/// Generated from the component schemas of `devices` and `virtio-block`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod devices_capnp {
        include!(concat!(env!("OUT_DIR"), "/devices/devices_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod virtio_block_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-block/virtio_block_capnp.rs"
        ));
    }
}

use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::devices_capnp::devices_bootstrap;
use sap_interfaces::devices_capnp::devices as methods;
use sap_interfaces::rpc::devices;
use sap_process::process_slot;
use sap_rpc::{Exception, Give, Gives, Listener, NoChannels, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, print, println, startup, untyped};

use crate::driver::Drivers;
use crate::machine::Machine;

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let free = startup.free;
    runtime::start(Resources {
        cnode_radix: startup.cnode_radix,
        slots: free.start..free.end,
        memory: Memory::Account(process_slot::ACCOUNT),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<devices_bootstrap::Reader>()
        .expect("devices: bootstrap message");
    let import = |index| startup::import(startup, index).expect("devices: no such import");
    print::set_log(import(bootstrap.get_log()));

    let drivers = Drivers {
        supervisor: import(bootstrap.get_supervisor()),
        virtio_block: bootstrap
            .get_virtio_block()
            .expect("devices: the driver's hash"),
    };
    let mut service = Service {
        disks: start_disks(import(bootstrap.get_machine()), &drivers),
    };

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
    let error = listener.run(&mut [], &mut NoChannels, &mut answer, |request, answer| {
        devices::serve(&mut service, request, answer)
    });
    panic!("devices: receive: {error:?}");
}

/// Find the disks of the machine at `machine`, and start a driver for each: the
/// capabilities to them, as `BlockDevice`s. A disk that can't be had is reported
/// and left out.
fn start_disks(machine: usize, drivers: &Drivers) -> Vec<usize> {
    let mut machine = Machine::open(machine).expect("devices: the machine");
    let found = virtio::disks(&mut machine);
    // Each was reset, so nothing writes to the memory for DMA any more.
    let mut memory = machine.dma_memory().expect("devices: memory for DMA");

    let mut disks = Vec::new();
    for disk in &found {
        let started = driver::start_disk(drivers, &machine, &mut memory, disk, disks.len());
        match started {
            Ok(device) => disks.push(device),
            Err(error) => println!("the disk at {:#x}: {error:?}", disk.address),
        }
    }
    println!("{} disks", disks.len());
    disks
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

struct Service {
    /// The capabilities to the block devices, by their numbers.
    disks: Vec<usize>,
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
        let disk = self.disks.get(params.get_number() as usize);
        let disk = disk.ok_or_else(|| Exception::failed("no such device"))?;
        results.give_device(gives, Give::copy(*disk));
        Ok(())
    }
}
