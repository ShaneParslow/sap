//! The Ethernet device as a card (`sap_ethernet::Card`). A ring in memory says where frames
//! may arrive; those to send are handed over one by one, through registers.
//!
//! The device doesn't look into the CPU's caches, so all memory that it uses is mapped past
//! them, and `sys::drain_writes` comes before anything that has it read some.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::slice;

use sap_ethernet::{Card, LONGEST};
use sap_rt::abi::rights;
use sap_rt::address::mapped;
use sap_rt::timers::Timer;
use sap_rt::{interrupt, mapping, println, sys, timer, vspace};

use crate::registers::{Link, MOST_SENT, Registers, configuration, control, event, offset};

const PAGE: usize = 4096;
/// The length of a buffer, for a frame and the checksum behind it.
const BUFFER: usize = PAGE / 2;
const _: () = assert!(LONGEST + CHECKSUM <= BUFFER);
/// The length of the checksum that the device leaves behind each frame that arrived.
const CHECKSUM: usize = 4;

/// How many pages of buffers there are for frames that arrive, and for those to send.
pub const RECEIVED_PAGES: usize = 4;
pub const SENT_PAGES: usize = 2;
const _: () = assert!(SENT_PAGES * PAGE / BUFFER == MOST_SENT);

/// The events that interrupt.
const EVENTS: u32 = event::RECEIVED | event::NO_ROOM | event::SENDING_FAILED | event::BUS_ERROR;
/// What the control register has while the device runs.
const RUNNING: u32 = control::RECEIVE | control::SEND | control::MANAGEMENT;

/// The capabilities a card is made of, and what else there is to know about it.
pub struct Parts {
    /// The frames with its registers, those that take 16 bits and those that take 32, and
    /// where they are in them; and the handler of its interrupt.
    pub setup: usize,
    pub setup_offset: usize,
    pub registers: usize,
    pub registers_offset: usize,
    pub interrupt: usize,
    /// What the interrupt is to signal, and a timer that wakes the program as that does.
    pub signal: usize,
    pub timer: Timer,
    /// Units of time in a second.
    pub timer_hz: u64,
    /// Frames of RAM for the device: one for the ring, and the others for buffers.
    pub ring: usize,
    pub received: [usize; RECEIVED_PAGES],
    pub sent: [usize; SENT_PAGES],
    /// What to add to a physical address for the device's.
    pub dma_offset: u32,
    /// The Ethernet address it is to have, unless it keeps its own.
    pub address: Option<[u8; 6]>,
}

/// A buffer that the device uses too: where it is mapped, and its address for the device.
#[derive(Clone, Copy)]
struct Buffer {
    mapped: usize,
    address: u32,
}

/// The ring: for each buffer where a frame may arrive, two words that say where it is and
/// whose turn it is, and what arrived.
struct Ring {
    words: *mut u32,
}

impl Ring {
    /// In the first word, beside the address: a frame has arrived. The buffer is the
    /// driver's until it takes this away.
    const ARRIVED: u32 = 1 << 0;
    /// This is the last of the ring.
    const LAST: u32 = 1 << 1;
    /// The part of the second word that is the frame's length, with its checksum.
    const LENGTH: u32 = (1 << 11) - 1;

    fn read(&self, index: usize) -> u32 {
        // SAFETY: the page is mapped for good, and `index` in it.
        unsafe { self.words.add(index).read_volatile() }
    }

    fn write(&self, index: usize, value: u32) {
        // SAFETY: as in `read`.
        unsafe { self.words.add(index).write_volatile(value) };
    }

    /// Have it offer the device all of `buffers`.
    fn fill(&self, buffers: &[Buffer]) {
        for (number, buffer) in buffers.iter().enumerate() {
            let is_last = number + 1 == buffers.len();
            self.write(2 * number + 1, 0);
            self.write(
                2 * number,
                buffer.address | if is_last { Self::LAST } else { 0 },
            );
        }
    }

    /// The length of the frame in buffer `number`, if one has arrived.
    fn arrived(&self, number: usize) -> Option<usize> {
        if self.read(2 * number) & Self::ARRIVED == 0 {
            return None;
        }
        // The rest was written before that, so it is to be read after.
        sys::device_fence();
        let length = self.read(2 * number + 1) & Self::LENGTH;
        Some((length as usize).saturating_sub(CHECKSUM))
    }

    /// Give buffer `number` back to the device, which sees it after `sys::drain_writes`.
    fn give_back(&self, number: usize) {
        self.write(2 * number, self.read(2 * number) & !Self::ARRIVED);
    }
}

