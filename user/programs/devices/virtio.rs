//! Finding virtio devices. The device tree has a node for each place where one
//! may be, with the address of its registers and its interrupt line; whether
//! there is one and which kind it is, its registers say (`sap_virtio`).

use alloc::vec::Vec;

use fdt::Fdt;
use sap_rt::println;
use sap_virtio::Registers;

use crate::machine::{Error, Machine, PAGE, Page};

/// What the device tree calls such a place.
const COMPATIBLE: &str = "virtio,mmio";

/// A device found, which was reset.
pub struct Found {
    /// What kind it is (`sap_virtio::device`).
    pub kind: u32,
    /// The physical address of its registers, and the page they are in.
    pub address: usize,
    pub registers: Page,
    /// Its interrupt line.
    pub line: usize,
}

/// Every virtio device of `machine` that is one of `kinds`, in the order of their
/// addresses.
pub fn devices(machine: &mut Machine, kinds: &[u32]) -> Vec<Found> {
    let mut found = Vec::new();
    for (address, line) in places(machine.device_tree()) {
        match device(machine, address, line, kinds) {
            Ok(Some(device)) => found.push(device),
            Ok(None) => {}
            Err(error) => println!("the virtio device at {address:#x}: {error:?}"),
        }
    }
    found.sort_by_key(|device| device.address);
    found
}

/// The address and the interrupt line of each place in the device tree `tree`.
fn places(tree: &[u8]) -> Vec<(usize, usize)> {
    if tree.is_empty() {
        println!("no device tree, so no devices");
        return Vec::new();
    }
    let tree = Fdt::new(tree).expect("devices: the device tree");
    let nodes = tree.all_nodes().filter(|node| {
        let compatible = node.compatible();
        compatible.is_some_and(|names| names.all().any(|name| name == COMPATIBLE))
    });
    let places = nodes.filter_map(|node| {
        let address = node.reg()?.next()?.starting_address.addr();
        Some((address, node.interrupts()?.next()?))
    });
    places.collect()
}

/// The device at `address`, if there is one of `kinds`.
fn device(
    machine: &mut Machine,
    address: usize,
    line: usize,
    kinds: &[u32],
) -> Result<Option<Found>, Error> {
    // A driver gets a whole page: one with several devices is nobody's.
    // TODO: let a driver have those, once there is a machine like that.
    if !address.is_multiple_of(PAGE) {
        return Err(Error::Missing);
    }
    let page = machine.page(address)?;

    // SAFETY: the page is mapped until it is put back, below, after the last use
    // of this; and it is a virtio device's, as the device tree says.
    let registers = unsafe { Registers::new(page.addresses.start()) };
    let kind = registers.device().filter(|kind| kinds.contains(kind));
    let Some(kind) = kind else {
        machine.put_back(page)?;
        return Ok(None);
    };
    registers.reset();
    Ok(Some(Found {
        kind,
        address,
        registers: page,
        line,
    }))
}
