//! A virtio block device (the specification, 5.2), one request at a time: a
//! header that says what to do and where, the blocks, and a byte in which the
//! device says how it went.

use sap_rpc::Exception;
use sap_rt::abi::rights;
use sap_rt::address::mapped;
use sap_rt::timer::Alarm;
use sap_rt::timers::{self, Timer};
use sap_rt::{account, interrupt, mapping, notification, sys, vspace};
use sap_virtio::{Buffer, Error, Queue, Registers, device};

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

/// What the timer signals the notification with. An interrupt has no bit: the
/// driver looks at the device whenever it wakes.
const TIMER: u64 = 1;

/// What the device may leave in the status byte, and what is there before.
const DONE: u8 = 0;
const UNSUPPORTED: u8 = 2;
const UNWRITTEN: u8 = 0xff;

/// The capabilities a disk is made of.
pub struct Parts {
    /// The frame with its registers, where they are in it, and the handler of its
    /// interrupt.
    pub registers: usize,
    pub registers_offset: usize,
    pub interrupt: usize,
    /// Two frames of RAM for the device: for the queue, the header and the
    /// status; and for blocks.
    pub queue: usize,
    pub buffer: usize,
    /// A notification for its interrupts, and the timer that limits requests.
    pub notification: usize,
    /// Units of time in a second.
    pub timer_hz: u64,
}

/// Why a disk can't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the panic message")]
pub enum StartError {
    /// The registers aren't those of a virtio block device.
    NotADisk,
    Device(Error),
    Account(account::Error),
    Timer(timers::Error),
    Kernel(sap_rt::sys::Error),
}

impl From<Error> for StartError {
    fn from(error: Error) -> Self {
        StartError::Device(error)
    }
}

impl From<account::Error> for StartError {
    fn from(error: account::Error) -> Self {
        StartError::Account(error)
    }
}

impl From<sap_rt::sys::Error> for StartError {
    fn from(error: sap_rt::sys::Error) -> Self {
        StartError::Kernel(error)
    }
}

/// A block device that has started.
pub struct Disk {
    registers: Registers,
    queue: Queue,
    interrupt: usize,
    notification: usize,
    /// How long a request may take, and what ends the wait for it.
    longest: u64,
    alarm: Alarm,
    _timer: Timer,
    /// Where the two pages of RAM are mapped, and in physical memory.
    queue_at: usize,
    queue_address: u64,
    buffer_at: usize,
    buffer_address: u64,
    /// How many blocks it has.
    count: u64,
    /// The features chosen (`feature`).
    features: u64,
}

impl Disk {
    /// Start the device made of `parts`, whatever state it was left in.
    pub fn start(parts: Parts) -> Result<Self, StartError> {
        let granted = rights::READ | rights::WRITE;
        let pages = [parts.registers, parts.queue, parts.buffer];
        let registers = mapping::map_for_good(&pages, granted)?;
        let queue_at = registers + PAGE;
        let buffer_at = queue_at + PAGE;

        // SAFETY: the page is mapped for good, and holds a device's registers.
        let registers = unsafe { Registers::new(registers + parts.registers_offset) };
        if registers.device() != Some(device::BLOCK) {
            return Err(StartError::NotADisk);
        }
        // This resets it, so it is done with whatever the last driver asked of
        // it, and with the two pages.
        let features = registers.begin(feature::READ_ONLY | feature::FLUSH)?;

        let queue_address = vspace::frame_address(parts.queue)?;
        // SAFETY: the page is mapped for good; this and the device alone use it,
        // and the rest of it is for the header and the status.
        let queue = unsafe { Queue::new(queue_at, queue_address) };
        registers.start_queue(0, &queue)?;

        let timer = Timer::new(parts.notification, TIMER).map_err(StartError::Timer)?;

        // From here on its interrupts arrive.
        interrupt::set_notification(parts.interrupt, parts.notification)?;
        interrupt::acknowledge(parts.interrupt)?;
        registers.ready();

        let [low, high] = [COUNT, COUNT + 4].map(|at| u64::from(registers.configuration(at)));
        Ok(Disk {
            registers,
            queue,
            interrupt: parts.interrupt,
            notification: parts.notification,
            longest: LONGEST * parts.timer_hz,
            alarm: Alarm::new(timer.number()),
            _timer: timer,
            queue_at,
            queue_address: queue_address as u64,
            buffer_at,
            buffer_address: vspace::frame_address(parts.buffer)? as u64,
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
        unsafe { mapped::<u8>(self.buffer_at).copy_to_nonoverlapping(out.as_mut_ptr(), out.len()) };
        Ok(())
    }

    /// Write `data`, as long as `read` takes, from block `first` on.
    pub fn write(&mut self, first: u64, data: &[u8]) -> Result<(), Exception> {
        assert!(data.len() <= PAGE);
        if self.is_read_only() {
            return Err(Exception::failed("a read-only disk"));
        }
        // SAFETY: as in `read`: there is no request under way.
        unsafe { mapped::<u8>(self.buffer_at).copy_from_nonoverlapping(data.as_ptr(), data.len()) };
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
        let status = mapped::<u8>(self.queue_at + STATUS);
        // SAFETY: both are in the queue's page, past what the queue uses, and
        // the device is done with them.
        unsafe {
            mapped::<Header>(self.queue_at + HEADER).write_volatile(header);
            status.write_volatile(UNWRITTEN);
        }

        let to_do = Buffer {
            address: self.queue_address + HEADER as u64,
            length: size_of::<Header>() as u32,
            device_writes: false,
        };
        let blocks = Buffer {
            address: self.buffer_address,
            length: length as u32,
            device_writes: kind == Kind::Read,
        };
        let outcome = Buffer {
            address: self.queue_address + STATUS as u64,
            length: 1,
            device_writes: true,
        };
        // SAFETY: the driver's two pages, which nothing touches until `wait`
        // returns.
        unsafe {
            if length == 0 {
                self.queue.submit(&[to_do, outcome]);
            } else {
                self.queue.submit(&[to_do, blocks, outcome]);
            }
        }
        self.registers.notify(0);
        self.wait();

        // SAFETY: as above.
        match unsafe { status.read_volatile() } {
            DONE => Ok(()),
            UNSUPPORTED => Err(Exception::failed("the disk can't do that")),
            _ => Err(Exception::failed("the disk failed")),
        }
    }

    /// Sleep until the device is done with its request. A device that breaks, or
    /// takes longer than `LONGEST`, takes the driver with it, to be started again:
    /// it may still write to the request's memory until it is reset.
    fn wait(&mut self) {
        let deadline = sys::time() + self.longest;
        while !self.queue.is_done() {
            let is_late = sys::time() >= deadline;
            assert!(!is_late, "virtio-block: the device doesn't answer");
            let timed = self.alarm.signal_by(deadline);
            timed.expect("virtio-block: its timer");

            let waited = notification::wait(self.notification);
            waited.expect("virtio-block: wait for an interrupt");
            self.registers.take_interrupt();
            // What the device did up to here is seen by the check above; what
            // it does from here on interrupts again.
            interrupt::acknowledge(self.interrupt).expect("virtio-block: acknowledge");
            assert!(
                !self.registers.is_broken(),
                "virtio-block: the device is broken"
            );
        }
    }
}
