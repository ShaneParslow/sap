//! Finding virtio devices. The device tree has a node for each place where one
//! may be, with the address of its registers and its interrupt line; whether
//! there is one and which kind it is, its registers say (`sap_virtio`).

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

use sap_devicetree::Node;
use sap_rt::println;
use sap_virtio::Registers as VirtioRegisters;

use crate::driver::{self, Drivers};
use crate::machine::{Error, Machine, PAGE};
use crate::tree::{self, Found, Registers};

/// What the device tree calls such a place.
const COMPATIBLE: &str = "virtio,mmio";

/// Every virtio device of `machine` that one of `drivers` is for, in the order of their
/// addresses.
pub fn devices(machine: &mut Machine, drivers: &Drivers) -> Vec<Found> {
    let mut places = places(machine);
    places.sort_by_key(|place| place.address);

    let mut found = Vec::new();
    for places in places.chunk_by(|one, next| one.address / PAGE == next.address / PAGE) {
        match devices_in_page(machine, places, drivers) {
            Ok(devices) => found.extend(devices),
            Err(error) => println!("the virtio devices at {:#x}: {error:?}", places[0].address),
        }
    }
    found
}

/// A place where there may be a device.
struct Place {
    node: Node<'static>,
    /// Of its registers.
    address: usize,
}

/// Each place in the device tree of `machine`.
fn places(machine: &Machine) -> Vec<Place> {
    let Some(tree) = machine.device_tree() else {
        println!("no device tree, so no devices");
        return Vec::new();
    };
    let nodes = sap_devicetree::nodes(tree).into_iter();
    let is_place = |node: &Node| node.compatible().any(|name| name == COMPATIBLE);
    let nodes = nodes.filter(|node| is_place(node) && node.is_available());
    let places = nodes.filter_map(|node| match tree::addresses(&node) {
        Ok(addresses) => {
            let address = *addresses.first()?;
            Some(Place { node, address })
        }
        Err(error) => {
            println!("the place {}: {error:?}", node.node().name);
            None
        }
    });
    places.collect()
}

/// The devices at `places`, which are all in one page, that one of `drivers` is for.
fn devices_in_page(
    machine: &mut Machine,
    places: &[Place],
    drivers: &Drivers,
) -> Result<Vec<Found>, Error> {
    let page = machine.page(places[0].address)?;
    let mut devices = Vec::new();
    for place in places {
        let registers = page.addresses.start() + place.address % PAGE;
        // SAFETY: the page is mapped until it is put back, below, after the last use
        // of this; and a virtio device's registers are there, as the device tree says.
        let registers = unsafe { VirtioRegisters::new(registers) };
        let name = registers.device().map(driver::virtio);
        if let Some(matched) = drivers.for_device(name) {
            devices.push((matched, place));
        }
    }

    if devices.is_empty() {
        machine.put_back(page)?;
        return Ok(Vec::new());
    }
    let page = Rc::new(page);
    let found = devices.into_iter().map(|(matched, place)| {
        let registers = vec![Registers {
            address: place.address,
            page: page.clone(),
        }];
        Found::new(place.node.clone(), registers, matched).map_err(Error::Described)
    });
    found.collect()
}
