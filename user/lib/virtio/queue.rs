//! A queue between a driver and its device (the specification, 2.7: "split
//! virtqueues"), in one page that both have. It has three parts: a table of
//! *descriptors*, each of a buffer in physical memory; the *available* ring,
//! where the driver says which descriptors are to be used; and the *used* ring,
//! where the device says which it is done with. A request is a chain of
//! descriptors.
//!
//! `Queue` is for requests that the driver makes one at a time. `Offers` is for a queue
//! in which the device says something whenever it has something to say, for which it
//! needs buffers beforehand.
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

/// The parts as they lie in the page.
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
    /// Where the page is in physical memory.
    address: u64,
    /// How many requests the device was given.
    submitted: u16,
}

impl Queue {
    /// How many descriptors it has: the longest request.
    pub const SIZE: u16 = 8;
    /// Where the part of the page starts that the queue doesn't use.
    pub const REST: usize = 1024;

    /// An empty queue in the page mapped at `page`, whose physical address is
    /// `address`.
    ///
    /// # Safety
    /// The page must stay mapped, readable and writable, while this is used, and
    /// its first `REST` bytes be used by nothing else but the device that gets
    /// this queue, which must be reset if it has another there.
    pub unsafe fn new(page: usize, address: usize) -> Self {
        let shared = NonNull::new(mapped::<Shared>(page)).expect("virtio: a page at 0");
        // SAFETY: the page is there and nobody else's (the caller's promise);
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
        // SAFETY: in the page (`new`), and the index is checked. The device reads the
        // descriptors of requests under way only.
        unsafe { ptr::write_volatile(&raw mut (*shared).descriptors[index], descriptor) };
    }

    /// Put the chain that starts at descriptor `first` in the available ring.
    fn make_available(&mut self, first: usize) {
        let shared = self.shared.as_ptr();
        let place = usize::from(self.submitted) % SIZE;
        self.submitted = self.submitted.wrapping_add(1);
        // SAFETY: in the page. The device reads a place of the ring once the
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
        // SAFETY: in the page (`new`); the device may write it meanwhile, which
        // a volatile read allows.
        let used = unsafe { ptr::read_volatile(&raw const (*self.shared.as_ptr()).used.index) };
        fence(Ordering::Acquire);
        used
    }
}

/// A queue of buffers that the device fills, one after the other, when it has something
/// to say.
pub struct Offers {
    queue: Queue,
    /// How many buffers the device filled that were taken.
    taken: u16,
}

impl Offers {
    /// Offer nothing yet in `queue`, which is new.
    pub fn new(queue: Queue) -> Self {
        Offers { queue, taken: 0 }
    }

    /// The queue, to give the device.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// Offer the memory at physical address `address`, of `length` bytes, as buffer
    /// `number`, below `Queue::SIZE`. The device hears of it by `Registers::notify`.
    ///
    /// # Safety
    /// The device writes there until `take` returns the number, which must not be on
    /// offer now: the memory must be this driver's, and used by nothing else.
    pub unsafe fn offer(&mut self, number: usize, address: u64, length: u32) {
        let buffer = Buffer {
            address,
            length,
            device_writes: true,
        };
        self.queue.describe(number, &buffer, None);
        self.queue.make_available(number);
    }

    /// The next buffer that the device filled: its number, and how many bytes it wrote,
    /// as it says.
    pub fn take(&mut self) -> Option<(usize, usize)> {
        if self.queue.used_index() == self.taken {
            return None;
        }
        let place = usize::from(self.taken) % SIZE;
        self.taken = self.taken.wrapping_add(1);
        let shared = self.queue.shared.as_ptr();
        // SAFETY: in the page (`Queue::new`). The device is past this place, and
        // doesn't write it again before as many buffers are offered.
        let used = unsafe { ptr::read_volatile(&raw const (*shared).used.ring[place]) };
        Some((used.first as usize, used.written as usize))
    }
}
