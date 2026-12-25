//! A virtio serial port (the specification, 5.3, "console device"). A device can have
//! many ports; this uses its first real one, number 1, as number 0 is for a console.
//!
//! Four queues are used, each with a page of memory for itself and its buffers: *events*,
//! in which the device says what happens to its ports, *requests*, which tell it about
//! them, and the port's *input* and *output*.
//!
//! The device also says when the other end opens the line and when it closes it. That
//! isn't used: it is in another queue than the bytes, so which of them came before can't
//! be told.
//!
//! If the other end hangs up while something is written to it, QEMU's device takes no more
//! output until the next one has hung up, too (`flush_buf` in its `virtio-console.c` holds
//! back the port after the close that would have freed it). Not even a reset helps, so
//! whoever ends a conversation here has to say all that is left to say at once.

use core::ops::Range;

use sap_channel::signal;
use sap_rt::abi::rights;
use sap_rt::address::mapped;
use sap_rt::slots::{self, slot};
use sap_rt::{account, interrupt, mapping, notification, sys, vspace};
use sap_virtio::{Buffer, Error, Offers, Queue, Registers, device};

const PAGE: usize = 4096;

/// The most bytes written at a time: what the page has besides its queue.
pub const MAX_WRITE: usize = PAGE - Queue::REST;

/// The device has ports with numbers, and says what happens to them: a feature, as a
/// bit.
const MULTIPORT: u64 = 1 << 1;

/// The port this uses.
const PORT: u32 = 1;

/// Which of the device's queues is which. Those of the port are after port 0's and the
/// two about ports.
mod queue {
    pub const EVENTS: u32 = 2;
    pub const REQUESTS: u32 = 3;
    pub const INPUT: u32 = 4;
    pub const OUTPUT: u32 = 5;
}

/// What a message about a port says.
mod event {
    /// To the device: the driver is there, for all ports.
    pub const DEVICE_READY: u16 = 0;
    /// The device has this port.
    pub const DEVICE_ADD: u16 = 1;
    /// To the device: the driver uses the port.
    pub const PORT_READY: u16 = 3;
    /// To the device: the driver has opened the port.
    pub const PORT_OPEN: u16 = 6;
}

/// A message about a port, in the queues of events and requests. After an event there may
/// be a text, which isn't used.
#[repr(C)]
#[derive(Clone, Copy)]
struct Message {
    port: u32,
    event: u16,
    value: u16,
}

/// The length of a buffer for events. There is one for each entry of the queue, as the
/// device drops an event that finds none.
const EVENT: usize = 64;
const EVENTS: usize = Queue::SIZE as usize;

/// The capabilities a port is made of.
pub struct Parts {
    /// The frame with its registers, where they are in it, and the handler of its
    /// interrupt.
    pub registers: usize,
    pub registers_offset: usize,
    pub interrupt: usize,
    /// The notification that the program's thread waits on.
    pub notification: usize,
    /// Four frames of RAM for the device.
    pub events: usize,
    pub requests: usize,
    pub input: usize,
    pub output: usize,
}

/// Why a port can't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the panic message")]
pub enum StartError {
    /// The registers aren't those of a virtio serial device.
    NotSerial,
    Device(Error),
    Account(account::Error),
    Kernel(sys::Error),
    NoSlot,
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

impl From<sys::Error> for StartError {
    fn from(error: sys::Error) -> Self {
        StartError::Kernel(error)
    }
}

/// A page of RAM that the device uses too: a queue, and after it, from `Queue::REST` on,
/// what goes through it.
#[derive(Clone, Copy)]
struct Shared {
    /// Where it is mapped, and in physical memory.
    mapped: usize,
    address: u64,
}

impl Shared {
    /// The page of `frame`, which it maps.
    fn map(frame: usize) -> Result<Self, StartError> {
        Ok(Shared {
            mapped: mapping::map_for_good(&[frame], rights::READ | rights::WRITE)?,
            address: vspace::frame_address(frame)? as u64,
        })
    }

