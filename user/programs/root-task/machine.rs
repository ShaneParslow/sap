//! The capability to the machine's devices (`interfaces/system/machine.capnp`):
//! a CNode with what the kernel gives the root task for drivers, which are
//! device memory, interrupts and the device tree, and with some RAM for DMA.
//! Everything in it is a copy, whose original the root task keeps.

use sap_interfaces::machine_capnp::{
    DEVICE_MEMORY, DEVICE_TREE, DMA_MEMORY, DMA_MEMORY_BITS, INTERRUPT_CONTROL, SLOT_BITS,
};
use sap_rt::abi::root_task::{BootInfo, slot};
use sap_rt::abi::{attr, object, rights};
use sap_rt::address::mapped;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::slot;
use sap_rt::{println, vspace};

use crate::new_object;

const PAGE: usize = 4096;
/// Where the kernel's frames of the device tree are mapped while it is copied,
/// and those it is copied to.
const TREE: usize = 0x3a_0000_0000;
const TREE_COPY: usize = TREE + 0x10_0000;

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
        let new_table = || Ok(new_object(from, object::PAGE_TABLE, 0));
        let execute_never = attr::EXECUTE_NEVER;
        let mapped = vspace::map_frame_with_tables(
            frame,
            slot::VSPACE,
            address,
            granted,
            execute_never,
            new_table,
        );
        mapped.expect("root task: map the device tree");
    };
    let originals = info.device_tree.start..info.device_tree.end;
    for (i, frame) in originals.clone().enumerate() {
        map(frame, TREE + i * PAGE, rights::READ);
    }
    for (i, place) in (0..pages).zip(places) {
        let frame = new_object(from, object::FRAME_4K, 0);
        map(frame, TREE_COPY + i * PAGE, rights::READ | rights::WRITE);

        let start = i * PAGE;
        let len = PAGE.min(info.device_tree_size - start);
        // SAFETY: both are mapped, `len` bytes from there on are the tree's in
        // one and a page of its own in the other, and nothing else uses them.
        unsafe {
            let source = mapped::<u8>(TREE + info.device_tree_offset + start);
            let destination = mapped::<u8>(TREE_COPY + start);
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
