//! A virtio entropy device (the specification, 5.4): it has one queue, and fills the
//! buffers it finds there with random bytes, as many of each as it likes.

use core::ptr;

use sap_device::{Device, Memory};
use sap_rt::address::mapped;
use sap_rt::timers;
use sap_virtio::{Error, Interrupts, Offers, Queue, Registers, device};

const PAGE: usize = 4096;

/// Where the buffer is in the queue's page, and how long: all that the queue doesn't use.
const BUFFER: usize = Queue::REST;
const BUFFER_LENGTH: usize = PAGE - BUFFER;

/// How long the device may take to say anything, in seconds. The host may have to wait for
/// some to come together.
const LONGEST: u64 = 30;

/// Why the device can't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the panic message")]
pub enum StartError {
    /// The registers aren't those of a virtio entropy device.
    NotASource,
    Device(Error),
    Timer(timers::Error),
    Access(sap_device::Error),
}

impl From<Error> for StartError {
    fn from(error: Error) -> Self {
        StartError::Device(error)
    }
}

impl From<timers::Error> for StartError {
    fn from(error: timers::Error) -> Self {
        StartError::Timer(error)
    }
}

impl From<sap_device::Error> for StartError {
    fn from(error: sap_device::Error) -> Self {
        StartError::Access(error)
    }
}

/// An entropy device that has started.
pub struct Source {
    registers: Registers,
    interrupts: Interrupts,
    offers: Offers,
    /// The page with the queue and, from `BUFFER` on, the buffer.
    page: Memory,
}

impl Source {
    /// Start `device`, whatever state it was left in. Its interrupts signal `notification`,
    /// which nothing else uses. There are `timer_hz` units of time in a second.
    pub fn start(device: &Device, notification: usize, timer_hz: u64) -> Result<Self, StartError> {
        // SAFETY: the page is mapped for good, and holds a device's registers.
        let registers = unsafe { Registers::new(device.registers(0)?) };
        if registers.device() != Some(device::ENTROPY) {
            return Err(StartError::NotASource);
        }
        // This resets it. It has no features of its own.
        registers.begin(0)?;
        // SAFETY: so it is done with whatever the last driver asked of it, and with the
        // memory. This program has none yet.
        unsafe { device.release_memory()? };

        let page = device.allocate(PAGE, sap_virtio::ADDRESS_BITS)?;
        // SAFETY: the page is mapped for good; this and the device alone use it, and the
        // rest of it is the buffer.
        let queue = unsafe { Queue::new(page.mapped, page.address) };
        registers.start_queue(0, &queue)?;

        let interrupts = Interrupts::new(device.interrupt()?, notification, LONGEST * timer_hz)?;
        registers.ready();
        Ok(Source {
            registers,
            interrupts,
            offers: Offers::of_room(queue),
            page,
        })
    }

    /// Fill `out` with bytes that the device gives for this alone.
    pub fn fill(&mut self, out: &mut [u8]) {
        for piece in out.chunks_mut(BUFFER_LENGTH) {
            let mut filled = 0;
            while filled < piece.len() {
                filled += self.ask(&mut piece[filled..]);
            }
        }
    }

    /// Ask the device for as much as `out` has room for, at most the buffer: how much it
    /// gave, at least a byte.
    fn ask(&mut self, out: &mut [u8]) -> usize {
        let address = self.page.address + BUFFER as u64;
        // SAFETY: the driver's own page; the buffer is on offer only until the device
        // has filled it, which this waits for.
        unsafe { self.offers.offer(0, address, out.len() as u32) };
        self.registers.notify(0);
        let mut taken = None;
        self.interrupts.wait_until(&self.registers, || {
            taken = self.offers.take();
            taken.is_some()
        });

        let (_, written) = taken.expect("virtio-random: the wait is over");
        // Nothing, or more than there was room for, would have this take what the device
        // didn't write for random.
        assert!(
            (1..=out.len()).contains(&written),
            "virtio-random: the device gave {written} bytes of {}",
            out.len()
        );
        let buffer = mapped::<u8>(self.page.mapped + BUFFER);
        // SAFETY: the buffer is mapped, at least as long as `out`, and the device is done
        // with it. What was given isn't to be found there afterwards.
        unsafe {
            ptr::copy_nonoverlapping(buffer, out.as_mut_ptr(), written);
            ptr::write_bytes(buffer, 0, written);
        }
        written
    }
}
