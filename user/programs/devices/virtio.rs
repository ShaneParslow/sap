//! Finding virtio devices. The device tree has a node for each place where one
//! may be, with the address of its registers and its interrupt line; whether
//! there is one and which kind it is, its registers say (`sap_virtio`).

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

use fdt::node::FdtNode;
use sap_rt::println;
use sap_virtio::Registers as VirtioRegisters;

use crate::driver::Kind;
use crate::machine::{Error, Machine, PAGE};
use crate::tree::{self, Found, Registers};

/// What the device tree calls such a place.
const COMPATIBLE: &str = "virtio,mmio";

/// Every virtio device of `machine` that is one of `kinds`, in the order of their
/// addresses.
pub fn devices(machine: &mut Machine, kinds: &[Kind]) -> Vec<Found> {
    let mut places = places(machine);
    places.sort_by_key(|place| place.address);

    let mut found = Vec::new();
    for places in places.chunk_by(|one, next| one.address / PAGE == next.address / PAGE) {
        match devices_in_page(machine, places, kinds) {
            Ok(devices) => found.extend(devices),
            Err(error) => println!("the virtio devices at {:#x}: {error:?}", places[0].address),
        }
    }
    found
}

/// A place where there may be a device.
struct Place {
    node: FdtNode<'static, 'static>,
    /// Of its registers.
    address: usize,
    /// Its interrupt line.
    line: usize,
    /// As in `Found`.
    is_coherent: bool,
}

/// Each place in the device tree of `machine`.
fn places(machine: &Machine) -> Vec<Place> {
    let Some(tree) = machine.device_tree() else {
        println!("no device tree, so no devices");
        return Vec::new();
    };
    let places = tree::nodes(tree, COMPATIBLE).filter_map(|node| {
        Some(Place {
            node,
            address: tree::address(&node)?,
            line: tree::interrupt_line(tree, &node)?,
            is_coherent: tree::is_coherent(tree, &node),
        })
    });
    places.collect()
}

/// The devices of `kinds` at `places`, which are all in one page.
fn devices_in_page(
    machine: &mut Machine,
    places: &[Place],
    kinds: &[Kind],
) -> Result<Vec<Found>, Error> {
    let page = machine.page(places[0].address)?;
    let mut devices = Vec::new();
    for place in places {
        let registers = page.addresses.start() + place.address % PAGE;
        // SAFETY: the page is mapped until it is put back, below, after the last use
        // of this; and a virtio device's registers are there, as the device tree says.
        let registers = unsafe { VirtioRegisters::new(registers) };
        let kind = registers.device().map(Kind::Virtio);
        let kind = kind.filter(|kind| kinds.contains(kind));
        if let Some(kind) = kind {
            devices.push((kind, place));
        }
    }

    if devices.is_empty() {
        machine.put_back(page)?;
        return Ok(Vec::new());
    }
    let page = Rc::new(page);
    let found = devices.into_iter().map(|(kind, place)| Found {
        kind,
        node: place.node,
        registers: vec![Registers {
            address: place.address,
            page: page.clone(),
        }],
        line: Some(place.line),
        // They have the same addresses as the CPU.
        dma_offset: 0,
        is_coherent: place.is_coherent,
        handler: None,
        memory: None,
    });
    Ok(found.collect())
}
