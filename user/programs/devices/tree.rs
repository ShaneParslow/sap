//! Finding devices in the machine's device tree (`Machine::device_tree`), by the names of
//! what they are compatible with. For a device of the board's own that is all there is to
//! know: its registers don't say what they are.

use alloc::rc::Rc;
use alloc::vec::Vec;

use fdt::Fdt;
use fdt::node::FdtNode;
use sap_rt::println;

use crate::driver::{self, Drivers};
use crate::machine::{DeviceMemory, Error, Machine, PAGE, Page};

/// SigmaStar's interrupt controllers, which are between devices and the GIC.
const SIGMASTAR: &str = "mstar,mst-intc";
/// The first of the GIC's lines that all CPUs share; those before are each CPU's own.
const FIRST_SHARED: usize = 32;

/// A device found.
pub struct Found {
    /// The number of its driver (`Drivers::get`).
    pub driver: usize,
    /// What the device tree says about it.
    pub node: FdtNode<'static, 'static>,
    /// Its registers, in as many places as the device tree says: at least one.
    pub registers: Vec<Registers>,
    /// Its interrupt line, if it has one.
    pub line: Option<usize>,
    /// What to add to a physical address, wrapping around, for the address by which the
    /// device reads and writes that memory.
    pub dma_offset: usize,
    /// Whether it and the CPUs' caches agree on what is in memory (`is_coherent`).
    pub is_coherent: bool,
    /// The handler of its interrupt line, and the memory it has, once its driver has asked
    /// for them.
    pub handler: Option<usize>,
    pub memory: Option<DeviceMemory>,
}

/// Registers of a device's that are in one page.
///
/// TODO: more than a page, for a device that needs them.
pub struct Registers {
    /// Their physical address, and the page they are in, which other devices found may have
    /// theirs in too.
    ///
    /// TODO: a driver of one can use the others then (QEMU's Arm machine has eight virtio
    /// devices to a page). Have one driver for all of a page, before drivers aren't trusted.
    pub address: usize,
    pub page: Rc<Page>,
}

impl Registers {
    /// Where they start in their page, in bytes.
    pub fn offset(&self) -> usize {
        self.address % PAGE
    }
}

impl Found {
    /// The physical address of its first registers, which tells it from others.
    pub fn address(&self) -> usize {
        self.registers[0].address
    }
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

/// The node that `node` is in: the bus that the device is on. None for the root.
fn bus_of<'t>(tree: &'t Fdt<'t>, node: &FdtNode) -> Option<FdtNode<'t, 't>> {
    let is_bus = |bus: &FdtNode| bus.children().any(|child| child.name == node.name);
    tree.all_nodes().find(is_bus)
}

/// Whether the device of `node` and the CPUs' caches agree on what is in memory: it sees what
/// a CPU wrote that is still in a cache, and a CPU what the device wrote. Its node says so, or
/// else the nearest around it that does.
pub fn is_coherent<'t>(tree: &'t Fdt<'t>, node: &FdtNode<'t, 't>) -> bool {
    let mut nodes = core::iter::successors(Some(*node), |node| bus_of(tree, node));
    let said = nodes.find_map(|node| {
        if node.property("dma-coherent").is_some() {
            return Some(true);
        }
        node.property("dma-noncoherent").map(|_| false)
    });
    // What it means if none does is up to the architecture: they agree on RISC-V, and not
    // on Arm.
    said.unwrap_or(cfg!(target_arch = "riscv64"))
}

/// What to add to a physical address, wrapping around, for the address by which the device of
/// `node` has that memory: the bus that it is on says so, if they differ.
pub fn dma_offset(tree: &Fdt, node: &FdtNode) -> usize {
    let bus = bus_of(tree, node);
    let Some(ranges) = bus.and_then(|bus| bus.property("dma-ranges")) else {
        return 0;
    };

    // TODO: several ranges, and addresses of 64 bits, as on a Raspberry Pi 4.
    let is_one = ranges.value.len() == 3 * size_of::<u32>();
    assert!(is_one, "devices: only one range of memory for devices");
    let mut numbers = words(ranges.value);
    let (device, memory) = (numbers.next(), numbers.next());
    device.unwrap_or(0).wrapping_sub(memory.unwrap_or(0))
}

/// The numbers in a property's `value`.
fn words(value: &[u8]) -> impl Iterator<Item = usize> {
    let words = value.chunks_exact(4);
    words.map(|word| u32::from_be_bytes([word[0], word[1], word[2], word[3]]) as usize)
}

/// Every device of `machine` that one of `drivers` is for by a name in the device tree, in its
/// order.
pub fn devices(machine: &mut Machine, drivers: &Drivers) -> Vec<Found> {
    let Some(tree) = machine.device_tree() else {
        return Vec::new();
    };

    let mut pages = Pages(Vec::new());
    let mut found = Vec::new();
    for node in tree.all_nodes() {
        // The device tree has the most exact name first.
        let names = node.compatible().into_iter().flat_map(|names| names.all());
        let Some(driver) = drivers.for_device(names.map(driver::compatible)) else {
            continue;
        };

        let addresses = node.reg().into_iter().flatten();
        let addresses = addresses.map(|registers| registers.starting_address.addr());
        let registers = addresses.map(|address| {
            let page = pages.page(machine, address / PAGE * PAGE)?;
            Ok(Registers { address, page })
        });
        let registers = match registers.collect::<Result<Vec<_>, Error>>() {
            Ok(registers) if !registers.is_empty() => registers,
            other => {
                println!("the device {}: {:?}", node.name, other.err());
                continue;
            }
        };

        found.push(Found {
            driver,
            node,
            registers,
            line: interrupt_line(tree, &node),
            dma_offset: dma_offset(tree, &node),
            is_coherent: is_coherent(tree, &node),
            handler: None,
            memory: None,
        });
    }
    found
}

/// The pages taken from the machine, by their addresses: several devices may have their
/// registers in one.
struct Pages(Vec<(usize, Rc<Page>)>);

impl Pages {
    /// The page at `address`, from `machine` unless it was taken before.
    fn page(&mut self, machine: &mut Machine, address: usize) -> Result<Rc<Page>, Error> {
        if let Some((_, page)) = self.0.iter().find(|&&(taken, _)| taken == address) {
            return Ok(page.clone());
        }
        let page = Rc::new(machine.page(address)?);
        self.0.push((address, page.clone()));
        Ok(page)
    }
}
