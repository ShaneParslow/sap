//! What all drivers have in common: starting (`Driver`), and getting at the device they drive
//! (`Device`), which the device manager serves (`interfaces/system/device.capnp`).
//!
//! A driver starts like this, whatever state the last one left the device in:
//!
//! 1. It maps the device's registers (`Device::registers`) and resets it.
//! 2. It has the memory taken back that the device had (`Device::release_memory`), and
//!    allocates what it needs (`Device::allocate`).
//! 3. It has the interrupts arrive somewhere (`Device::interrupt`), and starts the device.
//!
//! After that it needs the device manager no more. When the device breaks, the driver panics:
//! its supervisor starts it again.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use sap_interfaces::device_capnp::driver_bootstrap;
use sap_interfaces::rpc::device;
use sap_process::{Startup, process_slot};
use sap_rpc::{MAX_CAPABILITIES, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::rights;
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{mapping, print, startup, sys};

/// Why the device manager's answer, or what came with it, is of no use.
#[derive(Debug)]
pub enum Error {
    /// It refused, or didn't answer.
    Refused(sap_rpc::Error),
    /// The driver has no slots left.
    Slots,
    /// What came can't be mapped.
    Kernel(sys::Error),
}

impl From<sap_rpc::Error> for Error {
    fn from(error: sap_rpc::Error) -> Self {
        Error::Refused(error)
    }
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

/// What a driver is started with.
pub struct Driver {
    pub startup: &'static Startup,
    /// Where the calls on its export arrive.
    pub endpoint: usize,
    pub device: Device,
}

impl Driver {
    /// Start the runtime of this program, a driver, with the startup record at
    /// `startup_record`. What it prints goes to the log from here on.
    ///
    /// # Safety
    /// The loader started this process with that record, and this is called once, first of
    /// all.
    pub unsafe fn start(startup_record: usize) -> Driver {
        // SAFETY: this function's own guarantee.
        let startup = unsafe { startup::record(startup_record) };
        runtime::start(Resources::of(startup));

        let segments = [startup::bootstrap(startup)];
        let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
        let bootstrap = reader
            .get_root::<driver_bootstrap::Reader>()
            .expect("driver: bootstrap message");
        let import = |index| startup::import(startup, index).expect("driver: no such import");
        print::set_log(import(bootstrap.get_log()));

        Driver {
            startup,
            endpoint: import(bootstrap.get_endpoint()),
            device: Device {
                capability: import(bootstrap.get_device()),
            },
        }
    }
}

/// Memory that the device can use by itself, mapped for as long as the program runs.
#[derive(Clone, Copy, Debug)]
pub struct Memory {
    /// Where it is mapped.
    pub mapped: usize,
    /// Its address for the device.
    pub address: u64,
}

/// The device that this program drives.
pub struct Device {
    capability: usize,
}

/// Empty slots for the capabilities that come with an answer.
struct Arrivals(usize);

impl Arrivals {
    fn new() -> Result<Self, Error> {
        let first = slots::alloc_range(MAX_CAPABILITIES).ok_or(Error::Slots)?;
        Ok(Arrivals(first))
    }
}

impl Drop for Arrivals {
    fn drop(&mut self) {
        // Those that arrived were moved out, or deleted with the answer.
        slots::free_range(self.0, MAX_CAPABILITIES);
    }
}

/// What can't be read in an answer.
fn malformed(_: capnp::Error) -> Error {
    Error::Refused(sap_rpc::Error::Malformed)
}

/// Move the capability in slot `arrived`, if there is one, to a slot that it keeps for as
/// long as the program runs.
fn keep(arrived: Option<usize>) -> Result<usize, Error> {
    let arrived = arrived.ok_or(Error::Refused(sap_rpc::Error::Malformed))?;
    let kept = slots::alloc().ok_or(Error::Slots)?;
    slot(kept).move_from(slot(arrived))?;
    Ok(kept)
}

impl Device {
    /// To call it, with the capabilities in answers going to `arrivals`.
    fn client(&self, arrivals: &Arrivals) -> device::Client<Object> {
        device::Client(Object {
            capability: self.capability,
            window: Window {
                space: process_slot::CNODE,
                first: arrivals.0,
                count: MAX_CAPABILITIES,
            },
        })
    }

    /// Map the page with the device's registers number `index`, for as long as the program
    /// runs: where they start.
    pub fn registers(&self, index: u32) -> Result<usize, Error> {
        let arrivals = Arrivals::new()?;
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut client = self.client(&arrivals);
        let reply = client.registers(&mut words, |mut params, _| params.set_index(index))?;
        let results = reply.get()?;

        let frame = keep(results.frame_slot(&reply.capabilities()))?;
        let page = mapping::map_for_good(&[frame], rights::READ | rights::WRITE)?;
        Ok(page + results.get_offset() as usize)
    }

    /// The handler of its interrupt line.
    pub fn interrupt(&self) -> Result<usize, Error> {
        let arrivals = Arrivals::new()?;
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut client = self.client(&arrivals);
        let reply = client.interrupt(&mut words, |_, _| ())?;
        keep(reply.get()?.handler_slot(&reply.capabilities()))
    }

    /// Have all memory taken back that the device was given, by this driver or one before it.
    ///
    /// # Safety
    /// The device was reset, so that it uses none of it any more, and nor does this program.
    pub unsafe fn release_memory(&self) -> Result<(), Error> {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut client = device::Client(Object::new(self.capability));
        client.release_memory(&mut words, |_, _| ())?;
        Ok(())
    }

    /// `size` bytes of memory for the device, in one piece and all zero. It starts with a
    /// page.
    pub fn allocate(&self, size: usize) -> Result<Memory, Error> {
        self.allocate_as(size, mapping::map_for_good)
    }

    /// `allocate`, but past the caches, for a device that doesn't look into them.
    pub fn allocate_uncached(&self, size: usize) -> Result<Memory, Error> {
        self.allocate_as(size, mapping::map_uncached_for_good)
    }

    /// `allocate`, mapped by `map`.
    fn allocate_as(
        &self,
        size: usize,
        map: fn(&[usize], usize) -> Result<usize, sys::Error>,
    ) -> Result<Memory, Error> {
        let arrivals = Arrivals::new()?;
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut client = self.client(&arrivals);
        let reply = client.allocate(&mut words, |mut params, _| params.set_size(size as u64))?;
        let results = reply.get()?;

        let capabilities = reply.capabilities();
        let mut frames = [0; MAX_CAPABILITIES];
        let mut count = 0;
        for arrived in results.get_frames().map_err(malformed)? {
            frames[count] = keep(arrived.capability_slot(&capabilities))?;
            count += 1;
        }
        Ok(Memory {
            mapped: map(&frames[..count], rights::READ | rights::WRITE)?,
            address: results.get_address(),
        })
    }

    /// Call `with` with what the machine's description has under `name` for the device, if it
    /// has something.
    pub fn property<T>(
        &self,
        name: &str,
        with: impl FnOnce(Option<&[u8]>) -> T,
    ) -> Result<T, Error> {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut client = device::Client(Object::new(self.capability));
        let reply = client.property(&mut words, |mut params, _| params.set_name(name))?;
        let results = reply.get()?;
        let value = results.get_value().map_err(malformed)?;
        Ok(with(results.get_found().then_some(value)))
    }
}
