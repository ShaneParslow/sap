//! The machine's devices, from the capability to them
//! (`interfaces/system/machine.capnp`): the device tree to read, and pages of
//! registers, interrupt handlers and memory for DMA to take out one by one.
//!
//! Registers and interrupts are made from copies of the capabilities in the machine, and
//! `Machine::open` revokes those first, so it ends the use of all of them that an
//! earlier device manager took and gave to its drivers.
//!
//! Memory isn't taken back then, as the devices may still write to it. Each device has a
//! memory account that stays in the machine (`Machine::memory_of`), so a device manager
//! that starts again finds it, and empties it once the device was reset.

use alloc::boxed::Box;
use alloc::vec::Vec;

use fdt::Fdt;
use sap_devicetree::Reach;
use sap_interfaces::machine_capnp::{
    ACCOUNT_OWNERS, DEVICE_ACCOUNTS, DEVICE_MEMORY, DEVICE_TREE, DMA_ACCOUNT, INTERRUPT_CONTROL,
    SLOT_BITS,
};
use sap_rt::abi::{object, rights};
use sap_rt::account::Status;
use sap_rt::address::mapped;
use sap_rt::addresses::Addresses;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::{self, OwnedSlot, slot};
use sap_rt::sys;
use sap_rt::{account, interrupt, mapping, untyped};

pub const PAGE: usize = 4096;
const PAGE_BITS: usize = 12;

/// How many devices can have memory for DMA: as many as the machine has pairs of slots for.
/// TODO: more, once there is a machine with that many.
const MOST_WITH_MEMORY: usize = ((1 << SLOT_BITS) - DEVICE_ACCOUNTS as usize) / 2;
const _: () = assert!(MOST_WITH_MEMORY * size_of::<u64>() <= PAGE);

/// How much memory a device is sure to get, if there is as much set aside for all of them,
/// and how much it may have, in bytes: what its driver declares.
#[derive(Clone, Copy)]
pub struct MemoryTerms {
    pub reservation: u64,
    pub limit: u64,
}

/// Why something of the machine's can't be had.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code, reason = "read by the messages that say so")]
pub enum Error {
    /// The machine doesn't have it, or this program has given it out.
    Missing,
    /// This program has no slots left.
    Slots,
    /// There is no memory that the device can use.
    OutOfReach,
    /// The device tree says something about the device that can't be.
    Described(sap_devicetree::Error),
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
    pub addresses: Addresses,
    block: Block,
}

pub struct Machine {
    /// The capability to the CNode.
    cnode: usize,
    /// All device memory that wasn't taken.
    blocks: Vec<Block>,
    /// This program's copy of the interrupt control capability.
    control: usize,
    /// The device tree, if there is one.
    tree: Option<&'static Fdt<'static>>,
    /// The account for DMA, and where the page is mapped that says whose its children are.
    account: usize,
    owners: usize,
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

/// A copy of the capability at `from` with `granted` rights, in a slot of this program's.
fn copy_of(from: SlotRef, granted: usize) -> Result<usize, Error> {
    let copy = new_slot()?;
    slot(copy).copy_from(from, granted)?;
    Ok(copy)
}

/// The device tree in the machine at `cnode`, if there is one, mapped for as long as this
/// program runs.
fn device_tree(cnode: usize) -> Result<Option<&'static Fdt<'static>>, Error> {
    let mut frames = Vec::new();
    let most = DEVICE_MEMORY - DEVICE_TREE;
    for (place, _) in filled(cnode, DEVICE_TREE).take(most as usize) {
        frames.push(copy_of(place, rights::READ)?);
    }
    if frames.is_empty() {
        return Ok(None);
    }

    let tree = mapping::map_for_good(&frames, rights::READ)?;
    // SAFETY: mapped for as long as the program runs, and nobody can write to it.
    let tree = unsafe { core::slice::from_raw_parts(mapped(tree), frames.len() * PAGE) };
    let tree = Fdt::new(tree).expect("devices: the device tree");
    Ok(Some(Box::leak(Box::new(tree))))
}

impl Machine {
    /// The machine at the capability `cnode`, with nothing taken from it, except the memory
    /// that devices have.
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
        let control = copy_of(original, rights::ALL)?;

        let granted = rights::READ | rights::WRITE;
        let owners = copy_of(place(cnode, ACCOUNT_OWNERS as usize), granted)?;
        Ok(Machine {
            cnode,
            blocks,
            control,
            tree: device_tree(cnode)?,
            account: copy_of(place(cnode, DMA_ACCOUNT as usize), rights::ALL)?,
            owners: mapping::map_for_good(&[owners], granted)?,
        })
    }

