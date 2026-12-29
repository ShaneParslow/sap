//! A virtio network device (the specification, 5.1). It has a queue of buffers that it
//! fills with the frames that arrive, and one of frames to send. In front of each frame is a
//! header, for work that a device could take over from TCP/IP; this uses none of that.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::slice;

use sap_device::{Device, Memory};
use sap_ethernet::{Card, LONGEST};
use sap_rt::address::mapped;
use sap_rt::{interrupt, sys};
use sap_virtio::{Error, Offers, Queue, Registers, device};

const PAGE: usize = 4096;

/// The device has an address of its own: a feature, as a bit. It is at the start of its
/// configuration.
const HAS_ADDRESS: u64 = 1 << 5;

/// Which of the device's queues is which.
const RECEIVE: u32 = 0;
const SEND: u32 = 1;

/// The length of the header in front of each frame, all zero in those that are sent.
const HEADER: usize = 12;
/// The length of a buffer, for a header and a frame.
const BUFFER: usize = PAGE / 2;
const _: () = assert!(HEADER + LONGEST <= BUFFER);

/// How many pages of buffers there are for frames that arrive, and for those to send.
const RECEIVED_PAGES: usize = 4;
const SENT_PAGES: usize = 2;
const _: () = assert!(RECEIVED_PAGES * PAGE / BUFFER <= Queue::SIZE as usize);

/// Why a card can't be started.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the panic message")]
pub enum StartError {
    /// The registers aren't those of a virtio network device.
    NotACard,
    Device(Error),
    Access(sap_device::Error),
    Kernel(sys::Error),
}

impl From<Error> for StartError {
    fn from(error: Error) -> Self {
        StartError::Device(error)
    }
}

impl From<sap_device::Error> for StartError {
    fn from(error: sap_device::Error) -> Self {
        StartError::Access(error)
    }
}

impl From<sys::Error> for StartError {
    fn from(error: sys::Error) -> Self {
        StartError::Kernel(error)
    }
}

/// A buffer that the device uses too: where it is mapped, and its address for the device.
#[derive(Clone, Copy)]
struct Buffer {
    mapped: usize,
    address: u64,
}

/// A network device that has started.
pub struct VirtioCard {
    registers: Registers,
    interrupt: usize,
    /// Its Ethernet address.
    address: [u8; 6],
    receive: Offers,
    /// The buffers of `receive`, by their numbers there, and those of them that have a frame
    /// that wasn't taken yet, with its length, in the order they arrived.
    received: Vec<Buffer>,
    arrived: VecDeque<(usize, usize)>,
    send: Offers,
    /// The same for frames to send, and the numbers of those that the device doesn't have.
    sent: Vec<Buffer>,
    free: Vec<usize>,
}

impl VirtioCard {
    /// Start `device`, whatever state it was left in. Its interrupts signal the notification
    /// at `signal`.
    pub fn start(device: &Device, signal: usize) -> Result<Self, StartError> {
        // SAFETY: the page is mapped for good, and holds a device's registers.
        let registers = unsafe { Registers::new(device.registers(0)?) };
        if registers.device() != Some(device::NETWORK) {
            return Err(StartError::NotACard);
        }
        // This resets it.
        if registers.begin(HAS_ADDRESS)? & HAS_ADDRESS == 0 {
            return Err(Error::Features.into());
        }
        // SAFETY: so it is done with all memory it had. This program has none yet.
        unsafe { device.release_memory()? };

        let low = registers.configuration(0).to_le_bytes();
        let high = registers.configuration(4).to_le_bytes();
        let address = [low[0], low[1], low[2], low[3], high[0], high[1]];

        let queues = device.allocate(PAGE, sap_virtio::ADDRESS_BITS)?;
        let queue = |at| {
            // SAFETY: the page is mapped for good, and this and the device alone use it, each
            // queue another part of it.
            unsafe { Queue::new(queues.mapped + at, queues.address + at as u64) }
        };
        let receive = Offers::of_room(queue(0));
        let send = Offers::of_content(queue(Queue::REST)).without_interrupts();
        registers.start_queue(RECEIVE, receive.queue())?;
        registers.start_queue(SEND, send.queue())?;

        let received = buffers(
            device.allocate(RECEIVED_PAGES * PAGE, sap_virtio::ADDRESS_BITS)?,
            RECEIVED_PAGES * PAGE,
        );
        let sent = device.allocate(SENT_PAGES * PAGE, sap_virtio::ADDRESS_BITS)?;
        let sent = buffers(sent, SENT_PAGES * PAGE);
        let interrupt = device.interrupt()?;
        let mut card = VirtioCard {
            registers,
            interrupt,
            address,
            receive,
            received,
            arrived: VecDeque::new(),
            send,
            free: (0..sent.len()).collect(),
            sent,
        };

        // From here on its interrupts arrive.
        interrupt::set_notification(interrupt, signal)?;
        interrupt::acknowledge(interrupt)?;
        card.registers.ready();
        for number in 0..card.received.len() {
            card.offer(number);
        }
        card.registers.notify(RECEIVE);
        Ok(card)
    }

