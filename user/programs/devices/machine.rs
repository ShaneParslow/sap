//! The machine's devices, from the capability to them
//! (`interfaces/system/machine.capnp`): the device tree to read, and pages of
//! registers, interrupt handlers and memory for DMA to take out one by one.
//!
//! What is taken is made from copies of the capabilities in the machine, and
//! `Machine::open` revokes those first, so it ends the use of everything that an
//! earlier device manager took and gave to its drivers.

use alloc::vec::Vec;

use sap_interfaces::machine_capnp::{
    DEVICE_MEMORY, DEVICE_TREE, DMA_MEMORY, INTERRUPT_CONTROL, SLOT_BITS,
};
use sap_rt::abi::{object, rights};
use sap_rt::address::mapped;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::{self, slot};
use sap_rt::sys;
use sap_rt::{account, interrupt, mapping, untyped};

pub const PAGE: usize = 4096;
const PAGE_BITS: usize = 12;

/// Where the device tree is mapped, and the pages of registers.
const TREE: usize = 0x30_0000_0000;
const REGISTERS: usize = 0x31_0000_0000;

/// Why something of the machine's can't be had.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code, reason = "read by the messages that say so")]
pub enum Error {
    /// The machine doesn't have it, or this program has given it out.
    Missing,
    /// This program has no slots left.
    Slots,
    Account(account::Error),
    Kernel(sys::Error),
}

impl From<account::Error> for Error {
    fn from(error: account::Error) -> Self {
        Error::Account(error)
    }
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

/// Device memory that nothing was made from yet.
struct Block {
    address: usize,
    bits: usize,
    /// The untyped memory: still in the machine, or in a slot of this program's.
    place: SlotRef,
}

impl Block {
    fn contains(&self, address: usize) -> bool {
        address >> self.bits == self.address >> self.bits
    }
}

/// A page of a device's registers, mapped for this program.
pub struct Page {
    pub frame: usize,
    /// Where it is mapped.
    pub mapped: usize,
    block: Block,
}

pub struct Machine {
    /// The capability to the CNode.
    cnode: usize,
    /// All device memory that wasn't taken.
    blocks: Vec<Block>,
    /// This program's copy of the interrupt control capability.
    control: usize,
    /// Its length, in pages.
    tree_pages: usize,
    /// Where the next page of registers is mapped.
    next_page: usize,
}

/// Slot `index` of the machine at `cnode`.
fn place(cnode: usize, index: usize) -> SlotRef {
    SlotRef {
        root: cnode,
        index,
        depth: SLOT_BITS as usize,
    }
}

/// The slots of the machine at `cnode` from `first` to the first empty one, each
/// with what is in it.
fn filled(cnode: usize, first: u32) -> impl Iterator<Item = (SlotRef, sap_rt::cnode::Identity)> {
    let places = (first as usize..1 << SLOT_BITS).map(move |index| place(cnode, index));
    places.map_while(|place| Some((place, place.identify().ok()?)))
}

/// An empty slot, of this program's.
fn new_slot() -> Result<usize, Error> {
    slots::alloc().ok_or(Error::Slots)
}

impl Machine {
    /// The machine at the capability `cnode`, with nothing taken from it, except
    /// the memory for DMA (`dma_memory`).
    pub fn open(cnode: usize) -> Result<Self, Error> {
        let mut blocks = Vec::new();
        for (place, identity) in filled(cnode, DEVICE_MEMORY) {
            place.revoke()?;
            blocks.push(Block {
                address: identity.paddr,
                bits: identity.size_bits,
                place,
            });
        }

        let original = place(cnode, INTERRUPT_CONTROL as usize);
        original.revoke()?;
        let control = new_slot()?;
        slot(control).copy_from(original, rights::ALL)?;

        let mut tree_pages = 0;
        let frames = DEVICE_MEMORY - DEVICE_TREE;
        for (place, _) in filled(cnode, DEVICE_TREE).take(frames as usize) {
            let frame = new_slot()?;
            slot(frame).copy_from(place, rights::READ)?;
            mapping::map(frame, TREE + tree_pages * PAGE, rights::READ)?;
            tree_pages += 1;
        }
        Ok(Machine {
            cnode,
            blocks,
            control,
            tree_pages,
            next_page: REGISTERS,
        })
    }