    /// The device tree, if there is one.
    pub fn device_tree(&self) -> Option<&'static Fdt<'static>> {
        self.tree
    }

    /// The page of device memory at physical address `address`.
    pub fn page(&mut self, address: usize) -> Result<Page, Error> {
        let is_in = |block: &Block| block.contains(address);
        let block = self.blocks.iter().position(is_in).ok_or(Error::Missing)?;
        let block = self.blocks.swap_remove(block);
        let block = self.split(block, address)?;

        let frame = new_slot()?;
        untyped::retype(block.place.index, object::FRAME_4K, 0, slot(frame), 1)?;
        let addresses = Addresses::new(1)?;
        mapping::map(frame, addresses.start(), rights::READ | rights::WRITE)?;
        Ok(Page {
            frame,
            addresses,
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

    /// The memory that the device has whose first registers are at `address`: that which it
    /// had from an earlier driver, or none yet. It gets the limit in `terms`.
    pub fn memory_of(&self, address: usize, terms: MemoryTerms) -> Result<DeviceMemory, Error> {
        let owners = mapped::<u64>(self.owners);
        for pair in 0..MOST_WITH_MEMORY {
            // SAFETY: the page is mapped for good, only this program has it, and `pair` is
            // in it.
            let owner = unsafe { &mut *owners.add(pair) };
            if *owner != 0 && *owner != address as u64 {
                continue;
            }

            // Written first: if this program ends before there is an account, the next one
            // finds the device here and makes it.
            *owner = address as u64;
            let account = DEVICE_ACCOUNTS as usize + 2 * pair;
            let first = place(self.cnode, account);
            let is_new = first.identify().is_err();
            if is_new {
                let MemoryTerms { reservation, limit } = terms;
                // What is set aside may be promised to others already.
                account::child(self.account, reservation, limit, first)
                    .or_else(|_| account::child(self.account, 0, limit, first))?;
            }

            let memory = DeviceMemory {
                account: copy_of(first, rights::ALL)?,
                control: copy_of(place(self.cnode, account + 1), rights::ALL)?,
            };
            if !is_new {
                memory.set_limit(terms.limit)?;
            }
            return Ok(memory);
        }
        Err(Error::Missing)
    }
}

/// Memory that a device may read and write by itself. As it is the machine's and not a
/// driver's or this program's, it isn't used for anything else when they end.
pub struct DeviceMemory {
    /// The account it comes from, and that account's control.
    account: usize,
    control: usize,
}

impl DeviceMemory {
    /// Let the device have `limit` bytes, or what is reserved for it, if that is more. An
    /// earlier driver may have declared something else.
    fn set_limit(&self, limit: u64) -> Result<(), Error> {
        let reserved = account::usage(self.account)?.reservation;
        Ok(account::set_limit(self.control, limit.max(reserved))?)
    }

    /// Take all of it back. Only once the device was reset, as it would go on writing.
    pub fn release(&self) -> Result<(), Error> {
        Ok(account::revoke(self.control)?)
    }

    /// `count` pages of it more, one after the other and zeroed, somewhere in `reach`, the
    /// first part of it that has room: frames, in the slots from `first` on, and the address
    /// of the first for the device.
    pub fn allocate(
        &self,
        count: usize,
        reach: impl Iterator<Item = Reach>,
        first: usize,
    ) -> Result<u64, Error> {
        let memory = OwnedSlot::empty().ok_or(Error::Slots)?;
        let bits = PAGE_BITS as u32 + count.next_power_of_two().trailing_zeros();

        let mut allocated = Err(Error::OutOfReach);
        for part in reach {
            let within = part.memory..part.memory.saturating_add(part.length);
            let to = slot(memory.number());
            let chunk = account::allocate_within(self.account, bits as u8, within, to);
            let has_none = matches!(chunk, Err(account::Error::Refused(Status::OutOfMemory)));
            allocated = chunk
                .map(|chunk| chunk.paddr - part.memory + part.device)
                .map_err(Error::from);
            if !has_none {
                break;
            }
        }
        let address = allocated?;

        // The capability to the chunk isn't needed after this: the memory manager has its
        // own, to take it back by.
        untyped::retype(memory.number(), object::FRAME_4K, 0, slot(first), count)?;
        Ok(address)
    }
}
