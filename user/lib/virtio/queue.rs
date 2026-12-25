//! A queue between a driver and its device (the specification, 2.7: "split
//! virtqueues"), in memory that both have. It has three parts: a table of
//! *descriptors*, each of a buffer in physical memory; the *available* ring,
//! where the driver says which descriptors are to be used; and the *used* ring,
//! where the device says which it is done with. A request is a chain of
//! descriptors.
//!
//! `Queue` is for requests that the driver makes one at a time. `Offers` is for a queue of
//! buffers that the device gives back one by one: empty ones, which it fills when it has
//! something to say, or full ones, which it is done with when it has read them.
//!
//! TODO: several requests at once in a `Queue`: it has one chain, always from descriptor
//! 0.
//! TODO: on machines whose devices don't see the processor's caches (the D1),
//! write them back and drop them around each request.

use core::ptr::{self, NonNull};
use core::sync::atomic::{Ordering, fence};

use sap_sys::address::mapped;

/// Flags of a descriptor.
const NEXT: u16 = 1;
const DEVICE_WRITES: u16 = 2;

/// The flag of an available ring that the device isn't to interrupt when it is done with a
/// buffer.
const NO_INTERRUPT: u16 = 1;

const SIZE: usize = Queue::SIZE as usize;

#[repr(C)]
struct Descriptor {
    address: u64,
    length: u32,
    flags: u16,
    /// The descriptor after this one in its chain, if `flags` has `NEXT`.
    next: u16,
}

/// The available ring: `index` counts all chains ever put in it, and the one
/// with count `i` starts at descriptor `ring[i % SIZE]`.
#[repr(C)]
struct Available {
    flags: u16,
    index: u16,
    ring: [u16; SIZE],
}

/// The used ring, whose `index` counts the same way.
#[repr(C, align(4))]
struct Used {
    flags: u16,
    index: u16,
    ring: [UsedChain; SIZE],
}

#[repr(C)]
struct UsedChain {
    /// The descriptor the chain starts at.
    first: u32,
    /// How many bytes the device wrote.
    written: u32,
}

/// The parts as they lie in memory.
#[repr(C, align(16))]
struct Shared {
    descriptors: [Descriptor; SIZE],
    available: Available,
    used: Used,
}

const _: () = assert!(size_of::<Shared>() <= Queue::REST);

/// A piece of physical memory for the device to read, or to write.
#[derive(Clone, Copy, Debug)]
pub struct Buffer {
    pub address: u64,
    pub length: u32,
    pub device_writes: bool,
}

/// A queue whose device does one request at a time.
pub struct Queue {
    shared: NonNull<Shared>,
    /// Where they are in physical memory.
    address: u64,
    /// How many requests the device was given.
    submitted: u16,
}

impl Queue {
    /// How many descriptors it has: the longest request.
    pub const SIZE: u16 = 8;
    /// How many bytes it takes: where the part of a page starts that a queue at its start
    /// doesn't use.
    pub const REST: usize = 1024;

    /// An empty queue in the `REST` bytes mapped at `at`, whose physical address is
    /// `address`: a multiple of `REST`, and all in one page.
    ///
    /// # Safety
    /// They must stay mapped, readable and writable, while this is used, and be used by
    /// nothing else but the device that gets this queue, which must be reset if it has
    /// another there.
    pub unsafe fn new(at: usize, address: usize) -> Self {
        assert!(at.is_multiple_of(Self::REST));
        let shared = NonNull::new(mapped::<Shared>(at)).expect("virtio: a queue at 0");
        // SAFETY: the memory is there and nobody else's (the caller's promise);
        // all bytes zero is an empty queue.
        unsafe { shared.write_bytes(0, 1) };
        Queue {
            shared,
            address: address as u64,
            submitted: 0,
        }
    }

    /// The physical addresses of its parts.
    pub(crate) fn descriptors(&self) -> u64 {
        self.address + core::mem::offset_of!(Shared, descriptors) as u64
    }

    pub(crate) fn available(&self) -> u64 {
        self.address + core::mem::offset_of!(Shared, available) as u64
    }

    pub(crate) fn used(&self) -> u64 {
        self.address + core::mem::offset_of!(Shared, used) as u64
    }

    /// Make `buffers`, in order, the next request. The device hears of it by
    /// `Registers::notify`, and it is done once `is_done`.
    ///
    /// Panics unless the last one is done, and there are 1 to `SIZE` buffers.
    ///
    /// # Safety
    /// The device reads and writes the buffers until then: they must be this
    /// driver's, and used by nothing else.
    pub unsafe fn submit(&mut self, buffers: &[Buffer]) {
        assert!(self.is_done(), "virtio: a request is under way");
        assert!(!buffers.is_empty() && buffers.len() <= SIZE);

        for (i, buffer) in buffers.iter().enumerate() {
            let next = (i + 1 < buffers.len()).then_some(i + 1);
            self.describe(i, buffer, next);
        }
        self.make_available(0);
    }