    /// The device tree, in whole pages; empty if there is none.
    pub fn device_tree(&self) -> &'static [u8] {
        // SAFETY: mapped by `open` for as long as the program runs, and nobody
        // can write to it.
        unsafe { core::slice::from_raw_parts(mapped(TREE), self.tree_pages * PAGE) }
    }

    /// The page of device memory at physical address `address`.
    pub fn page(&mut self, address: usize) -> Result<Page, Error> {
        let is_in = |block: &Block| block.contains(address);
        let block = self.blocks.iter().position(is_in).ok_or(Error::Missing)?;
        let block = self.blocks.swap_remove(block);
        let block = self.split(block, address)?;

        let frame = new_slot()?;
        untyped::retype(block.place.index, object::FRAME_4K, 0, slot(frame), 1)?;
        let at = self.next_page;
        mapping::map(frame, at, rights::READ | rights::WRITE)?;
        self.next_page += PAGE;
        Ok(Page {
            frame,
            mapped: at,
            block,
        })
    }

    /// The page at `address` of `block`, in a slot of this program's. The rest of
    /// it goes back to the blocks.
    fn split(&mut self, mut block: Block, address: usize) -> Result<Block, Error> {
        // What is in the machine stays there, to revoke.
        if block.place.root == self.cnode {
            let copy = slot(new_slot()?);
            copy.copy_from(block.place, rights::ALL)?;
            block.place = copy;
        }

        while block.bits > PAGE_BITS {
            let bits = block.bits - 1;
            let halves = slots::alloc_range(2).ok_or(Error::Slots)?;
            untyped::retype(block.place.index, object::UNTYPED, bits, slot(halves), 2)?;
            let [low, high] = [0, 1].map(|half| Block {
                address: block.address + (half << bits),
                bits,
                place: slot(halves + half),
            });
            let (this, other) = if low.contains(address) {
                (low, high)
            } else {
                (high, low)
            };
            self.blocks.push(other);
            block = this;
        }
        Ok(block)
    }

    /// Give a page back that isn't used after all.
    pub fn put_back(&mut self, page: Page) -> Result<(), Error> {
        page.block.place.revoke()?;
        slots::free(page.frame);
        self.blocks.push(page.block);
        Ok(())
    }

    /// The handler of interrupt line `line`.
    pub fn interrupt(&self, line: usize) -> Result<usize, Error> {
        let handler = new_slot()?;
        interrupt::make_handler(self.control, line, slot(handler))?;
        Ok(handler)
    }

    /// The memory for DMA, all of it unused. Only once every device that an
    /// earlier driver may have started is reset: this takes it from them, and a
    /// device would go on writing.
    pub fn dma_memory(&self) -> Result<DmaMemory, Error> {
        let original = place(self.cnode, DMA_MEMORY as usize);
        original.revoke()?;
        let copy = new_slot()?;
        slot(copy).copy_from(original, rights::ALL)?;
        Ok(DmaMemory { untyped: copy })
    }
}

/// Memory that devices may read and write by themselves.
pub struct DmaMemory {
    untyped: usize,
}

impl DmaMemory {
    /// A page of it, zeroed: a frame. As it is the machine's and not a driver's
    /// or this program's, it isn't used for anything else when they end.
    pub fn frame(&mut self) -> Result<usize, Error> {
        let frame = new_slot()?;
        untyped::retype(self.untyped, object::FRAME_4K, 0, slot(frame), 1)?;
        Ok(frame)
    }
}