/// The Ethernet device, which has started.
pub struct SigmastarCard {
    registers: Registers,
    interrupt: usize,
    /// Its Ethernet address.
    address: [u8; 6],
    timer: Timer,
    timer_hz: u64,
    /// The state of the cable when it was looked at last, and when to do so again.
    link: Link,
    look_at_link: u64,
    ring: Ring,
    /// The buffers of the ring; which one the next frame arrives in; and those with a frame
    /// that wasn't taken yet, with its length, in the order they arrived.
    received: Vec<Buffer>,
    next_received: usize,
    arrived: VecDeque<(usize, usize)>,
    /// The buffers for frames to send, which are used in turn; the one for the next frame;
    /// and those that the device hasn't heard of yet, with their frames' lengths.
    sent: Vec<Buffer>,
    next_sent: usize,
    unsent: VecDeque<(usize, usize)>,
}

impl SigmastarCard {
    /// Start the device made of `parts`, whatever state it was left in.
    pub fn start(parts: Parts) -> Result<Self, sys::Error> {
        let granted = rights::READ | rights::WRITE;
        let pages = mapping::map_for_good(&[parts.setup, parts.registers], granted)?;
        // SAFETY: the pages are mapped for good, and the device manager found such a device's
        // registers there.
        let registers = unsafe {
            Registers::new(
                pages + parts.setup_offset,
                pages + PAGE + parts.registers_offset,
            )
        };

        // Stopped, it is done with all of the memory.
        registers.write(offset::NCR, 0);
        registers.write(offset::IDR, !0);
        registers.read(offset::ISR);
        registers.write(offset::RSR, !0);
        registers.use_ring();

        if let Some([a, b, c, d, e, f]) = parts.address {
            registers.write(offset::SA1L, u32::from_le_bytes([a, b, c, d]));
            registers.write(offset::SA1H, u32::from_le_bytes([e, f, 0, 0]));
        }
        let [a, b, c, d] = registers.read(offset::SA1L).to_le_bytes();
        let [e, f, ..] = registers.read(offset::SA1H).to_le_bytes();

        let received = buffers(&parts.received, parts.dma_offset)?;
        let ring = buffers(&[parts.ring], parts.dma_offset)?[0];
        let ring_address = ring.address;
        let ring = Ring {
            words: mapped(ring.mapped),
        };
        ring.fill(&received);
        sys::drain_writes();
        registers.write(offset::RBCFG, 0);
        registers.write(offset::RBQP, ring_address);

        let mut card = SigmastarCard {
            registers,
            interrupt: parts.interrupt,
            address: [a, b, c, d, e, f],
            timer: parts.timer,
            timer_hz: parts.timer_hz,
            link: Link::Down,
            look_at_link: 0,
            ring,
            received,
            next_received: 0,
            arrived: VecDeque::new(),
            sent: buffers(&parts.sent, parts.dma_offset)?,
            next_sent: 0,
            unsent: VecDeque::new(),
        };

        // From here on its interrupts arrive.
        interrupt::set_notification(parts.interrupt, parts.signal)?;
        interrupt::acknowledge(parts.interrupt)?;
        card.registers.write(offset::IER, EVENTS);
        card.registers
            .write(offset::NCR, control::MANAGEMENT | control::CLEAR_COUNTERS);
        card.look_at_link();
        card.registers.write(offset::NCR, RUNNING);
        Ok(card)
    }

    /// Look, once a second, at what is at the other end of the cable, and send at the speed
    /// that was agreed on with it. The device doesn't interrupt for that.
    ///
    /// TODO: 10 Mbit/s needs more registers set, says the maker's driver: without, only the
    /// start of a long frame arrives.
    fn look_at_link(&mut self) {
        let now = sys::time();
        if now < self.look_at_link {
            return;
        }
        self.look_at_link = now + self.timer_hz;
        let set = timer::Alarm::new(self.timer.number()).signal_by(self.look_at_link);
        set.expect("sigmastar-ethernet: its timer");

        let latest = now + self.timer_hz / 100;
        let link = self.registers.link(latest);
        let link = link.expect("sigmastar-ethernet: the device is broken");
        if link == self.link {
            return;
        }
        self.link = link;
        let Link::Up {
            megabits,
            full_duplex,
        } = link
        else {
            println!("the cable leads nowhere");
            return;
        };
        let duplex = if full_duplex { "full" } else { "half" };
        println!("the cable has {megabits} Mbit/s, {duplex} duplex");
        let fast = if megabits == 100 {
            configuration::FAST
        } else {
            0
        };
        let both = if full_duplex {
            configuration::FULL_DUPLEX
        } else {
            0
        };
        let configuration = configuration::MANAGEMENT_CLOCK | fast | both;
        self.registers.write(offset::NCFGR, configuration);
    }