    /// Make descriptor `index` that of `buffer`, with descriptor `next` after it in its
    /// chain. The chain isn't under way.
    fn describe(&mut self, index: usize, buffer: &Buffer, next: Option<usize>) {
        let writes = if buffer.device_writes {
            DEVICE_WRITES
        } else {
            0
        };
        let descriptor = Descriptor {
            address: buffer.address,
            length: buffer.length,
            flags: writes | if next.is_some() { NEXT } else { 0 },
            next: next.unwrap_or(0) as u16,
        };
        let shared = self.shared.as_ptr();
        // SAFETY: in the queue's memory (`new`), and the index is checked. The device reads the
        // descriptors of requests under way only.
        unsafe { ptr::write_volatile(&raw mut (*shared).descriptors[index], descriptor) };
    }

    /// Put the chain that starts at descriptor `first` in the available ring.
    fn make_available(&mut self, first: usize) {
        let shared = self.shared.as_ptr();
        let place = usize::from(self.submitted) % SIZE;
        self.submitted = self.submitted.wrapping_add(1);
        // SAFETY: in the queue's memory. The device reads a place of the ring once the
        // index is past it, which it sees only after the rest.
        unsafe {
            ptr::write_volatile(&raw mut (*shared).available.ring[place], first as u16);
            fence(Ordering::Release);
            ptr::write_volatile(&raw mut (*shared).available.index, self.submitted);
        }
    }

    /// Whether the device is done with every request. What it wrote can then be
    /// read.
    pub fn is_done(&self) -> bool {
        self.used_index() == self.submitted
    }

    /// How many requests the device is done with, of all there ever were.
    fn used_index(&self) -> u16 {
        // SAFETY: in the queue's memory (`new`); the device may write it meanwhile, which
        // a volatile read allows.
        let used = unsafe { ptr::read_volatile(&raw const (*self.shared.as_ptr()).used.index) };
        fence(Ordering::Acquire);
        used
    }
}

/// A queue of buffers that the device fills when it has something to say, or that it
/// reads, and gives back when it is done with them.
pub struct Offers {
    queue: Queue,
    /// Whether it fills them.
    device_writes: bool,
    /// How many of those that the device gave back were taken.
    taken: u16,
}

impl Offers {
    /// Buffers for the device to fill, none yet, in `queue`, which is new.
    pub fn of_room(queue: Queue) -> Self {
        Offers {
            queue,
            device_writes: true,
            taken: 0,
        }
    }

    /// Buffers for the device to read, none yet, in `queue`, which is new.
    pub fn of_content(queue: Queue) -> Self {
        Offers {
            queue,
            device_writes: false,
            taken: 0,
        }
    }

    /// The same, whose device doesn't interrupt when it is done with one: the driver looks
    /// when it needs one. For a queue that the device has yet to hear of.
    pub fn without_interrupts(self) -> Self {
        let shared = self.queue.shared.as_ptr();
        // SAFETY: in the queue's memory (`Queue::new`).
        unsafe { ptr::write_volatile(&raw mut (*shared).available.flags, NO_INTERRUPT) };
        self
    }

    /// The queue, to give the device.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// Offer the memory at physical address `address`, of `length` bytes, as buffer
    /// `number`, below `Queue::SIZE`. The device hears of it by `Registers::notify`.
    ///
    /// # Safety
    /// The device writes or reads there until `take` returns the number, which must not be
    /// on offer now: the memory must be this driver's, and used by nothing else.
    pub unsafe fn offer(&mut self, number: usize, address: u64, length: u32) {
        let buffer = Buffer {
            address,
            length,
            device_writes: self.device_writes,
        };
        self.queue.describe(number, &buffer, None);
        self.queue.make_available(number);
    }

    /// The next buffer that the device is done with: its number, and how many bytes it
    /// wrote, as it says.
    pub fn take(&mut self) -> Option<(usize, usize)> {
        if self.queue.used_index() == self.taken {
            return None;
        }
        let place = usize::from(self.taken) % SIZE;
        self.taken = self.taken.wrapping_add(1);
        let shared = self.queue.shared.as_ptr();
        // SAFETY: in the queue's memory (`Queue::new`). The device is past this place, and
        // doesn't write it again before as many buffers are offered.
        let used = unsafe { ptr::read_volatile(&raw const (*shared).used.ring[place]) };
        Some((used.first as usize, used.written as usize))
    }
}
