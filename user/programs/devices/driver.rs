//! Starting a driver for a device, as a component of this program's
//! (`Supervisor.start` in `interfaces/system/supervisor.capnp`): started again
//! when it fails, and ended with this program.
//!
//! TODO: take a driver's limits and its struct from its manifest, through the
//! resolver, once a composition's exports can be had by who made it.

use alloc::format;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use capnp::traits::Owned;
use sap_interfaces::component_capnp::{DRIVER_PRIORITY, limits};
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
use sap_rt::address::mapped;
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, slot};
use sap_virtio::device;

use crate::components::sigmastar_ethernet_capnp::sigmastar_ethernet_bootstrap;
use crate::components::sigmastar_random_capnp::sigmastar_random_bootstrap;
use crate::components::virtio_block_capnp::virtio_block_bootstrap;
use crate::components::virtio_ethernet_capnp::virtio_ethernet_bootstrap;
use crate::components::virtio_random_capnp::virtio_random_bootstrap;
use crate::components::virtio_serial_capnp::virtio_serial_bootstrap;
use crate::components::watchdog_capnp::{Maker, watchdog_bootstrap};
use crate::machine::{self, DmaMemory, Machine};
use crate::tree::Found;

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

/// A program that drives one kind of devices. It is passed, in this order, the pages of the
/// device's registers, its interrupt if it wants that, and `pages` pages of memory for DMA;
/// imports the log; and serves the device as its one export.
pub struct Driver<'a> {
    /// The kind, and what it is called.
    pub kind: Kind,
    pub name: &'static str,
    /// The hash of its image.
    image_hash: &'a [u8],
    /// In how many places its devices have registers.
    registers: usize,
    has_interrupt: bool,
    pages: usize,
    /// The id of the interface it serves the device with, and whether on channels too.
    pub interface: u64,
    takes_channels: bool,
    /// Its bootstrap message for a device.
    bootstrap: fn(&Found) -> Vec<u8>,
    /// Stop a device that an earlier driver may have started, so that it doesn't write to
    /// memory any more, if it does and wasn't reset when it was found. Its registers are
    /// mapped where the device says.
    stop: Option<unsafe fn(&Found)>,
}

/// The driver of virtio block devices, whose image has `image_hash`.
pub fn block(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::BLOCK),
        name: "disk",
        image_hash,
        registers: 1,
        has_interrupt: true,
        pages: 2,
        interface: block_capnp::block_device::TYPE_ID,
        takes_channels: true,
        bootstrap: block_bootstrap,
        stop: None,
    }
}

/// The driver of virtio network devices, whose image has `image_hash`.
pub fn ethernet(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::NETWORK),
        name: "ethernet",
        image_hash,
        registers: 1,
        has_interrupt: true,
        pages: 7,
        interface: ethernet_capnp::ethernet_device::TYPE_ID,
        takes_channels: true,
        bootstrap: ethernet_bootstrap,
        stop: None,
    }
}

/// The driver of virtio serial ports, whose image has `image_hash`.
pub fn serial(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::CONSOLE),
        name: "serial",
        image_hash,
        registers: 1,
        has_interrupt: true,
        pages: 4,
        interface: serial_capnp::serial_port::TYPE_ID,
        takes_channels: true,
        bootstrap: serial_bootstrap,
        stop: None,
    }
}

/// The driver of virtio entropy devices, whose image has `image_hash`.
pub fn random(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Virtio(device::ENTROPY),
        name: "random",
        image_hash,
        registers: 1,
        has_interrupt: true,
        pages: 1,
        interface: random_capnp::random::TYPE_ID,
        takes_channels: false,
        bootstrap: random_bootstrap,
        stop: None,
    }
}

/// The driver of the Ethernet device in SigmaStar's SSD202D, whose image has `image_hash`.
pub fn sigmastar_ethernet(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Named("mstar,msc313-emac"),
        name: "ethernet",
        image_hash,
        registers: 2,
        has_interrupt: true,
        pages: 7,
        interface: ethernet_capnp::ethernet_device::TYPE_ID,
        takes_channels: true,
        bootstrap: sigmastar_ethernet_bootstrap,
        stop: Some(stop_sigmastar_ethernet),
    }
}

/// The driver of the random number generator in SigmaStar's SSD202D, whose image has
/// `image_hash`.
pub fn sigmastar_random(image_hash: &[u8]) -> Driver<'_> {
    Driver {
        kind: Kind::Named("mstar,msc313-rng"),
        name: "random",
        image_hash,
        registers: 1,
        has_interrupt: false,
        pages: 0,
        interface: random_capnp::random::TYPE_ID,
        takes_channels: false,
        bootstrap: sigmastar_random_bootstrap,
        stop: None,
    }
}

