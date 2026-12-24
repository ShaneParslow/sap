//! Starting a driver for a device, as a component of this program's
//! (`Supervisor.start` in `interfaces/system/supervisor.capnp`): started again
//! when it fails, and ended with this program.
//!
//! TODO: take a driver's limits and its struct from its manifest, through the
//! resolver, once a composition's exports can be had by who made it.

use alloc::format;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::component_capnp::limits;
use sap_interfaces::rpc::supervisor;
use sap_interfaces::supervisor_capnp::{OnEnd, component};
use sap_interfaces::{block_capnp, log_capnp};
use sap_process::process_slot;
use sap_ring::as_bytes_mut;
use sap_rpc::{Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, slot};

use crate::components::virtio_block_capnp::virtio_block_bootstrap;
use crate::machine::{self, DmaMemory, Machine};
use crate::virtio::Found;

/// The memory of a disk's driver, in bytes.
const MEMORY: u64 = 2 << 20;

/// How many capabilities a disk's driver is passed.
const PASSED: u32 = 4;

/// What drivers are started with.
pub struct Drivers<'a> {
    /// The capability to the supervisor.
    pub supervisor: usize,
    /// The hash of the driver of virtio block devices.
    pub virtio_block: &'a [u8],
}

/// Why a driver couldn't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the messages that say so")]
pub enum Error {
    /// The machine doesn't have what it needs.
    Machine(machine::Error),
    /// The supervisor refused, or didn't answer.
    Refused(sap_rpc::Error),
    /// It gave no capability to the disk.
    Missing,
}

impl From<machine::Error> for Error {
    fn from(error: machine::Error) -> Self {
        Error::Machine(error)
    }
}

/// Start the driver of `disk`, the one with number `number`: the capability to
/// the disk, a `BlockDevice`.
pub fn start_disk(
    drivers: &Drivers,
    machine: &Machine,
    memory: &mut DmaMemory,
    disk: &Found,
    number: usize,
) -> Result<usize, Error> {
    // As its bootstrap message numbers them, after its export.
    let passed: [usize; PASSED as usize] = [
        disk.registers.frame,
        machine.interrupt(disk.line)?,
        memory.frame()?,
        memory.frame()?,
    ];

    // The handle, to stop it or wait for its end, isn't used: it ends with this
    // program.
    const COUNT: usize = 2;
    let first = slots::alloc_range(COUNT).ok_or(machine::Error::Slots)?;
    let mut supervisor = supervisor::Client(Object {
        capability: drivers.supervisor,
        window: Window {
            space: process_slot::CNODE,
            first,
            count: COUNT,
        },
    });
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let started = supervisor.start(&mut words, |mut params, gives| {
        describe(
            params.reborrow().init_component(),
            drivers.virtio_block,
            number,
        );
        let mut list = params.init_passed(passed.len() as u32);
        for (i, cap) in passed.into_iter().enumerate() {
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

/// Write into `component` disk `number`'s driver, the program `program`, which is given
/// its `PASSED` capabilities, and serves the disk.
fn describe(mut component: component::Builder, program: &[u8], number: usize) {
    component.set_name(format!("disk{number}"));
    component.set_program(program);
    component.set_on_end(OnEnd::Restart);
    component.set_takes_channels(true);
    set_limits(component.reborrow().init_limits());

    component.set_bootstrap(&bootstrap_message());

    let mut export = component.reborrow().init_exports(1).get(0);
    export.set_name("device");
    export.set_interface(block_capnp::block_device::TYPE_ID);

    let mut imports = component.init_imports(PASSED + 2);
    imports.reborrow().get(0).set_serve(());
    for i in 0..PASSED {
        imports.reborrow().get(1 + i).set_passed(i);
    }
    let mut log = imports.get(1 + PASSED).init_client();
    log.set_component("log");
    log.set_name("log");
    log.set_interface(log_capnp::log::TYPE_ID);
}

fn set_limits(mut limits: limits::Builder) {
    limits.set_priority(255);
    limits.set_cnode_bits(8);
    limits.set_stack_pages(16);
    let mut memory = limits.init_memory();
    memory.set_reservation(MEMORY);
    memory.set_limit(MEMORY);
    memory.set_process_bits(20);
}

/// The driver's bootstrap message: which of its imports is what, in the order
/// `start_disk` gives them.
fn bootstrap_message() -> Vec<u8> {
    let mut scratch = [0u64; 16];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut root = message.init_root::<virtio_block_bootstrap::Builder>();
    root.set_endpoint(0);
    root.set_registers(1);
    root.set_interrupt(2);
    root.set_queue(3);
    root.set_buffer(4);
    root.set_log(5);
    message.get_segments_for_output()[0].to_vec()
}
