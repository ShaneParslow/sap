//! Asking the device manager for devices (`interfaces/system/devices.capnp`), for programs
//! that use them: which there are of a kind, and the capability to one. Drivers, which are on
//! the other side of a device, have `sap_device`.
//!
//! A kind of device is the id of its interface, which generated code has as `TYPE_ID`
//! (`sap_interfaces::block_capnp::block_device::TYPE_ID`).

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

use sap_interfaces::rpc::devices;
use sap_process::process_slot;
use sap_rpc::{Error, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::OwnedSlot;

/// The numbers of the devices that serve `interface`, of the device manager at `manager`.
pub fn list(manager: usize, interface: u64) -> Result<Vec<u32>, Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut manager = devices::Client(Object::new(manager));
    let reply = manager.list(&mut words, |mut params, _| params.set_interface(interface))?;
    let numbers = reply.get()?.get_devices().map_err(|_| Error::Malformed)?;
    Ok(numbers.iter().collect())
}

/// The capability to device `number` of the device manager at `manager`.
pub fn open(manager: usize, number: u32) -> Result<OwnedSlot, Error> {
    let arrives = OwnedSlot::empty().ok_or(Error::Malformed)?;
    let mut manager = devices::Client(Object {
        capability: manager,
        window: Window {
            space: process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        },
    });

    let mut words = [0; MAX_MESSAGE_LENGTH];
    let reply = manager.open(&mut words, |mut params, _| params.set_device(number))?;
    let device = reply.get()?.device_slot(&reply.capabilities());
    device.and_then(OwnedSlot::take).ok_or(Error::Malformed)
}

/// The capability to the first device that serves `interface`, of the device manager at
/// `manager`, if there is any.
pub fn first(manager: usize, interface: u64) -> Result<Option<OwnedSlot>, Error> {
    let numbers = list(manager, interface)?;
    let first = numbers.first().map(|&number| open(manager, number));
    first.transpose()
}