    /// A new queue in it.
    fn queue(&self) -> Queue {
        // SAFETY: the page is mapped for good, and this and the device alone use it, with
        // the rest of it for the buffers. `Port::start` makes one queue in each, once the
        // device is reset.
        unsafe { Queue::new(self.mapped, self.address as usize) }
    }

    /// Where byte `at` of the rest is mapped, and in physical memory.
    fn rest(&self, at: usize) -> (usize, u64) {
        let at = Queue::REST + at;
        (self.mapped + at, self.address + at as u64)
    }
}

/// A serial port that has started.
pub struct Port {
    registers: Registers,
    interrupt: usize,
    notification: usize,
    events: (Shared, Offers),
    requests: (Shared, Queue),
    input: (Shared, Offers),
    output: (Shared, Queue),
    /// Where in the input buffer there are bytes that weren't read yet. If there are
    /// none, the device has the buffer.
    arrived: Range<usize>,
}

impl Port {
    /// Start the device made of `parts`, whatever state it was left in.
    pub fn start(parts: Parts) -> Result<Self, StartError> {
        let granted = rights::READ | rights::WRITE;
        let registers = mapping::map_for_good(&[parts.registers], granted)?;
        // SAFETY: the page is mapped for good, and holds a device's registers.
        let registers = unsafe { Registers::new(registers + parts.registers_offset) };
        if registers.device() != Some(device::CONSOLE) {
            return Err(StartError::NotSerial);
        }
        // This resets it, so it is done with the four pages.
        if registers.begin(MULTIPORT)? & MULTIPORT == 0 {
            return Err(Error::Features.into());
        }

        let events = Shared::map(parts.events)?;
        let requests = Shared::map(parts.requests)?;
        let input = Shared::map(parts.input)?;
        let output = Shared::map(parts.output)?;
        let mut port = Port {
            registers,
            interrupt: parts.interrupt,
            notification: parts.notification,
            events: (events, Offers::of_room(events.queue())),
            requests: (requests, requests.queue()),
            input: (input, Offers::of_room(input.queue())),
            output: (output, output.queue()),
            arrived: 0..0,
        };
        let registers = &port.registers;
        registers.start_queue(queue::EVENTS, port.events.1.queue())?;
        registers.start_queue(queue::REQUESTS, &port.requests.1)?;
        registers.start_queue(queue::INPUT, port.input.1.queue())?;
        registers.start_queue(queue::OUTPUT, &port.output.1)?;

        // From here on its interrupts arrive.
        let signal = slots::alloc().ok_or(StartError::NoSlot)?;
        slot(signal).mint_from(slot(parts.notification), rights::WRITE, signal::OWN)?;
        interrupt::set_notification(parts.interrupt, signal)?;
        interrupt::acknowledge(parts.interrupt)?;
        registers.ready();

        for number in 0..EVENTS {
            port.offer_event(number);
        }
        port.registers.notify(queue::EVENTS);
        port.offer_input();
        port.request(Message {
            port: 0,
            event: event::DEVICE_READY,
            value: 1,
        });
        port.look();
        Ok(port)
    }

    /// How many bytes there are to read.
    pub fn available(&self) -> usize {
        self.arrived.len()
    }

    /// Read the next bytes into `out`, which is not longer than what is available. The
    /// device gets the input buffer back if that was all in it.
    pub fn read(&mut self, out: &mut [u8]) {
        assert!(out.len() <= self.arrived.len());
        if out.is_empty() {
            return;
        }
        let (from, _) = self.input.0.rest(self.arrived.start);
        // SAFETY: the buffer is mapped, the bytes are in it (`look_at_input`), and the
        // device doesn't have it.
        unsafe { mapped::<u8>(from).copy_to_nonoverlapping(out.as_mut_ptr(), out.len()) };

        self.arrived.start += out.len();
        if self.arrived.is_empty() {
            self.offer_input();
        }
    }

