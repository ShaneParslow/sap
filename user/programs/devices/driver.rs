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
use sap_interfaces::methods::supervisor;
use sap_interfaces::supervisor_capnp::supervisor::start_params;
use sap_interfaces::supervisor_capnp::{OnEnd, Status};
use sap_interfaces::{block_capnp, log_capnp, words};
use sap_ring::as_bytes_mut;
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::{self, Give};
use sap_rt::slots::{self, slot};
use sap_rt::sys;

use crate::components::virtio_block_capnp::virtio_block_bootstrap;
use crate::machine::{self, DmaMemory, Machine};
use crate::virtio::Found;

/// The memory of a disk's driver, in bytes.
const MEMORY: u64 = 2 << 20;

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
    /// The supervisor said this (`Status`), or didn't answer.
    Refused(Option<Status>),
    Kernel(sys::Error),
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
    let passed = [
        disk.registers.frame,
        machine.interrupt(disk.line)?,
        memory.frame()?,
        memory.frame()?,
    ];

    let mut scratch = [0u64; MAX_MESSAGE_LENGTH];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut component = message
        .init_root::<start_params::Builder>()
        .init_component();
    component.set_name(format!("disk{number}"));
    component.set_program(drivers.virtio_block);
    component.set_on_end(OnEnd::Restart);
    set_limits(component.reborrow().init_limits());

    component.set_bootstrap(&bootstrap_message());

    let mut export = component.reborrow().init_exports(1).get(0);
    export.set_name("device");
    export.set_interface(block_capnp::block_device::TYPE_ID);
    export.set_takes_channels(true);

    let mut imports = component.init_imports(passed.len() as u32 + 2);
    imports.reborrow().get(0).set_serve("device");
    for i in 0..passed.len() as u32 {
        imports.reborrow().get(1 + i).set_passed(i);
    }
    let mut log = imports.get(1 + passed.len() as u32).init_client();
    log.set_component("log");
    log.set_name("log");
    log.set_interface(log_capnp::log::TYPE_ID);

    let mut out = [0usize; MAX_MESSAGE_LENGTH];
    let length = words::pack(&message, &mut out).expect("devices: a component fits a message");
    call_start(drivers.supervisor, &out[..length], passed)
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

/// Call `Supervisor.start` with the component in `words`, passing copies of
/// `passed`: the capability to the component's one export.
fn call_start(supervisor: usize, words: &[usize], passed: [usize; 4]) -> Result<usize, Error> {
    let handle = slots::alloc_range(2).ok_or(machine::Error::Slots)?;
    let (window, count) = endpoint::receive_window();
    endpoint::set_receive_window(slot(handle), 2);
    let gives = passed.map(Give::copy);
    let reply = endpoint::call(supervisor, supervisor::START, words, &gives, &mut []);
    endpoint::set_receive_window(window, count);

    let label = reply.map_err(Error::Kernel)?.info.label();
    match u16::try_from(label).map(Status::try_from) {
        // The handle, to stop it or wait for its end, isn't used: it ends with
        // this program.
        Ok(Ok(Status::Ok)) => Ok(handle + 1),
        Ok(Ok(status)) => Err(Error::Refused(Some(status))),
        _ => Err(Error::Refused(None)),
    }
}
