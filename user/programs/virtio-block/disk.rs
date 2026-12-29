//! A virtio block device (the specification, 5.2), one request at a time: a
//! header that says what to do and where, the blocks, and a byte in which the
//! device says how it went.

use sap_device::{Device, Memory};
use sap_rpc::Exception;
use sap_rt::address::mapped;
use sap_rt::timers;
use sap_virtio::{Buffer, Error, Interrupts, Queue, Registers, device};

/// The unit in which the device counts.
pub const BLOCK_SIZE: usize = 512;
/// The most blocks in one request: a page of them, which is the buffer, and
/// close to the longest answer on a channel.
pub const MAX_COUNT: usize = PAGE / BLOCK_SIZE;

const PAGE: usize = 4096;

/// Where the header and the status byte are, in the queue's page.
const HEADER: usize = Queue::REST;
const STATUS: usize = HEADER + size_of::<Header>();

/// Features of block devices, as bits.
mod feature {
    /// Writing fails.
    pub const READ_ONLY: u64 = 1 << 5;
    /// Writes may stay in a cache until a flush. Without it, they never do.
    pub const FLUSH: u64 = 1 << 9;
}

/// Offset of the number of blocks, 64 bits, in the device's configuration.
const COUNT: usize = 0;

/// What a request asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Kind {
    Read = 0,
    Write = 1,
    Flush = 4,
}

#[repr(C)]
struct Header {
    kind: u32,
    reserved: u32,
    first: u64,
}

/// How long the device may take for one request, in seconds. A flush of a real
/// disk can take several.
const LONGEST: u64 = 30;

/// What the device may leave in the status byte, and what is there before.
const DONE: u8 = 0;
const UNSUPPORTED: u8 = 2;
const UNWRITTEN: u8 = 0xff;

/// Why a disk can't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the panic message")]
pub enum StartError {
    /// The registers aren't those of a virtio block device.
    NotADisk,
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

/// A block device that has started.
pub struct Disk {
    registers: Registers,
    queue: Queue,
    interrupts: Interrupts,
    /// A page for the queue, the header and the status, and one for blocks.
    control: Memory,
    buffer: Memory,
    /// How many blocks it has.
    count: u64,
    /// The features chosen (`feature`).
    features: u64,
}

impl Disk {
    /// Start `device`, whatever state it was left in. Its interrupts signal `notification`,
    /// which nothing else uses. There are `timer_hz` units of time in a second.
    pub fn start(device: &Device, notification: usize, timer_hz: u64) -> Result<Self, StartError> {
        // SAFETY: the page is mapped for good, and holds a device's registers.
        let registers = unsafe { Registers::new(device.registers(0)?) };
        if registers.device() != Some(device::BLOCK) {
            return Err(StartError::NotADisk);
        }
        // This resets it.
        let features = registers.begin(feature::READ_ONLY | feature::FLUSH)?;
        // SAFETY: so it is done with whatever the last driver asked of it, and with the
        // memory. This program has none yet.
        unsafe { device.release_memory()? };

        let control = device.allocate(PAGE, sap_virtio::ADDRESS_BITS)?;
        let buffer = device.allocate(PAGE, sap_virtio::ADDRESS_BITS)?;
        // SAFETY: the page is mapped for good; this and the device alone use it,
        // and the rest of it is for the header and the status.
        let queue = unsafe { Queue::new(control.mapped, control.address) };
        registers.start_queue(0, &queue)?;

        let interrupts = Interrupts::new(device.interrupt()?, notification, LONGEST * timer_hz)?;
        registers.ready();

        let [low, high] = [COUNT, COUNT + 4].map(|at| u64::from(registers.configuration(at)));
        Ok(Disk {
            registers,
            queue,
            interrupts,
            control,
            buffer,
            count: high << 32 | low,
            features,
        })
    }

    /// How many blocks it has.
    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn is_read_only(&self) -> bool {
        self.features & feature::READ_ONLY != 0
    }

    /// Fill `out`, whole blocks and at most `MAX_COUNT`, from block `first` on.
    pub fn read(&mut self, first: u64, out: &mut [u8]) -> Result<(), Exception> {
        assert!(out.len() <= PAGE);
        self.request(Kind::Read, first, out.len())?;
        // SAFETY: the buffer is mapped, a page long, and the device is done
        // with it.
        unsafe {
            mapped::<u8>(self.buffer.mapped).copy_to_nonoverlapping(out.as_mut_ptr(), out.len())
        };
        Ok(())
    }

    /// Write `data`, as long as `read` takes, from block `first` on.
    pub fn write(&mut self, first: u64, data: &[u8]) -> Result<(), Exception> {
        assert!(data.len() <= PAGE);
        if self.is_read_only() {
            return Err(Exception::failed("a read-only disk"));
        }
        // SAFETY: as in `read`: there is no request under way.
        unsafe {
            mapped::<u8>(self.buffer.mapped).copy_from_nonoverlapping(data.as_ptr(), data.len())
        };
        self.request(Kind::Write, first, data.len())
    }

    /// Make the device keep everything written so far.
    pub fn flush(&mut self) -> Result<(), Exception> {
        if self.features & feature::FLUSH == 0 {
            return Ok(());
        }
        self.request(Kind::Flush, 0, 0)
    }

    /// Have the device do `kind` with `length` bytes of the buffer, from block
    /// `first` on, and wait until it has.
    fn request(&mut self, kind: Kind, first: u64, length: usize) -> Result<(), Exception> {
        let header = Header {
            kind: kind as u32,
            reserved: 0,
            first,
        };
        let status = mapped::<u8>(self.control.mapped + STATUS);
        // SAFETY: both are in the queue's page, past what the queue uses, and
        // the device is done with them.
        unsafe {
            mapped::<Header>(self.control.mapped + HEADER).write_volatile(header);
            status.write_volatile(UNWRITTEN);
        }

        let to_do = Buffer {
            address: self.control.address + HEADER as u64,
            length: size_of::<Header>() as u32,
            device_writes: false,
        };
        let blocks = Buffer {
            address: self.buffer.address,
            length: length as u32,
            device_writes: kind == Kind::Read,
        };
        let outcome = Buffer {
            address: self.control.address + STATUS as u64,
            length: 1,
            device_writes: true,
        };
        // SAFETY: the driver's two pages, which nothing touches until the wait
        // is over.
        unsafe {
            if length == 0 {
                self.queue.submit(&[to_do, outcome]);
            } else {
                self.queue.submit(&[to_do, blocks, outcome]);
            }
        }
        self.registers.notify(0);
        let queue = &self.queue;
        self.interrupts
            .wait_until(&self.registers, || queue.is_done());

        // SAFETY: as above.
        match unsafe { status.read_volatile() } {
            DONE => Ok(()),
            UNSUPPORTED => Err(Exception::failed("the disk can't do that")),
            _ => Err(Exception::failed("the disk failed")),
        }
    }
}