    /// Have it send again after it couldn't read a frame in time: the maker's driver does it
    /// like this.
    fn restart_sending(&self) {
        println!("a frame wasn't sent, as memory was too slow");
        self.registers.write(offset::NCR, RUNNING & !control::SEND);
        let until = sys::time() + self.timer_hz / 1000;
        while sys::time() < until {}
        self.registers.write(offset::NCR, RUNNING);
    }
}

impl Card for SigmastarCard {
    fn address(&self) -> [u8; 6] {
        self.address
    }

    fn look(&mut self) {
        // Reading clears only the events that interrupt; the others stay for good.
        let events = self.registers.read(offset::ISR) & EVENTS;
        // What the device did up to here is seen below; what it does from here on interrupts
        // again.
        let acknowledged = interrupt::acknowledge(self.interrupt);
        acknowledged.expect("sigmastar-ethernet: acknowledge an interrupt");
        assert!(
            events & event::BUS_ERROR == 0,
            "sigmastar-ethernet: the device couldn't use memory"
        );
        if events & event::SENDING_FAILED != 0 {
            self.restart_sending();
        }

        let mut is_given_back = false;
        // At most all of them: the first may have arrived again, and wasn't taken yet.
        while self.arrived.len() < self.received.len() {
            let number = self.next_received;
            let Some(length) = self.ring.arrived(number) else {
                break;
            };
            self.next_received = (number + 1) % self.received.len();
            if (1..=LONGEST).contains(&length) {
                self.arrived.push_back((number, length));
            } else {
                self.ring.give_back(number);
                is_given_back = true;
            }
        }
        if is_given_back {
            self.refill();
        }
        self.look_at_link();
    }

    fn arrived(&self) -> impl ExactSizeIterator<Item = usize> {
        self.arrived.iter().map(|&(_, length)| length)
    }

    fn first(&self) -> Option<&[u8]> {
        let &(number, length) = self.arrived.front()?;
        let from = mapped::<u8>(self.received[number].mapped);
        // SAFETY: the buffer is mapped, with the frame in it (`look`). The device doesn't
        // have it before `take`, which needs this to be exclusive.
        Some(unsafe { slice::from_raw_parts(from, length) })
    }

    fn take(&mut self) {
        if let Some((number, _)) = self.arrived.pop_front() {
            self.ring.give_back(number);
        }
    }

    fn refill(&mut self) {
        sys::drain_writes();
    }

    fn send(&mut self, frame: &[u8]) -> bool {
        // The buffers are used in turn and sent in that order, so this is one that the device
        // is done with unless it has them all.
        if self.registers.sending() + self.unsent.len() >= self.sent.len() {
            return false;
        }
        let number = self.next_sent;
        self.next_sent = (number + 1) % self.sent.len();

        assert!(frame.len() <= LONGEST);
        let to = mapped::<u8>(self.sent[number].mapped);
        // SAFETY: the buffer is mapped and long enough, and the device doesn't have it.
        unsafe { to.copy_from_nonoverlapping(frame.as_ptr(), frame.len()) };
        self.unsent.push_back((number, frame.len()));
        true
    }

    fn sent(&mut self) {
        sys::drain_writes();
        for (number, length) in self.unsent.drain(..) {
            let address = self.sent[number].address;
            self.registers.write(offset::TAR, address);
            self.registers.write(offset::TCR, length as u32);
        }
    }
}

/// The buffers in the pages of `frames`, which it maps, past the caches. The device's
/// addresses are the physical ones with `dma_offset` added.
fn buffers(frames: &[usize], dma_offset: u32) -> Result<Vec<Buffer>, sys::Error> {
    let mut buffers = Vec::new();
    for &frame in frames {
        let page = mapping::map_uncached_for_good(&[frame], rights::READ | rights::WRITE)?;
        let address = (vspace::frame_address(frame)? as u32).wrapping_add(dma_offset);
        for at in (0..PAGE).step_by(BUFFER) {
            buffers.push(Buffer {
                mapped: page + at,
                address: address + at as u32,
            });
        }
    }
    Ok(buffers)
}
