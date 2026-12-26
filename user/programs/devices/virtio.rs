//! Finding virtio devices. The device tree has a node for each place where one
//! may be, with the address of its registers and its interrupt line; whether
//! there is one and which kind it is, its registers say (`sap_virtio`).

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

use fdt::Fdt;
use sap_rt::println;
use sap_virtio::Registers as VirtioRegisters;

use crate::driver::Kind;
use crate::machine::{Error, Machine, PAGE};
use crate::tree::{self, Found, Registers};

/// What the device tree calls such a place.
const COMPATIBLE: &str = "virtio,mmio";

/// Every virtio device of `machine` that is one of `kinds`, in the order of their
/// addresses. Each was reset.
pub fn devices(machine: &mut Machine, kinds: &[Kind]) -> Vec<Found> {
    let mut places = places(machine.device_tree());
    places.sort();

    let mut found = Vec::new();
    for places in places.chunk_by(|one, next| one.0 / PAGE == next.0 / PAGE) {
        match devices_in_page(machine, places, kinds) {
            Ok(devices) => found.extend(devices),
            Err(error) => println!("the virtio devices at {:#x}: {error:?}", places[0].0),
        }
    }
    found
}

/// The address and the interrupt line of each place in the device tree `tree`.
fn places(tree: &[u8]) -> Vec<(usize, usize)> {
    if tree.is_empty() {
        println!("no device tree, so no devices");
        return Vec::new();
    }
    let tree = &Fdt::new(tree).expect("devices: the device tree");
    let places = tree::nodes(tree, COMPATIBLE)
        .filter_map(|node| Some((tree::address(&node)?, tree::interrupt_line(tree, &node)?)));
    places.collect()
}

/// The devices of `kinds` at `places`, the address and the interrupt line of each, which
/// are all in one page.
fn devices_in_page(
    machine: &mut Machine,
    places: &[(usize, usize)],
    kinds: &[Kind],
) -> Result<Vec<Found>, Error> {
    let page = machine.page(places[0].0)?;
    let mut devices = Vec::new();
    for &(address, line) in places {
        // SAFETY: the page is mapped until it is put back, below, after the last use
        // of this; and a virtio device's registers are there, as the device tree says.
        let registers = unsafe { VirtioRegisters::new(page.addresses.start() + address % PAGE) };
        let kind = registers.device().map(Kind::Virtio);
        let kind = kind.filter(|kind| kinds.contains(kind));
        if let Some(kind) = kind {
            registers.reset();
            devices.push((kind, address, line));
        }
    }

    if devices.is_empty() {
        machine.put_back(page)?;
        return Ok(Vec::new());
    }
    let page = Rc::new(page);
    let found = devices.into_iter().map(|(kind, address, line)| Found {
        kind,
        registers: vec![Registers {
            address,
            page: page.clone(),
        }],
        line: Some(line),
        // They have the same addresses as the CPU.
        dma_offset: 0,
        // They have one of their own.
        ethernet_address: None,
    });
    Ok(found.collect())
}
