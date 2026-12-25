//! Finding devices in the machine's device tree (`Machine::device_tree`), by the names of
//! what they are compatible with. For a device of the board's own that is all there is to
//! know: its registers don't say what they are.

use alloc::rc::Rc;
use alloc::vec::Vec;

use fdt::Fdt;
use fdt::node::FdtNode;
use sap_rt::println;

use crate::driver::Kind;
use crate::machine::{Machine, PAGE, Page};

/// A device found.
pub struct Found {
    pub kind: Kind,
    /// The physical address of its registers, and the page they are in, which other
    /// devices found may have theirs in too.
    ///
    /// TODO: a driver of one can use the others then (QEMU's Arm machine has eight virtio
    /// devices to a page). Have one driver for all of a page, before drivers aren't trusted.
    pub address: usize,
    pub page: Rc<Page>,
    /// Its interrupt line, if its driver wants to hear of it.
    pub line: Option<usize>,
}

/// The nodes of the device tree `tree` that are compatible with `name`.
pub fn nodes<'t>(tree: &'t Fdt<'t>, name: &'t str) -> impl Iterator<Item = FdtNode<'t, 't>> {
    tree.all_nodes().filter(move |node| {
        let compatible = node.compatible();
        compatible.is_some_and(|names| names.all().any(|other| other == name))
    })
}

/// The physical address of the first registers of `node`.
pub fn address(node: &FdtNode) -> Option<usize> {
    Some(node.reg()?.next()?.starting_address.addr())
}

/// Every device of `machine` that is one of `kinds`, of those that the device tree names.
pub fn devices(machine: &mut Machine, kinds: &[Kind]) -> Vec<Found> {
    let tree = machine.device_tree();
    if tree.is_empty() {
        return Vec::new();
    }
    let tree = Fdt::new(tree).expect("devices: the device tree");

    let mut found = Vec::new();
    for &kind in kinds {
        let Kind::Named(name) = kind else {
            continue;
        };
        for address in nodes(&tree, name).filter_map(|node| address(&node)) {
            // TODO: share a page between devices of the board's own, once two that have
            // drivers are in the same.
            match machine.page(address / PAGE * PAGE) {
                Ok(page) => found.push(Found {
                    kind,
                    address,
                    page: Rc::new(page),
                    line: None,
                }),
                Err(error) => println!("the device at {address:#x}: {error:?}"),
            }
        }
    }
    found
}
