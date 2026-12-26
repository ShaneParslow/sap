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

/// SigmaStar's interrupt controllers, which are between devices and the GIC.
const SIGMASTAR: &str = "mstar,mst-intc";
/// The first of the GIC's lines that all CPUs share; those before are each CPU's own.
const FIRST_SHARED: usize = 32;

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
    tree.all_nodes().filter(move |node| is_a(node, name))
}

/// Whether `node` is compatible with `name`.
fn is_a(node: &FdtNode, name: &str) -> bool {
    let names = node.compatible();
    names.is_some_and(|names| names.all().any(|other| other == name))
}

/// The physical address of the first registers of `node`.
pub fn address(node: &FdtNode) -> Option<usize> {
    Some(node.reg()?.next()?.starting_address.addr())
}

/// The interrupt line of `node`, as the machine's interrupt controller numbers them, if it has
/// one. The device tree has the number at the controller that the device is connected to.
pub fn interrupt_line(tree: &Fdt, node: &FdtNode) -> Option<usize> {
    let line = node.property("interrupts")?.value;
    let first = words(line).next()?;
    let (second, third) = (words(line).nth(1), words(line).nth(2));

    // What is left out is as in the node around it; here, that is always the root.
    let root = tree.find_node("/")?;
    let controller = node.interrupt_parent().or_else(|| root.interrupt_parent());
    let is_sigmastar = controller.is_some_and(|controller| is_a(&controller, SIGMASTAR));
    match (first, second, third) {
        // RISC-V's PLIC: the line.
        (line, None, None) => Some(line),
        // SigmaStar's own: the number among those of this controller, which arrive at the
        // GIC as a range of its shared lines.
        (0, Some(number), Some(_)) if is_sigmastar => {
            let range = controller?.property("mstar,irqs-map-range")?.value;
            let (first, last) = (words(range).next()?, words(range).nth(1)?);
            let line = first.checked_add(number)?;
            (line <= last).then_some(FIRST_SHARED + line)
        }
        // Arm's GIC: shared by all CPUs, the number among those, and how the line signals.
        (0, Some(number), Some(_)) => Some(FIRST_SHARED + number),
        _ => None,
    }
}

/// The numbers in a property's `value`.
fn words(value: &[u8]) -> impl Iterator<Item = usize> {
    let words = value.chunks_exact(4);
    words.map(|word| u32::from_be_bytes([word[0], word[1], word[2], word[3]]) as usize)
}

/// Every device of `machine` that is one of `kinds`, of those that the device tree names.
pub fn devices(machine: &mut Machine, kinds: &[Kind]) -> Vec<Found> {
    let tree = machine.device_tree();
    if tree.is_empty() {
        return Vec::new();
    }
    let tree = Fdt::new(tree).expect("devices: the device tree");

    // Several devices may have their registers in one page.
    let mut pages: Vec<(usize, Rc<Page>)> = Vec::new();
    let mut found = Vec::new();
    for &kind in kinds {
        let Kind::Named(name) = kind else {
            continue;
        };
        for address in nodes(&tree, name).filter_map(|node| address(&node)) {
            let start = address / PAGE * PAGE;
            let taken = pages.iter().find(|&&(other, _)| other == start);
            let page = match taken {
                Some((_, page)) => page.clone(),
                None => match machine.page(start) {
                    Ok(page) => {
                        let page = Rc::new(page);
                        pages.push((start, page.clone()));
                        page
                    }
                    Err(error) => {
                        println!("the device at {address:#x}: {error:?}");
                        continue;
                    }
                },
            };
            found.push(Found {
                kind,
                address,
                page,
                line: None,
            });
        }
    }
    found
}