    /// Give the device buffer `number` of `received`, which it doesn't have.
    fn offer(&mut self, number: usize) {
        let address = self.received[number].address;
        // SAFETY: the driver's own page; the buffer is read only once `take` returned it.
        unsafe { self.receive.offer(number, address, BUFFER as u32) };
    }
}

impl Card for VirtioCard {
    fn address(&self) -> [u8; 6] {
        self.address
    }

    fn look(&mut self) {
        self.registers.take_interrupt();
        // What the device did up to here is seen below; what it does from here on interrupts
        // again.
        let acknowledged = interrupt::acknowledge(self.interrupt);
        acknowledged.expect("virtio-ethernet: acknowledge an interrupt");
        assert!(
            !self.registers.is_broken(),
            "virtio-ethernet: the device is broken"
        );

        while let Some((number, written)) = self.receive.take() {
            let is_whole = (HEADER + 1..=HEADER + LONGEST).contains(&written);
            assert!(
                number < self.received.len(),
                "virtio-ethernet: the device is broken"
            );
            match is_whole {
                true => self.arrived.push_back((number, written - HEADER)),
                false => self.offer(number),
            }
        }
    }

    fn arrived(&self) -> impl ExactSizeIterator<Item = usize> {
        self.arrived.iter().map(|&(_, length)| length)
    }

    fn first(&self) -> Option<&[u8]> {
        let &(number, length) = self.arrived.front()?;
        let from = mapped::<u8>(self.received[number].mapped + HEADER);
        // SAFETY: the buffer is mapped, with the frame in it (`look`). The device doesn't
        // have it before `take`, which needs this to be exclusive.
        Some(unsafe { slice::from_raw_parts(from, length) })
    }

    fn take(&mut self) {
        if let Some((number, _)) = self.arrived.pop_front() {
            self.offer(number);
        }
    }

    fn refill(&mut self) {
        self.registers.notify(RECEIVE);
    }

    fn send(&mut self, frame: &[u8]) -> bool {
        while let Some((number, _)) = self.send.take() {
            assert!(
                number < self.sent.len() && !self.free.contains(&number),
                "virtio-ethernet: the device is broken"
            );
            self.free.push(number);
        }
        let Some(number) = self.free.pop() else {
            return false;
        };

        let Buffer {
            mapped: to,
            address,
        } = self.sent[number];
        assert!(frame.len() <= LONGEST);
        // SAFETY: the buffer is mapped and long enough, and the device doesn't have it.
        unsafe {
            mapped::<u8>(to).write_bytes(0, HEADER);
            mapped::<u8>(to + HEADER).copy_from_nonoverlapping(frame.as_ptr(), frame.len());
        }
        let length = (HEADER + frame.len()) as u32;
        // SAFETY: the driver's own page; nothing touches the buffer until `take` says that the
        // device is done with it.
        unsafe { self.send.offer(number, address, length) };
        true
    }

    fn sent(&mut self) {
        self.registers.notify(SEND);
    }
}

/// The buffers in `memory`, which has `size` bytes.
fn buffers(memory: Memory, size: usize) -> Vec<Buffer> {
    let buffer = |at| Buffer {
        mapped: memory.mapped + at,
        address: memory.address + at as u64,
    };
    (0..size).step_by(BUFFER).map(buffer).collect()
}
