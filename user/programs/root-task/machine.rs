//! The capability to the machine's devices (`interfaces/system/machine.capnp`):
//! a CNode with what the kernel gives the root task for drivers, which are
//! device memory, interrupts and the device tree, and with some RAM for DMA.
//! Everything in it is a copy, whose original the root task keeps.

use sap_interfaces::machine_capnp::{
    DEVICE_MEMORY, DEVICE_TREE, DMA_MEMORY, DMA_MEMORY_BITS, INTERRUPT_CONTROL, SLOT_BITS,
};
use sap_rt::abi::root_task::{BootInfo, slot};
use sap_rt::abi::{object, rights};
use sap_rt::address::mapped;
use sap_rt::addresses::Addresses;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::slot;
use sap_rt::{mapping, println, vspace};

use crate::new_object;

const PAGE: usize = 4096;

/// A CNode with the machine's devices, made from the untyped memory `from`: the
/// capability to it.
pub fn make(info: &BootInfo, from: usize) -> usize {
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
    let dma = new_object(from, object::UNTYPED, DMA_MEMORY_BITS as usize);
    give(dma, DMA_MEMORY as usize);

    let memory = (info.untyped.start..info.untyped.end).zip(&info.untyped_list);
    let devices = memory.filter(|(_, region)| region.is_device != 0);
    let places = DEVICE_MEMORY as usize..1 << SLOT_BITS;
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

/// Put read-only frames, made from the untyped memory `from`, with a copy of the
/// device tree into `places`. The kernel's own don't have it at the start of a
/// page, and hold what is around it too.
fn copy_device_tree(info: &BootInfo, from: usize, places: impl ExactSizeIterator<Item = SlotRef>) {
    let pages = info.device_tree_size.div_ceil(PAGE);
    if pages > places.len() {
        println!("root task: a device tree of {pages} pages is too long");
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
    let copy = Addresses::new(1).expect("root task: an address");
    for (i, place) in (0..pages).zip(places) {
        let frame = new_object(from, object::FRAME_4K, 0);
        map(frame, copy.start(), rights::READ | rights::WRITE);

        let start = i * PAGE;
        let len = PAGE.min(info.device_tree_size - start);
        // SAFETY: both are mapped, `len` bytes from there on are the tree's in
        // one and a page of its own in the other, and nothing else uses them.
        unsafe {
            let source = mapped::<u8>(tree.start() + info.device_tree_offset + start);
            let destination = mapped::<u8>(copy.start());
            source.copy_to_nonoverlapping(destination, len);
        }

        let copied = place.copy_from(slot(frame), rights::READ);
        copied.expect("root task: a frame for the machine");
        vspace::unmap_frame(frame).expect("root task: unmap the copy");
    }
    for frame in originals {
        vspace::unmap_frame(frame).expect("root task: unmap the device tree");
    }
}
