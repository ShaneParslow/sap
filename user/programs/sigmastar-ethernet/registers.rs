//! The registers of the Ethernet device in SigmaStar's SSD202D. Those that it has in common
//! with Atmel's AT91RM9200, whose manual describes them, are named as there; `offset` has
//! where they are. The maker's own aren't documented: what this knows of them is from the
//! maker's drivers and from trying (sap-docs, `design/ssd202d-ethernet.md`).

use sap_rt::address::mapped;
use sap_rt::sys;

/// The offsets of the registers. In memory, each is at twice its offset.
pub mod offset {
    /// Control: `super::control`.
    pub const NCR: usize = 0x00;
    /// Configuration: `super::configuration`.
    pub const NCFGR: usize = 0x04;
    /// Status: `super::MANAGEMENT_IDLE`.
    pub const NSR: usize = 0x08;
    /// Where the next frame to send is.
    pub const TAR: usize = 0x0c;
    /// Its length. Writing it hands the frame over.
    pub const TCR: usize = 0x10;
    /// The status of sending.
    pub const TSR: usize = 0x14;
    /// Where the ring is that says where frames may arrive.
    pub const RBQP: usize = 0x18;
    /// The configuration of receiving, for a way to do it that this doesn't use.
    pub const RBCFG: usize = 0x1c;
    /// The status of receiving. Writing a 1 clears a bit.
    pub const RSR: usize = 0x20;
    /// Which events there were, of `super::event`. Reading clears those that interrupt.
    pub const ISR: usize = 0x24;
    /// Writing a 1 lets an event interrupt, or no longer.
    pub const IER: usize = 0x28;
    pub const IDR: usize = 0x2c;
    /// 1 for the events that don't interrupt.
    pub const IMR: usize = 0x30;
    /// Management of what drives the cable (`super::Registers::cable`).
    pub const MAN: usize = 0x34;
    /// The device's Ethernet address: the first four bytes, then the others.
    pub const SA1L: usize = 0x98;
    pub const SA1H: usize = 0x9c;
}

/// The bits of `offset::NCR`.
pub mod control {
    pub const RECEIVE: u32 = 1 << 2;
    pub const SEND: u32 = 1 << 3;
    /// Let `offset::MAN` be used.
    pub const MANAGEMENT: u32 = 1 << 4;
    pub const CLEAR_COUNTERS: u32 = 1 << 5;
}

/// The bits of `offset::NCFGR`.
pub mod configuration {
    pub const FAST: u32 = 1 << 0;
    pub const FULL_DUPLEX: u32 = 1 << 1;
    /// Management at a 32nd of the bus's speed.
    pub const MANAGEMENT_CLOCK: u32 = 2 << 10;
}

/// The events that a driver may have interrupt.
pub mod event {
    pub const RECEIVED: u32 = 1 << 1;
    /// A frame arrived for which there was no room.
    pub const NO_ROOM: u32 = 1 << 2;
    /// A frame wasn't sent, since memory was too slow.
    pub const SENDING_FAILED: u32 = 1 << 4;
    /// Memory couldn't be read or written.
    pub const BUS_ERROR: u32 = 1 << 11;
}

/// In `offset::NSR`: `offset::MAN` is done.
const MANAGEMENT_IDLE: u32 = 1 << 2;

/// The bits of `offset::TSR` of which there is one for each frame that it has room for, and
/// `ROOM_FULL` more.
const ROOM: u32 = 0b1_1111_1001_1000;
const ROOM_FULL: u32 = 4;
/// How many frames it has room for at once.
pub const MOST_SENT: usize = 4;

/// The registers of the device.
pub struct Registers {
    setup: usize,
    registers: usize,
}

impl Registers {
    /// Those of which the ones that take 16 bits are mapped at `setup`, and those that take
    /// 32 at `registers`.
    ///
    /// # Safety
    /// Both must be such a device's, and stay mapped, readable and writable, while this is
    /// used.
    pub unsafe fn new(setup: usize, registers: usize) -> Self {
        Registers { setup, registers }
    }

    /// The register at `offset`.
    pub fn read(&self, offset: usize) -> u32 {
        let register = mapped::<u32>(self.registers + 2 * offset);
        // SAFETY: a register (`new`).
        unsafe { register.read_volatile() }
    }

    pub fn write(&self, offset: usize, value: u32) {
        let register = mapped::<u32>(self.registers + 2 * offset);
        // SAFETY: a register (`new`).
        unsafe { register.write_volatile(value) };
    }

    /// Write 16 bits of the maker's own registers, those at `offset`.
    fn set_up(&self, offset: usize, value: u16) {
        let register = mapped::<u16>(self.setup + 2 * offset);
        // SAFETY: a register (`new`).
        unsafe { register.write_volatile(value) };
    }

    /// Set the maker's own registers as this driver needs them: receiving with a ring as the
    /// AT91RM9200 has it. The firmware has done so too.
    pub fn use_ring(&self) {
        self.set_up(0x13a, 0x0100);
        self.set_up(0x104, 1);
        self.set_up(0x106, 0);
    }

    /// How many frames the device has that it hasn't sent.
    pub fn sending(&self) -> usize {
        let room = (self.read(offset::TSR) & ROOM).count_ones();
        MOST_SENT - (room.saturating_sub(ROOM_FULL) as usize).min(MOST_SENT)
    }

    /// Register `register` of what drives the cable, as the standard for those numbers them.
    /// `control::MANAGEMENT` must be on. It takes some 20 microseconds; None if it isn't over
    /// by `latest`.
    fn cable(&self, register: u32, latest: u64) -> Option<u32> {
        // It is number 0 of those that there could be.
        const READ: u32 = 0x6002_0000;
        const REGISTER_AT: u32 = 18;

        self.write(offset::MAN, READ | register << REGISTER_AT);
        while self.read(offset::NSR) & MANAGEMENT_IDLE == 0 {
            if sys::time() > latest {
                return None;
            }
        }
        Some(self.read(offset::MAN) & 0xffff)
    }

    /// What the two ends of the cable have agreed on, or that nobody is at the other end. None
    /// if the device doesn't say by `latest`.
    pub fn link(&self, latest: u64) -> Option<Link> {
        const STATUS: u32 = 1;
        const AGREED: u32 = 1 << 5;
        const OWN_ABILITIES: u32 = 4;
        const OTHERS_ABILITIES: u32 = 5;
        // The abilities, from the best, and what they are.
        const ABILITIES: [(u32, Link); 4] = [
            (1 << 8, Link::new(100, true)),
            (1 << 7, Link::new(100, false)),
            (1 << 6, Link::new(10, true)),
            (1 << 5, Link::new(10, false)),
        ];

        // The bit of the status that is for the link is always 1.
        if self.cable(STATUS, latest)? & AGREED == 0 {
            return Some(Link::Down);
        }
        let common = self.cable(OWN_ABILITIES, latest)? & self.cable(OTHERS_ABILITIES, latest)?;
        let best = ABILITIES.iter().find(|(ability, _)| common & ability != 0);
        Some(best.map_or(Link::Down, |&(_, link)| link))
    }
}

/// The state of the connection to whatever is at the other end of the cable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Down,
    Up {
        megabits: u32,
        /// Both ends may send at once.
        full_duplex: bool,
    },
}

impl Link {
    const fn new(megabits: u32, full_duplex: bool) -> Self {
        Link::Up {
            megabits,
            full_duplex,
        }
    }
}