/// Have the Ethernet device in SigmaStar's SSD202D neither receive nor send: its control
/// register, the first in the second place, is 0.
///
/// # Safety
/// `device` must be one, with its registers mapped.
unsafe fn stop_sigmastar_ethernet(device: &Found) {
    let control = mapped::<u32>(device.registers[1].mapped());
    // SAFETY: this function's own guarantee.
    unsafe { control.write_volatile(0) };
}

/// The drivers of the boards' watchdogs, which are one program, whose image has `image_hash`:
/// it is told whose watchdog it has.
pub fn watchdogs(image_hash: &[u8]) -> [Driver<'_>; 2] {
    let of = |compatible, bootstrap| Driver {
        kind: Kind::Named(compatible),
        name: "watchdog",
        image_hash,
        registers: 1,
        has_interrupt: false,
        pages: 0,
        interface: watchdog_capnp::watchdog::TYPE_ID,
        takes_channels: true,
        bootstrap,
        stop: None,
    };
    [
        // The D1's that resets all of it: it has two more, for one of its processors each.
        of("allwinner,sun20i-d1-wdt-reset", |device| {
            watchdog_bootstrap(device, Maker::Allwinner)
        }),
        of("mstar,msc313e-wdt", |device| {
            watchdog_bootstrap(device, Maker::SigmaStar)
        }),
    ]
}

fn block_bootstrap(device: &Found) -> Vec<u8> {
    message::<virtio_block_bootstrap::Owned>(|mut root| {
        root.set_endpoint(0);
        root.set_registers(1);
        root.set_registers_offset(offset(device, 0));
        root.set_interrupt(2);
        root.set_queue(3);
        root.set_buffer(4);
        root.set_log(5);
    })
}

fn ethernet_bootstrap(device: &Found) -> Vec<u8> {
    message::<virtio_ethernet_bootstrap::Owned>(|mut root| {
        root.set_endpoint(0);
        root.set_registers(1);
        root.set_registers_offset(offset(device, 0));
        root.set_interrupt(2);
        root.set_queues(3);
        root.set_received0(4);
        root.set_received1(5);
        root.set_received2(6);
        root.set_received3(7);
        root.set_sent0(8);
        root.set_sent1(9);
        root.set_log(10);
    })
}

fn sigmastar_ethernet_bootstrap(device: &Found) -> Vec<u8> {
    message::<sigmastar_ethernet_bootstrap::Owned>(|mut root| {
        root.set_endpoint(0);
        root.set_setup(1);
        root.set_setup_offset(offset(device, 0));
        root.set_registers(2);
        root.set_registers_offset(offset(device, 1));
        root.set_interrupt(3);
        root.set_ring(4);
        root.set_received0(5);
        root.set_received1(6);
        root.set_received2(7);
        root.set_received3(8);
        root.set_sent0(9);
        root.set_sent1(10);
        root.set_log(11);
        root.set_dma_offset(device.dma_offset as u32);
        root.set_address(device.ethernet_address.as_ref().map_or(&[], |own| &own[..]));
    })
}

fn sigmastar_random_bootstrap(device: &Found) -> Vec<u8> {
    message::<sigmastar_random_bootstrap::Owned>(|mut root| {
        root.set_endpoint(0);
        root.set_registers(1);
        root.set_registers_offset(offset(device, 0));
        root.set_log(2);
    })
}

fn serial_bootstrap(device: &Found) -> Vec<u8> {
    message::<virtio_serial_bootstrap::Owned>(|mut root| {
        root.set_endpoint(0);
        root.set_registers(1);
        root.set_registers_offset(offset(device, 0));
        root.set_interrupt(2);
        root.set_events(3);
        root.set_requests(4);
        root.set_input(5);
        root.set_output(6);
        root.set_log(7);
    })
}

fn random_bootstrap(device: &Found) -> Vec<u8> {
    message::<virtio_random_bootstrap::Owned>(|mut root| {
        root.set_endpoint(0);
        root.set_registers(1);
        root.set_registers_offset(offset(device, 0));
        root.set_interrupt(2);
        root.set_queue(3);
        root.set_log(4);
    })
}

fn watchdog_bootstrap(device: &Found, maker: Maker) -> Vec<u8> {
    message::<watchdog_bootstrap::Owned>(|mut root| {
        root.set_endpoint(0);
        root.set_registers(1);
        root.set_registers_offset(offset(device, 0));
        root.set_log(2);
        root.set_maker(maker);
    })
}

