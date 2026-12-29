//! Finding devices in the machine's device tree (`Machine::device_tree`), by the names of
//! what they are compatible with. For a device of the board's own that is all there is to
//! know: its registers don't say what they are. What the properties of a node mean is in
//! `sap_devicetree`; which line of the machine's interrupt controller they come to, here.

use alloc::rc::Rc;
use alloc::vec::Vec;

use sap_devicetree::{Interrupt, Node, Reach, cells};
use sap_rt::println;

use crate::driver::{self, Drivers};
use crate::machine::{DeviceMemory, Error, Machine, PAGE, Page};

/// RISC-V's interrupt controller, by its names. A number says which line it is.
const PLIC: [&str; 3] = ["riscv,plic0", "sifive,plic-1.0.0", "thead,c900-plic"];
/// Arm's: whether a line is each CPU's own or all of them share it, which of those it is, and
/// how it signals.
/// TODO: how it signals (level or edge), which the kernel takes to be by level.
const GIC: [&str; 4] = [
    "arm,cortex-a15-gic",
    "arm,cortex-a7-gic",
    "arm,gic-400",
    "arm,cortex-a9-gic",
];
/// SigmaStar's, which are between devices and the GIC, with the same three numbers.
const SIGMASTAR: &str = "mstar,mst-intc";

/// What the GIC's first number is for lines that all CPUs share, and the first of those: the
/// ones before are each CPU's own.
const SHARED: u32 = 0;
const FIRST_SHARED: u32 = 32;

/// A device found.
pub struct Found {
    /// The number of its driver (`Drivers::get`).
    pub driver: usize,
    /// What the device tree says about it.
    pub node: Node<'static>,
    /// Its registers, in as many places as the device tree says: at least one.
    pub registers: Vec<Registers>,
    /// Its interrupt line, if it has one.
    /// TODO: several.
    pub line: Option<usize>,
    /// The memory that it can read and write by itself, and by which addresses.
    pub reach: Vec<Reach>,
    /// Whether it and the CPUs' caches agree on what is in memory.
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
    /// The device of `node`, which has `registers`, for the driver with number `driver`; or
    /// why it can't be driven.
    pub fn new(
        node: Node<'static>,
        registers: Vec<Registers>,
        driver: usize,
    ) -> Result<Self, sap_devicetree::Error> {
        // What it means if nothing says so is up to the architecture: they agree on RISC-V,
        // and not on Arm.
        let is_coherent = node.is_coherent().unwrap_or(cfg!(target_arch = "riscv64"));
        Ok(Found {
            driver,
            registers,
            line: node.interrupts().first().and_then(line),
            reach: node.reach()?,
            is_coherent,
            node,
            handler: None,
            memory: None,
        })
    }

    /// The physical address of its first registers, which tells it from others.
    pub fn address(&self) -> usize {
        self.registers[0].address
    }
}

/// The line of `interrupt`, as the kernel numbers those of the machine's interrupt controller.
/// None if it goes to another one, whose driver would have to pass it on.
fn line(interrupt: &Interrupt) -> Option<usize> {
    let names = interrupt.controller.compatible()?;
    let is_one_of = |known: &[&str]| names.all().any(|name| known.contains(&name));
    let mut numbers = interrupt.numbers();
    let line = if is_one_of(&PLIC) {
        numbers.next()?
    } else if is_one_of(&GIC) {
        let (kind, number) = (numbers.next()?, numbers.next()?);
        (kind == SHARED).then_some(FIRST_SHARED.checked_add(number)?)?
    } else if is_one_of(&[SIGMASTAR]) {
        // They arrive at the GIC as a range of its shared lines.
        let (kind, number) = (numbers.next()?, numbers.next()?);
        let range = interrupt.controller.property("mstar,irqs-map-range")?;
        let mut range = cells(range.value);
        let (first, last) = (range.next()?, range.next()?);
        let shared = first.checked_add(number)?;
        (kind == SHARED && shared <= last).then_some(FIRST_SHARED.checked_add(shared)?)?
    } else {
        return None;
    };
    usize::try_from(line).ok()
}

/// Where the registers of `node` are.
pub fn addresses(node: &Node) -> Result<Vec<usize>, Error> {
    let registers = node.registers().map_err(Error::Described)?;
    let addresses = registers.iter().map(|part| {
        // One that this machine has no addresses for.
        usize::try_from(part.address).map_err(|_| Error::Missing)
    });
    addresses.collect()
}

/// Every device of `machine` that one of `drivers` is for by a name in the device tree, in its
/// order.
pub fn devices(machine: &mut Machine, drivers: &Drivers) -> Vec<Found> {
    let Some(tree) = machine.device_tree() else {
        return Vec::new();
    };

    let mut pages = Pages(Vec::new());
    let mut found = Vec::new();
    for node in sap_devicetree::nodes(tree) {
        // The device tree has the most exact name first.
        let names = node.compatible().map(driver::compatible);
        let Some(driver) = drivers.for_device(names) else {
            continue;
        };
        if !node.is_available() {
            continue;
        }

        let name = node.node().name;
        match device(machine, &mut pages, node, driver) {
            Ok(device) => found.push(device),
            Err(error) => println!("the device {name}: {error:?}"),
        }
    }
    found
}

/// The device of `node`, which the driver with number `driver` is for, with its registers from
/// `machine`.
fn device(
    machine: &mut Machine,
    pages: &mut Pages,
    node: Node<'static>,
    driver: usize,
) -> Result<Found, Error> {
    let registers = addresses(&node)?.into_iter().map(|address| {
        let page = pages.page(machine, address / PAGE * PAGE)?;
        Ok(Registers { address, page })
    });
    let registers = registers.collect::<Result<Vec<_>, Error>>()?;
    if registers.is_empty() {
        return Err(Error::Missing);
    }
    Found::new(node, registers, driver).map_err(Error::Described)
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
