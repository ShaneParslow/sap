//! A virtio serial port (the specification, 5.3, "console device"). A device can have
//! many ports; this uses its first real one, number 1, as number 0 is for a console.
//!
//! Four queues are used, each with a page of memory for itself and its buffers: *events*,
//! in which the device says what happens to its ports, *requests*, which tell it about
//! them, and the port's *input* and *output*.
//!
//! The device also says when the other end opens the line and when it closes it. Whoever
//! uses the port isn't told: that is in another queue than the bytes, so which of them came
//! before isn't known.
//!
//! If the other end hangs up while something is written to it, QEMU's device does two things
//! that a driver has to live with. It never gives back the buffer that it was writing, so
//! that is taken as given back when the device says that the line is closed. And if it only
//! notices by failing to write, it takes no more output until the next one has hung up, too
//! (`flush_buf` in its `virtio-console.c` holds back the port after the close that would have
//! freed it). Nothing the driver does helps then, so whoever ends a conversation here has to
//! say all that is left to say at once.

use alloc::vec::Vec;
use core::ops::Range;

use sap_rt::abi::rights;
use sap_rt::address::mapped;
use sap_rt::{interrupt, mapping, sys, vspace};
use sap_virtio::{Error, Offers, Queue, Registers, device};

const PAGE: usize = 4096;

/// The most bytes that go through the input's or the output's page at a time: what it has
/// besides its queue.
const BUFFER: usize = PAGE - Queue::REST;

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
    /// To the device: the driver has opened the port. From it: the other end has, or has
    /// closed it, if the value is 0.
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
/// How many messages may be on their way to the device: more than it is ever told at once.
const REQUESTS: usize = Queue::SIZE as usize;

/// The capabilities a port is made of.
pub struct Parts {
    /// The frame with its registers, where they are in it, and the handler of its
    /// interrupt.
    pub registers: usize,
    pub registers_offset: usize,
    pub interrupt: usize,
    /// What the interrupt is to signal.
    pub signal: usize,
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
    Kernel(sys::Error),
}

impl From<Error> for StartError {
    fn from(error: Error) -> Self {
        StartError::Device(error)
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
    events: (Shared, Offers),
    requests: (Shared, Offers),
    /// Which of the buffers for requests the device doesn't have.
    free: Vec<usize>,
    input: (Shared, Offers),
    output: (Shared, Offers),
    /// Whether the device has the output buffer.
    is_writing: bool,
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
            events: (events, Offers::of_room(events.queue())),
            requests: (
                requests,
                Offers::of_content(requests.queue()).without_interrupts(),
            ),
            free: (0..REQUESTS).collect(),
            input: (input, Offers::of_room(input.queue())),
            output: (output, Offers::of_content(output.queue())),
            is_writing: false,
            arrived: 0..0,
        };
        let registers = &port.registers;
        registers.start_queue(queue::EVENTS, port.events.1.queue())?;
        registers.start_queue(queue::REQUESTS, port.requests.1.queue())?;
        registers.start_queue(queue::INPUT, port.input.1.queue())?;
        registers.start_queue(queue::OUTPUT, port.output.1.queue())?;

        // From here on its interrupts arrive.
        interrupt::set_notification(parts.interrupt, parts.signal)?;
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

    /// Whether the device has taken all that was written. It interrupts when it has.
    pub fn is_written(&self) -> bool {
        !self.is_writing
    }

    /// Send the first of `bytes`, as many as there is room for: how many. None while the
    /// device has yet to take what was written before.
    pub fn write(&mut self, bytes: &[u8]) -> usize {
        if bytes.is_empty() || !self.is_written() {
            return 0;
        }
        let bytes = &bytes[..bytes.len().min(BUFFER)];
        let (to, address) = self.output.0.rest(0);
        // SAFETY: the buffer is mapped and long enough, and the device is done with it.
        unsafe { mapped::<u8>(to).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        // SAFETY: the driver's own page, which nothing touches until `is_written`. If the
        // device still reads it then, what it reads is wrong, and nothing else is.
        unsafe { self.output.1.offer(0, address, bytes.len() as u32) };
        self.is_writing = true;
        self.registers.notify(queue::OUTPUT);
        bytes.len()
    }

    /// Look at what the device did, which it interrupts for.
    ///
    /// Panics if it broke. The driver is started again then, which resets it.
    pub fn look(&mut self) {
        self.registers.take_interrupt();
        // What the device did up to here is seen below; what it does from here on interrupts
        // again.
        interrupt::acknowledge(self.interrupt).expect("virtio-serial: acknowledge");
        assert!(
            !self.registers.is_broken(),
            "virtio-serial: the device is broken"
        );

        self.look_at_input();
        while self.output.1.take().is_some() {
            self.is_writing = false;
        }
        while let Some((number, length)) = self.events.1.take() {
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
        self.arrived = 0..length.min(BUFFER);
        if self.arrived.is_empty() {
            self.offer_input();
        }
    }

    /// Do what an event of the port asks for: use the port, once the device has it.
    fn act(&mut self, message: Message) {
        match message.event {
            event::DEVICE_ADD => {
                for event in [event::PORT_READY, event::PORT_OPEN] {
                    self.request(Message {
                        port: PORT,
                        event,
                        value: 1,
                    });
                }
            }
            // Closed: the device is done with all output, whether it says so or not.
            event::PORT_OPEN if message.value == 0 => self.is_writing = false,
            _ => {}
        }
    }

    /// Tell the device something about a port.
    fn request(&mut self, message: Message) {
        while let Some((number, _)) = self.requests.1.take() {
            assert!(
                number < REQUESTS && !self.free.contains(&number),
                "virtio-serial: the device is broken"
            );
            self.free.push(number);
        }
        let number = self.free.pop();
        let number = number.expect("virtio-serial: the device doesn't listen");

        let (to, address) = self.requests.0.rest(number * size_of::<Message>());
        // SAFETY: the buffer is mapped, with room for `REQUESTS` of these, and the device
        // doesn't have this one.
        unsafe { mapped::<Message>(to).write_volatile(message) };
        let length = size_of::<Message>() as u32;
        // SAFETY: the driver's own page; nothing touches the buffer until `take` returned it.
        unsafe { self.requests.1.offer(number, address, length) };
        self.registers.notify(queue::REQUESTS);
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
        unsafe { self.input.1.offer(0, address, BUFFER as u32) };
        self.registers.notify(queue::INPUT);
    }
}

// Each kind of buffer fits what its page has besides the queue.
const _: () = assert!(EVENTS * EVENT <= BUFFER);
const _: () = assert!(REQUESTS * size_of::<Message>() <= BUFFER);
