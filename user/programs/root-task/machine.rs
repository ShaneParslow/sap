//! The capability to the machine's devices (`interfaces/system/machine.capnp`):
//! a CNode with what the kernel gives the root task for drivers, which are
//! device memory, interrupts and the device tree, and with a memory account for DMA.
//! Everything in it is a copy, whose original the root task keeps.

use sap_interfaces::machine_capnp::{
    ACCOUNT_OWNERS, DEVICE_ACCOUNTS, DEVICE_MEMORY, DEVICE_TREE, DMA_ACCOUNT, INTERRUPT_CONTROL,
    SLOT_BITS,
};
use sap_rt::abi::root_task::{BootInfo, slot};
use sap_rt::abi::{object, rights};
use sap_rt::address::mapped;
use sap_rt::addresses::Addresses;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::slot;
use sap_rt::{account, mapping, println, slots, vspace};

use crate::new_object;
use header::Header;

const PAGE: usize = 4096;

/// How much memory there is always for devices to use by themselves, in bytes. They may have
/// more, as long as the machine has some.
const DMA_MEMORY: u64 = 1 << 20;

/// A CNode with the machine's devices, made from the untyped memory `from`, with memory for
/// them from the account `memory`: the capability to it.
pub fn make(info: &BootInfo, from: usize, memory: usize) -> usize {
    let machine = new_object(from, object::CNODE, SLOT_BITS as usize);
    let place = |index: usize| SlotRef {
        root: machine,
        index,
        depth: SLOT_BITS as usize,
    };
    let give = |cap: usize, index: usize| {
        let copied = place(index).copy_from(slot(cap), rights::ALL);
        copied.expect("root task: a capability for the machine");
    };

    give(slot::INTERRUPT_CONTROL, INTERRUPT_CONTROL as usize);
    give(
        new_object(from, object::FRAME_4K, 0),
        ACCOUNT_OWNERS as usize,
    );
    give(dma_account(memory), DMA_ACCOUNT as usize);

    let memory = (info.untyped.start..info.untyped.end).zip(&info.untyped_list);
    let devices = memory.filter(|(_, region)| region.is_device != 0);
    let places = DEVICE_MEMORY as usize..DEVICE_ACCOUNTS as usize;
    if devices.clone().count() > places.len() {
        println!("root task: more device memory than the machine has slots for");
    }
    for ((cap, _), index) in devices.zip(places) {
        give(cap, index);
    }

    let places = (DEVICE_TREE as usize..DEVICE_MEMORY as usize).map(place);
    copy_device_tree(info, from, places);
    machine
}

/// A child of the account `parent`, for the memory that devices use by themselves.
fn dma_account(parent: usize) -> usize {
    let limit = account::usage(parent)
        .expect("root task: the root account")
        .limit;
    // The control, in the second slot, isn't used: this account is there as long as the
    // machine runs.
    let account = slots::alloc_range(2).expect("root task: slots for an account");
    let made = account::child(parent, DMA_MEMORY, limit, slot(account));
    made.expect("root task: an account for DMA");
    account
}

/// Of a device tree's header, 32-bit big-endian numbers, those that say how long the
/// tree is, as indices (Devicetree Specification, 5.2).
mod header {
    /// The bytes of the whole tree, with any that nothing uses.
    pub const TOTAL_SIZE: usize = 1;
    pub const STRUCTURE_OFFSET: usize = 2;
    pub const STRINGS_OFFSET: usize = 3;
    pub const STRINGS_SIZE: usize = 8;
    pub const STRUCTURE_SIZE: usize = 9;
    /// All of it.
    pub type Header = [[u8; 4]; 10];
}

/// How many bytes of the device tree with header `words` something is in: up to the end
/// of its structure or its strings, one of which comes last.
fn used_size(words: &Header) -> usize {
    let number = |index: usize| u32::from_be_bytes(words[index]) as usize;
    let structure = number(header::STRUCTURE_OFFSET) + number(header::STRUCTURE_SIZE);
    let strings = number(header::STRINGS_OFFSET) + number(header::STRINGS_SIZE);
    structure.max(strings)
}

/// Put read-only frames, made from the untyped memory `from`, with a copy of the
/// device tree into `places`. The kernel's own don't have it at the start of a
/// page, and hold what is around it too. The copy ends where the tree's contents do, as
/// there may be much more: QEMU's Arm machine makes it 1 MiB for 8 KiB of them.
fn copy_device_tree(info: &BootInfo, from: usize, places: impl ExactSizeIterator<Item = SlotRef>) {
    if info.device_tree_size == 0 {
        return;
    }

    let map = |frame: usize, address: usize, granted: usize| {
        let mapped = mapping::map(frame, address, granted);
        mapped.expect("root task: map the device tree");
    };
    let originals = info.device_tree.start..info.device_tree.end;
    let tree = Addresses::new(originals.len()).expect("root task: addresses");
    for (i, frame) in originals.clone().enumerate() {
        map(frame, tree.page(i), rights::READ);
    }

    let start_of_tree = tree.start() + info.device_tree_offset;
    // SAFETY: the tree is mapped, which the kernel has read, so its header is there.
    let mut words = unsafe { mapped::<Header>(start_of_tree).read() };
    let size = used_size(&words).min(info.device_tree_size);
    words[header::TOTAL_SIZE] = (size as u32).to_be_bytes();

    let mut pages = size.div_ceil(PAGE);
    if pages > places.len() {
        println!("root task: a device tree of {pages} pages is too long");
        pages = 0;
    }
    let copy = Addresses::new(1).expect("root task: an address");
    for (i, place) in (0..pages).zip(places) {
        let frame = new_object(from, object::FRAME_4K, 0);
        map(frame, copy.start(), rights::READ | rights::WRITE);

        let start = i * PAGE;
        let len = PAGE.min(size - start);
        // SAFETY: both are mapped, `len` bytes from there on are the tree's in
        // one and a page of its own in the other, and nothing else uses them.
        unsafe {
            let source = mapped::<u8>(start_of_tree + start);
            let destination = mapped::<u8>(copy.start());
            source.copy_to_nonoverlapping(destination, len);
        }
        if i == 0 {
            // SAFETY: the copy is still mapped, and longer than a header.
            unsafe { mapped::<Header>(copy.start()).write(words) };
        }

        let copied = place.copy_from(slot(frame), rights::READ);
        copied.expect("root task: a frame for the machine");
        vspace::unmap_frame(frame).expect("root task: unmap the copy");
    }
    for frame in originals {
        vspace::unmap_frame(frame).expect("root task: unmap the device tree");
    }
}
