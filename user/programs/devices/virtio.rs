//! Finding virtio devices. The device tree has a node for each place where one
//! may be, with the address of its registers and its interrupt line; whether
//! there is one and which kind it is, its registers say (`sap_virtio`).

use alloc::rc::Rc;
use alloc::vec::Vec;

use fdt::Fdt;
use fdt::node::FdtNode;
use sap_rt::println;
use sap_virtio::Registers;

use crate::machine::{Error, Machine, PAGE, Page};

/// What the device tree calls such a place.
const COMPATIBLE: &str = "virtio,mmio";

/// A device found, which was reset.
pub struct Found {
    /// What kind it is (`sap_virtio::device`).
    pub kind: u32,
    /// The physical address of its registers, and the page they are in, which other
    /// devices found may have theirs in too.
    ///
    /// TODO: a driver of one can use the others then (QEMU's Arm machine has eight to a
    /// page). Have one driver for all of a page, before drivers aren't trusted.
    pub address: usize,
    pub page: Rc<Page>,
    /// Its interrupt line.
    pub line: usize,
}

/// Every virtio device of `machine` that is one of `kinds`, in the order of their
/// addresses.
pub fn devices(machine: &mut Machine, kinds: &[u32]) -> Vec<Found> {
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
    let tree = Fdt::new(tree).expect("devices: the device tree");
    let nodes = tree.all_nodes().filter(|node| {
        let compatible = node.compatible();
        compatible.is_some_and(|names| names.all().any(|name| name == COMPATIBLE))
    });
    let places = nodes.filter_map(|node| {
        let address = node.reg()?.next()?.starting_address.addr();
        Some((address, interrupt_line(&node)?))
    });
    places.collect()
}

/// The interrupt line of `node`, as the machine's interrupt controller numbers them. How
/// the device tree says that is up to the controller.
fn interrupt_line(node: &FdtNode) -> Option<usize> {
    let words = node.property("interrupts")?.value.chunks_exact(4);
    let mut words = words.map(|word| u32::from_be_bytes([word[0], word[1], word[2], word[3]]));
    match (words.next()?, words.next(), words.next()) {
        // RISC-V's PLIC: the line.
        (line, None, None) => Some(line as usize),
        // Arm's GIC: shared by all CPUs, the number among those, after the 32 of each
        // CPU, and how the line signals.
        (0, Some(number), Some(_)) => Some(32 + number as usize),
        _ => None,
    }
}

/// The devices of `kinds` at `places`, the address and the interrupt line of each, which
/// are all in one page.
fn devices_in_page(
    machine: &mut Machine,
    places: &[(usize, usize)],
    kinds: &[u32],
) -> Result<Vec<Found>, Error> {
    let page = machine.page(places[0].0)?;
    let mut devices = Vec::new();
    for &(address, line) in places {
        // SAFETY: the page is mapped until it is put back, below, after the last use
        // of this; and a virtio device's registers are there, as the device tree says.
        let registers = unsafe { Registers::new(page.addresses.start() + address % PAGE) };
        let kind = registers.device().filter(|kind| kinds.contains(kind));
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
        address,
        page: page.clone(),
        line,
    });
    Ok(found.collect())
}
