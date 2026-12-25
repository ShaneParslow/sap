//! A device's registers over MMIO (the specification, 4.2.2), and the steps
//! that start it with them (3.1).

use sap_sys::address::mapped;
use sap_sys::sys;

use crate::Queue;

/// Offsets of the registers used here. Each is 32 bits.
mod offset {
    pub const MAGIC: usize = 0x000;
    pub const VERSION: usize = 0x004;
    pub const DEVICE: usize = 0x008;
    pub const DEVICE_FEATURES: usize = 0x010;
    pub const DEVICE_FEATURES_SELECT: usize = 0x014;
    pub const DRIVER_FEATURES: usize = 0x020;
    pub const DRIVER_FEATURES_SELECT: usize = 0x024;
    pub const QUEUE_SELECT: usize = 0x030;
    pub const QUEUE_SIZE_MAX: usize = 0x034;
    pub const QUEUE_SIZE: usize = 0x038;
    pub const QUEUE_READY: usize = 0x044;
    pub const QUEUE_NOTIFY: usize = 0x050;
    pub const INTERRUPT_STATUS: usize = 0x060;
    pub const INTERRUPT_ACKNOWLEDGE: usize = 0x064;
    pub const STATUS: usize = 0x070;
    /// The physical addresses of a queue's three parts, each in two halves, the
    /// lower first.
    pub const QUEUE_DESCRIPTORS: usize = 0x080;
    pub const QUEUE_AVAILABLE: usize = 0x090;
    pub const QUEUE_USED: usize = 0x0a0;
    /// Where what is particular to the kind of device starts.
    pub const CONFIGURATION: usize = 0x100;
}

/// What the first register of every virtio device reads: "virt".
const MAGIC: u32 = 0x7472_6976;
/// The version of these registers that the specification describes. Version 1
/// is an older interface, which QEMU has by default.
const VERSION: u32 = 2;

/// Bits of the status register: how far the driver has got.
mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
    /// The device can't go on until it is reset.
    pub const NEEDS_RESET: u32 = 64;
}

/// The kinds of device used here (the specification, 5).
pub mod device {
    /// Network cards.
    pub const NETWORK: u32 = 1;
    pub const BLOCK: u32 = 2;
    /// Serial ports, and consoles.
    pub const CONSOLE: u32 = 3;
    /// Sources of random bytes.
    pub const ENTROPY: u32 = 4;
}

/// Features any device may have, as bits (the specification, 6).
pub mod feature {
    /// It follows the specification rather than what came before.
    pub const VERSION_1: u64 = 1 << 32;
}

/// Why a device can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// It lacks a feature that the driver needs, or refused those it chose.
    Features,
    /// It doesn't have the queue, or not as long a one.
    Queue,
}

/// The registers of a virtio device.
#[derive(Debug)]
pub struct Registers {
    address: usize,
}

impl Registers {
    /// The registers mapped at `address`.
    ///
    /// # Safety
    /// They must stay mapped, readable and writable, while this is used, and be
    /// a virtio device's.
    pub unsafe fn new(address: usize) -> Self {
        Registers { address }
    }

    fn read(&self, offset: usize) -> u32 {
        // SAFETY: the registers are mapped (`new`), and `offset` is one of
        // theirs. Reading them has no effect on memory.
        unsafe { mapped::<u32>(self.address + offset).read_volatile() }
    }

    fn write(&self, offset: usize, value: u32) {
        // SAFETY: as in `read`. What a write makes the device do to memory is
        // for `start_queue` and `notify` to answer for.
        unsafe { mapped::<u32>(self.address + offset).write_volatile(value) }
    }

    /// What kind of device it is (`device`); none if there is no device in this
    /// place, or it has only the older interface.
    pub fn device(&self) -> Option<u32> {
        let is_known = self.read(offset::MAGIC) == MAGIC && self.read(offset::VERSION) == VERSION;
        let device = self.read(offset::DEVICE);
        (is_known && device != 0).then_some(device)
    }

    /// Stop the device: once this returns, it neither writes to memory nor
    /// interrupts, and has forgotten its queues.
    pub fn reset(&self) {
        self.write(offset::STATUS, 0);
        while self.read(offset::STATUS) != 0 {
            sys::yield_now();
        }
    }

    /// Whether the device can't go on until it is reset.
    pub fn is_broken(&self) -> bool {
        self.read(offset::STATUS) & status::NEEDS_RESET != 0
    }

    fn add_status(&self, bits: u32) {
        self.write(offset::STATUS, self.read(offset::STATUS) | bits);
    }

    /// Reset the device and choose its features: those of `wanted` that it has,
    /// which are returned, and `feature::VERSION_1`, which it must.
    pub fn begin(&self, wanted: u64) -> Result<u64, Error> {
        self.reset();
        self.add_status(status::ACKNOWLEDGE);
        self.add_status(status::DRIVER);

        let mut offered = 0;
        for half in 0..2 {
            self.write(offset::DEVICE_FEATURES_SELECT, half);
            offered |= u64::from(self.read(offset::DEVICE_FEATURES)) << (32 * half);
        }
        if offered & feature::VERSION_1 == 0 {
            return Err(Error::Features);
        }
        let chosen = offered & (wanted | feature::VERSION_1);
        for (half, bits) in [(0, chosen as u32), (1, (chosen >> 32) as u32)] {
            self.write(offset::DRIVER_FEATURES_SELECT, half);
            self.write(offset::DRIVER_FEATURES, bits);
        }

        self.add_status(status::FEATURES_OK);
        if self.read(offset::STATUS) & status::FEATURES_OK == 0 {
            return Err(Error::Features);
        }
        Ok(chosen)
    }

    /// Give the device `queue` as its queue `index`, between `begin` and `ready`.
    pub fn start_queue(&self, index: u32, queue: &Queue) -> Result<(), Error> {
        self.write(offset::QUEUE_SELECT, index);
        let is_free = self.read(offset::QUEUE_READY) == 0;
        if !is_free || self.read(offset::QUEUE_SIZE_MAX) < u32::from(Queue::SIZE) {
            return Err(Error::Queue);
        }

        self.write(offset::QUEUE_SIZE, Queue::SIZE.into());
        for (register, address) in [
            (offset::QUEUE_DESCRIPTORS, queue.descriptors()),
            (offset::QUEUE_AVAILABLE, queue.available()),
            (offset::QUEUE_USED, queue.used()),
        ] {
            self.write(register, address as u32);
            self.write(register + 4, (address >> 32) as u32);
        }
        self.write(offset::QUEUE_READY, 1);
        Ok(())
    }

    /// The device has all it needs, and may start.
    pub fn ready(&self) {
        self.add_status(status::DRIVER_OK);
    }

    /// Tell the device that there is something new in its queue `index`.
    pub fn notify(&self, index: u32) {
        // It must see what was written to the queue before it hears of it.
        sys::device_fence();
        self.write(offset::QUEUE_NOTIFY, index);
    }

    /// Take back the device's interrupt, so that it can raise the next.
    pub fn take_interrupt(&self) {
        let raised = self.read(offset::INTERRUPT_STATUS);
        self.write(offset::INTERRUPT_ACKNOWLEDGE, raised);
        // What the interrupt was for is looked at after this.
        sys::device_fence();
    }

    /// The 32 bits at `at` of the configuration that this kind of device has.
    pub fn configuration(&self, at: usize) -> u32 {
        self.read(offset::CONFIGURATION + at)
    }
}