/// Where registers number `number` of `device` start in their page.
fn offset(device: &Found, number: usize) -> u32 {
    device.registers[number].offset() as u32
}

/// The message whose root `build` writes.
fn message<T: Owned>(build: impl FnOnce(T::Builder<'_>)) -> Vec<u8> {
    let mut scratch = [0u64; 16];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    build(message.init_root());
    message.get_segments_for_output()[0].to_vec()
}

/// Why a driver couldn't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the messages that say so")]
pub enum Error {
    /// The machine doesn't have what it needs.
    Machine(machine::Error),
    /// The supervisor refused, or didn't answer.
    Refused(sap_rpc::Error),
    /// It gave no capability to the device.
    Missing,
}

impl From<machine::Error> for Error {
    fn from(error: machine::Error) -> Self {
        Error::Machine(error)
    }
}

impl Driver<'_> {
    /// Whether whoever started this program named its image.
    pub fn is_there(&self) -> bool {
        !self.image_hash.is_empty()
    }

    /// Whether it can drive `device`, which is of its kind: whether the device tree has all
    /// that it needs to know.
    pub fn fits(&self, device: &Found) -> bool {
        device.registers.len() == self.registers && (device.line.is_some() || !self.has_interrupt)
    }

    /// Stop `device`, which fits, if it may still write to memory for an earlier driver.
    pub fn stop(&self, device: &Found) {
        if let Some(stop) = self.stop {
            // SAFETY: the registers were mapped when it was found, and stay so while it is
            // there.
            unsafe { stop(device) };
        }
    }

    /// Start it with the supervisor at `supervisor`, for `device`, which fits, number `number`
    /// of its kind: the capability to the device.
    pub fn start(
        &self,
        supervisor: usize,
        machine: &Machine,
        memory: &mut DmaMemory,
        device: &Found,
        number: usize,
    ) -> Result<usize, Error> {
        let registers = device.registers.iter();
        let mut passed: Vec<usize> = registers.map(|registers| registers.page.frame).collect();
        if let Some(line) = device.line.filter(|_| self.has_interrupt) {
            passed.push(machine.interrupt(line)?);
        }
        for _ in 0..self.pages {
            passed.push(memory.frame()?);
        }

        // The handle, to stop it or wait for its end, isn't used: it ends with this
        // program.
        const COUNT: usize = 2;
        let first = slots::alloc_range(COUNT).ok_or(machine::Error::Slots)?;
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
            self.describe(component, device, number, passed.len() as u32);
            let mut list = params.init_passed(passed.len() as u32);
            for (i, &cap) in passed.iter().enumerate() {
                let mut entry = list.reborrow().get(i as u32);
                entry.give_capability(gives, Give::copy(cap));
            }
        });

        let device = started.map_err(Error::Refused).and_then(|started| {
            let exports = started.get().map_err(Error::Refused)?.get_exports();
            let device = exports.map_err(|_| Error::Missing)?.iter().next();
            let arrived = device.and_then(|device| device.capability_slot(&started.capabilities()));

            let device = slots::alloc().ok_or(machine::Error::Slots)?;
            let moved = slot(device).move_from(slot(arrived.ok_or(Error::Missing)?));
            moved.map_err(|_| Error::Missing)?;
            Ok(device)
        });
        slots::free_range(first, COUNT);
        device
    }

    /// Write into `component` this driver for `device`, number `number` of its kind, which
    /// is passed `passed` capabilities.
    fn describe(
        &self,
        mut component: component::Builder,
        device: &Found,
        number: usize,
        passed: u32,
    ) {
        component.set_name(format!("{}{number}", self.name));
        component.set_image_hash(self.image_hash);
        component.set_on_end(OnEnd::Restart);
        component.set_takes_channels(self.takes_channels);
        set_limits(component.reborrow().init_limits());
        // With the parameters that a native program has unless it says otherwise.
        component.set_format(native_capnp::FORMAT);
        component.set_bootstrap(&(self.bootstrap)(device));

        let mut export = component.reborrow().init_exports(1).get(0);
        export.set_name("device");
        export.set_interface(self.interface);

        let mut imports = component.init_imports(passed + 2);
        imports.reborrow().get(0).set_serve(());
        for i in 0..passed {
            imports.reborrow().get(1 + i).set_passed(i);
        }
        let mut log = imports.get(1 + passed).init_client();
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
