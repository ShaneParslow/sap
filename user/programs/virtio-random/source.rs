//! A virtio entropy device (the specification, 5.4): it has one queue, and fills the
//! buffers it finds there with random bytes, as many of each as it likes.

use core::ptr;

use sap_rt::abi::rights;
use sap_rt::address::mapped;
use sap_rt::{mapping, sys, timers, vspace};
use sap_virtio::{Error, Interrupts, Offers, Queue, Registers, device};

const PAGE: usize = 4096;

/// Where the buffer is in the queue's page, and how long: all that the queue doesn't use.
const BUFFER: usize = Queue::REST;
const BUFFER_LENGTH: usize = PAGE - BUFFER;

/// How long the device may take to say anything, in seconds. The host may have to wait for
/// some to come together.
const LONGEST: u64 = 30;

/// The capabilities a source is made of.
pub struct Parts {
    /// The frame with its registers, where they are in it, and the handler of its
    /// interrupt.
    pub registers: usize,
    pub registers_offset: usize,
    pub interrupt: usize,
    /// A frame of RAM for the device: for the queue, and the buffer.
    pub queue: usize,
    /// A notification for its interrupts, which nothing else uses.
    pub notification: usize,
    /// Units of time in a second.
    pub timer_hz: u64,
}

/// Why the device can't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the panic message")]
pub enum StartError {
    /// The registers aren't those of a virtio entropy device.
    NotASource,
    Device(Error),
    Timer(timers::Error),
    Kernel(sys::Error),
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

impl From<sys::Error> for StartError {
    fn from(error: sys::Error) -> Self {
        StartError::Kernel(error)
    }
}

/// An entropy device that has started.
pub struct Source {
    registers: Registers,
    interrupts: Interrupts,
    offers: Offers,
    /// Where the buffer is mapped, and in physical memory.
    buffer: *mut u8,
    buffer_address: u64,
}

impl Source {
    /// Start the device made of `parts`, whatever state it was left in.
    pub fn start(parts: Parts) -> Result<Self, StartError> {
        let granted = rights::READ | rights::WRITE;
        let registers = mapping::map_for_good(&[parts.registers, parts.queue], granted)?;
        let queue_at = registers + PAGE;

        // SAFETY: the page is mapped for good, and holds a device's registers.
        let registers = unsafe { Registers::new(registers + parts.registers_offset) };
        if registers.device() != Some(device::ENTROPY) {
            return Err(StartError::NotASource);
        }
        // This resets it, so it is done with whatever the last driver asked of it, and with
        // the page. It has no features of its own.
        registers.begin(0)?;

        let queue_address = vspace::frame_address(parts.queue)?;
        // SAFETY: the page is mapped for good; this and the device alone use it, and the
        // rest of it is the buffer.
        let queue = unsafe { Queue::new(queue_at, queue_address) };
        registers.start_queue(0, &queue)?;

        let longest = LONGEST * parts.timer_hz;
        let interrupts = Interrupts::new(parts.interrupt, parts.notification, longest)?;
        registers.ready();
        Ok(Source {
            registers,
            interrupts,
            offers: Offers::of_room(queue),
            buffer: mapped(queue_at + BUFFER),
            buffer_address: (queue_address + BUFFER) as u64,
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
        // SAFETY: the driver's own page; the buffer is on offer only until the device
        // has filled it, which this waits for.
        unsafe { self.offers.offer(0, self.buffer_address, out.len() as u32) };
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
        // SAFETY: the buffer is mapped, at least as long as `out`, and the device is done
        // with it. What was given isn't to be found there afterwards.
        unsafe {
            ptr::copy_nonoverlapping(self.buffer, out.as_mut_ptr(), written);
            ptr::write_bytes(self.buffer, 0, written);
        }
        written
    }
}