    /// Send `bytes`, at most `MAX_WRITE`, and wait until the device has taken them.
    pub fn write(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= MAX_WRITE);
        let (to, address) = self.output.0.rest(0);
        // SAFETY: the buffer is mapped and long enough, and the device is done with it.
        unsafe { mapped::<u8>(to).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        let buffer = Buffer {
            address,
            length: bytes.len() as u32,
            device_writes: false,
        };
        // SAFETY: the driver's own page, which nothing touches until `wait` returns.
        unsafe { self.output.1.submit(&[buffer]) };
        self.registers.notify(queue::OUTPUT);
        self.wait(|port| port.output.1.is_done());
        self.look();
    }

    /// Look at what the device has to say, which it interrupts for.
    pub fn look(&mut self) {
        self.take_interrupt();
        loop {
            // Again after each event: what that asks of the device may have been waited
            // for, and an interrupt for more input taken with it.
            self.look_at_input();
            let Some((number, length)) = self.events.1.take() else {
                return;
            };
            assert!(number < EVENTS, "virtio-serial: the device is broken");
            let (at, _) = self.events.0.rest(number * EVENT);
            // SAFETY: the buffer is mapped, and the device is done with it.
            let message = unsafe { mapped::<Message>(at).read_volatile() };
            self.offer_event(number);
            self.registers.notify(queue::EVENTS);
            if length >= size_of::<Message>() && message.port == PORT {
                self.act(message);
            }
        }
    }

    /// Note what arrived, if the device filled the input buffer.
    fn look_at_input(&mut self) {
        let Some((_, length)) = self.input.1.take() else {
            return;
        };
        // As the device says, which isn't trusted with what else is in the page.
        self.arrived = 0..length.min(PAGE - Queue::REST);
        if self.arrived.is_empty() {
            self.offer_input();
        }
    }

    /// Do what an event of the port asks for: use the port, once the device has it.
    fn act(&mut self, message: Message) {
        if message.event != event::DEVICE_ADD {
            return;
        }
        for event in [event::PORT_READY, event::PORT_OPEN] {
            self.request(Message {
                port: PORT,
                event,
                value: 1,
            });
        }
    }

    /// Tell the device something about a port.
    fn request(&mut self, message: Message) {
        let (to, address) = self.requests.0.rest(0);
        // SAFETY: as in `write`.
        unsafe { mapped::<Message>(to).write_volatile(message) };
        let buffer = Buffer {
            address,
            length: size_of::<Message>() as u32,
            device_writes: false,
        };
        // SAFETY: as in `write`.
        unsafe { self.requests.1.submit(&[buffer]) };
        self.registers.notify(queue::REQUESTS);
        self.wait(|port| port.requests.1.is_done());
    }

    /// Give the device buffer `number` for events, which it doesn't have.
    fn offer_event(&mut self, number: usize) {
        let (_, address) = self.events.0.rest(number * EVENT);
        // SAFETY: the driver's own page, with room for `EVENTS` of these; a buffer is read
        // only once it was taken.
        unsafe { self.events.1.offer(number, address, EVENT as u32) };
    }

    /// Give the device the input buffer, which it doesn't have.
    fn offer_input(&mut self) {
        let (_, address) = self.input.0.rest(0);
        // SAFETY: as above.
        unsafe { self.input.1.offer(0, address, (PAGE - Queue::REST) as u32) };
        self.registers.notify(queue::INPUT);
    }

    /// Sleep until `is_done`, which the device interrupts for. What else it interrupts for
    /// meanwhile is there to be looked at afterwards.
    fn wait(&mut self, is_done: impl Fn(&Self) -> bool) {
        while !is_done(self) {
            let waited = notification::wait(self.notification);
            waited.expect("virtio-serial: wait for an interrupt");
            self.take_interrupt();
        }
    }

    /// Let the device interrupt again. What it did up to here is seen by whoever looks
    /// after this.
    fn take_interrupt(&mut self) {
        self.registers.take_interrupt();
        interrupt::acknowledge(self.interrupt).expect("virtio-serial: acknowledge");
        assert!(
            !self.registers.is_broken(),
            "virtio-serial: the device is broken"
        );
    }
}

// Each kind of buffer fits what its page has besides the queue.
const _: () = assert!(EVENTS * EVENT <= PAGE - Queue::REST);
