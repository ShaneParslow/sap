//! Serving a device to its driver, as a `Device` (`interfaces/system/device.capnp`): what of
//! the machine (`crate::machine`) is the device's, once the driver asks for it.

use alloc::vec::Vec;

use sap_devicetree::Reach;
use sap_interfaces::device_capnp::device as methods;
use sap_interfaces::rpc::device;
use sap_rpc::{Exception, Give, Gives, Kind, MAX_CAPABILITIES, Request};
use sap_rt::abi::rights;
use sap_rt::println;
use sap_rt::slots::{self, slot};

use crate::machine::{Error, Machine, PAGE};
use crate::tree::Found;

/// The rights of a driver's capability to its device: call, which brings capabilities back.
const DRIVER_RIGHTS: usize = rights::WRITE | rights::GRANT_REPLY;

/// The devices that have a driver, for their drivers.
pub struct Devices {
    machine: Machine,
    found: Vec<Found>,
    /// Slots for the pages that an answer gives, `MAX_CAPABILITIES` of them, which are empty
    /// again once it is sent.
    pages: usize,
}

/// The badge of the capability to the device with number `number`.
fn badge(number: usize) -> u64 {
    number as u64 + 1
}

impl Devices {
    /// `found`, all of `machine`.
    pub fn new(machine: Machine, found: Vec<Found>) -> Self {
        Devices {
            machine,
            found,
            pages: slots::alloc_range(MAX_CAPABILITIES).expect("devices: slots for pages"),
        }
    }

    /// The devices, by their numbers.
    pub fn found(&self) -> &[Found] {
        &self.found
    }

    /// The capability for the driver of the device with number `number`, made from the one to
    /// this program's `endpoint`.
    pub fn capability(&self, endpoint: usize, number: usize) -> Result<usize, Error> {
        let capability = slots::alloc().ok_or(Error::Slots)?;
        slot(capability).mint_from(slot(endpoint), DRIVER_RIGHTS, badge(number))?;
        Ok(capability)
    }

    /// The device that a call with `badge` is on, if it is on one.
    pub fn called(&mut self, badge: u64) -> Option<Device<'_>> {
        let number = usize::try_from(badge.checked_sub(1)?).ok()?;
        Some(Device {
            found: self.found.get_mut(number)?,
            machine: &self.machine,
            pages: self.pages,
        })
    }
}

/// A device that its driver has called.
pub struct Device<'a> {
    found: &'a mut Found,
    machine: &'a Machine,
    /// As in `Devices`.
    pages: usize,
}

/// What to tell a driver that can't have something because of `error`, which is reported.
fn refuse(device: &Found, error: Error) -> Exception {
    println!("the device at {:#x}: {error:?}", device.address());
    match error {
        Error::Account(_) => Exception::new(Kind::Overloaded, "no more memory for the device"),
        _ => Exception::failed("the machine doesn't have it"),
    }
}

impl device::Server for Device<'_> {
    fn registers(
        &mut self,
        _: &Request,
        params: methods::registers_params::Reader,
        mut results: methods::registers_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let registers = self.found.registers.get(params.get_index() as usize);
        let registers = registers.ok_or_else(|| Exception::failed("no such registers"))?;
        results.set_offset(registers.offset() as u32);
        results.give_frame(gives, Give::copy(registers.page.frame));
        Ok(())
    }

    fn interrupt(
        &mut self,
        _: &Request,
        _: methods::interrupt_params::Reader,
        mut results: methods::interrupt_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let line = self.found.line;
        let line = line.ok_or_else(|| Exception::failed("it has no interrupt"))?;
        // The same one for the next driver: there is one for each line.
        let handler = match self.found.handler {
            Some(handler) => handler,
            None => {
                let made = self.machine.interrupt(line);
                made.map_err(|error| refuse(self.found, error))?
            }
        };
        self.found.handler = Some(handler);
        results.give_handler(gives, Give::copy(handler));
        Ok(())
    }

    fn release_memory(
        &mut self,
        _: &Request,
        _: methods::release_memory_params::Reader,
        _: methods::release_memory_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.with_memory(|memory, _| memory.release())
    }

    fn allocate(
        &mut self,
        _: &Request,
        params: methods::allocate_params::Reader,
        mut results: methods::allocate_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let count = params.get_size().div_ceil(PAGE as u64);
        if count == 0 || count > MAX_CAPABILITIES as u64 {
            return Err(Exception::failed("no memory, or too much at once"));
        }
        let count = count as usize;
        let bits = params.get_address_bits();
        let reach: Vec<Reach> = self.found.reach.clone();
        let reach = reach.into_iter().filter_map(|part| part.within(bits));
        let address = self.with_memory(|memory, pages| memory.allocate(count, reach, pages))?;

        results.set_address(address);
        results.set_coherent(self.found.is_coherent);
        let mut frames = results.init_frames(count as u32);
        for index in 0..count {
            let mut frame = frames.reborrow().get(index as u32);
            frame.give_capability(gives, Give::moved(self.pages + index));
        }
        Ok(())
    }

    fn property(
        &mut self,
        _: &Request,
        params: methods::property_params::Reader,
        mut results: methods::property_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let name = params.get_name()?.to_str();
        let name = name.map_err(|_| Exception::failed("a name that isn't text"))?;
        if let Some(value) = self.found.node.property(name) {
            if value.len() > MAX_PROPERTY {
                return Err(Exception::failed("too long for an answer"));
            }
            results.set_found(true);
            results.set_value(value);
        }
        Ok(())
    }
}

/// The longest property that fits an answer by the kernel, in bytes.
const MAX_PROPERTY: usize = 512;

impl Device<'_> {
    /// Do `with` with the memory of the device and the slots for pages, which are empty.
    fn with_memory<T>(
        &mut self,
        with: impl FnOnce(&crate::machine::DeviceMemory, usize) -> Result<T, Error>,
    ) -> Result<T, Exception> {
        for index in 0..MAX_CAPABILITIES {
            // Of an answer that didn't arrive.
            let _ = slot(self.pages + index).delete();
        }

        if self.found.memory.is_none() {
            let memory = self.machine.memory_of(self.found.address());
            self.found.memory = Some(memory.map_err(|error| refuse(self.found, error))?);
        }
        let memory = self.found.memory.as_ref();
        let done = with(memory.expect("devices: found above"), self.pages);
        done.map_err(|error| refuse(self.found, error))
    }
}
