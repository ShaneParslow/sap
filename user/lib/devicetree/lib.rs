//! What a flattened device tree says about the machine's devices, by the rules of the
//! Devicetree Specification (0.4) and of Linux's bindings: whether a device is there, where a
//! CPU finds its registers, where its interrupts arrive, and which memory it can use by itself
//! (DMA). The crate `fdt` reads the format; what the properties mean is here.
//!
//! The device manager (`user/programs/devices`) uses it. No part of it needs sap: its tests
//! run on the host. The kernel reads the few nodes that it needs by itself, and says there
//! what it doesn't obey (`kernel/devicetree.rs`).
//!
//! A node is no use without those around it: they say how long its addresses are, translate
//! them, and have properties that it inherits. So a `Node` here knows its path.
//!
//! # What isn't obeyed
//!
//! Each of these is ignored, or makes the device fail to be found where that is said:
//!
//! - TODO: `interrupt-map`, by which a bus (PCI) hands its devices' interrupts on. A device
//!   behind one has no interrupt here (`Node::interrupts`).
//! - TODO: addresses of three numbers, which PCI has: such a device's registers are an error.
//! - TODO: `iommus` and `iommu-map`: a device behind an IOMMU needs that set up first.
//! - TODO: `memory-region`, memory that is set aside for the device's own use, and
//!   `restricted-dma-pool`.
//! - TODO: `clocks`, `resets`, `power-domains`, `pinctrl-*` and `*-supply`: what has to be on
//!   before the device works. Firmware has left it on for all that have a driver so far.
//! - TODO: `status` with "fail" or "reserved" is as "disabled": nobody is told that a device is
//!   broken.
//! - `dma-ranges` that is missing means that addresses stay the same, as it does for Linux. The
//!   specification has it that no memory can be reached then, but many device trees leave it
//!   out.
//! - `linux,phandle`, the old name of `phandle`, isn't known.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod ranges;
#[cfg(test)]
mod tests;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use fdt::Fdt;
use fdt::node::FdtNode;

pub use ranges::Reach;
use ranges::{ranges, translated};

/// The most numbers of 32 bits that an address or a length may have.
const MOST_CELLS: usize = 2;

/// A node, with all those it is in.
#[derive(Clone)]
pub struct Node<'t> {
    tree: &'t Fdt<'t>,
    /// From the root to the node itself.
    path: Vec<FdtNode<'t, 't>>,
}

/// A device's registers, as a CPU has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Registers {
    pub address: u64,
    /// In bytes.
    pub length: u64,
}

/// An interrupt of a device's, as it is connected.
#[derive(Clone, Copy)]
pub struct Interrupt<'t> {
    /// The interrupt controller that it goes to.
    pub controller: FdtNode<'t, 't>,
    /// Which one it is there, and how it signals: what the numbers mean is up to the kind of
    /// controller.
    cells: &'t [u8],
}

impl Interrupt<'_> {
    /// The numbers that say which it is.
    pub fn numbers(&self) -> impl Iterator<Item = u32> {
        cells(self.cells)
    }
}

/// Why the registers of a device can't be had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The device tree isn't as the specification has it: a property is too short or too long.
    Malformed,
    /// Addresses with more numbers than this knows.
    TooLong,
    /// A CPU can't reach them: a bus in between has no `ranges`, or none with them.
    Unreachable,
}

/// The numbers of 32 bits in a property's `value`.
pub fn cells(value: &[u8]) -> impl Iterator<Item = u32> {
    let (cells, _) = value.as_chunks();
    cells.iter().map(|&cell| u32::from_be_bytes(cell))
}

/// The number in all of `cells`, of which there are at most `MOST_CELLS`.
fn number(value: &[u8]) -> u64 {
    cells(value).fold(0, |number, cell| number << 32 | u64::from(cell))
}

/// Every node of `tree`, each before those in it.
pub fn nodes<'t>(tree: &'t Fdt<'t>) -> Vec<Node<'t>> {
    let mut found = Vec::new();
    let root = tree.find_node("/");
    let mut left: Vec<Node> = root
        .map(|root| Node {
            tree,
            path: vec![root],
        })
        .into_iter()
        .collect();
    while let Some(node) = left.pop() {
        let first = left.len();
        left.extend(node.node().children().map(|child| {
            let mut path = node.path.clone();
            path.push(child);
            Node { tree, path }
        }));
        // The last is taken first.
        left[first..].reverse();
        found.push(node);
    }
    found
}

impl<'t> Node<'t> {
    /// The node itself.
    pub fn node(&self) -> FdtNode<'t, 't> {
        self.path[self.path.len() - 1]
    }

    /// Its path, by which device trees name a node: "/soc/ethernet@1f2a2000".
    pub fn path(&self) -> String {
        let names: Vec<&str> = self.path.iter().map(|node| node.name).collect();
        // The root has no name.
        match names[1..] {
            [] => "/".into(),
            _ => names[1..].iter().flat_map(|name| ["/", name]).collect(),
        }
    }

    /// The value of its property `name`, if it has one.
    pub fn property(&self, name: &str) -> Option<&'t [u8]> {
        self.node().property(name).map(|property| property.value)
    }

    /// The names of what it is compatible with, the most exact one first.
    pub fn compatible(&self) -> impl Iterator<Item = &'t str> + use<'t> {
        let names = self.node().compatible();
        names.into_iter().flat_map(|names| names.all())
    }

    /// Whether the device is there to be used: neither it nor a bus that it is on is turned
    /// off, broken or somebody else's.
    pub fn is_available(&self) -> bool {
        self.path.iter().all(|node| {
            let status = node.property("status");
            let status = status.map(|status| status.as_str().unwrap_or(""));
            matches!(status, None | Some("okay" | "ok"))
        })
    }

    /// The buses that it is on, from the nearest, each with the node that the bus is in. The
    /// root is none: its addresses are the CPUs'.
    fn buses(&self) -> impl Iterator<Item = (FdtNode<'t, 't>, FdtNode<'t, 't>)> {
        let around = &self.path[..self.path.len() - 1];
        around.windows(2).rev().map(|pair| (pair[1], pair[0]))
    }

    /// Its registers, in the order of `reg`: none if it has no such property.
    pub fn registers(&self) -> Result<Vec<Registers>, Error> {
        let [.., around, _] = self.path[..] else {
            return Ok(Vec::new());
        };
        let Some(value) = self.property("reg") else {
            return Ok(Vec::new());
        };

        let sizes = around.cell_sizes();
        let (address, length) = (sizes.address_cells, sizes.size_cells);
        if address > MOST_CELLS || length > MOST_CELLS {
            return Err(Error::TooLong);
        }
        let entry = (address + length) * size_of::<u32>();
        if entry == 0 || !value.len().is_multiple_of(entry) {
            return Err(Error::Malformed);
        }

        let entries = value.chunks_exact(entry).map(|entry| {
            let (start, length) = entry.split_at(address * size_of::<u32>());
            let (start, length) = (number(start), number(length));
            Ok(Registers {
                address: self.address_for_cpus(start, length)?,
                length,
            })
        });
        entries.collect()
    }

    /// The address by which CPUs have the `length` bytes that are at `address` on the bus that
    /// the device is on.
    fn address_for_cpus(&self, address: u64, length: u64) -> Result<u64, Error> {
        self.buses().try_fold(address, |address, (bus, around)| {
            let ranges = ranges(&bus, &around, "ranges")?.ok_or(Error::Unreachable)?;
            translated(&ranges, address, length).ok_or(Error::Unreachable)
        })
    }

    /// The memory that the device can use by itself, in pieces: `dma-ranges` of all buses
    /// between it and the memory.
    pub fn reach(&self) -> Result<Vec<Reach>, Error> {
        let mut reach = vec![Reach::ALL];
        for (bus, around) in self.buses() {
            if let Some(ranges) = ranges(&bus, &around, "dma-ranges")? {
                reach = Reach::through(&reach, &ranges);
            }
        }
        Ok(reach)
    }

    /// Whether the device and the CPUs' caches agree on what is in memory: it sees what a CPU
    /// wrote that is still in a cache, and a CPU what the device wrote. Its node says so, or
    /// else the nearest around it that does. None if none does: what that means is up to the
    /// architecture, and they agree on RISC-V, and not on Arm.
    pub fn is_coherent(&self) -> Option<bool> {
        self.path.iter().rev().find_map(|node| {
            let has = |name| node.property(name).is_some();
            match (has("dma-coherent"), has("dma-noncoherent")) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            }
        })
    }

    /// Its interrupts, in order. Those from the first on that can't be read are left out.
    pub fn interrupts(&self) -> Vec<Interrupt<'t>> {
        // Goes before the other, if there are both.
        if let Some(value) = self.property("interrupts-extended") {
            return self.interrupts_extended(value);
        }
        let value = self.property("interrupts");
        let (Some(value), Some(controller)) = (value, self.interrupt_parent()) else {
            return Vec::new();
        };
        let length = interrupt_length(&controller);
        let each = value.chunks_exact(length.unwrap_or(usize::MAX));
        each.map(|cells| Interrupt { controller, cells }).collect()
    }

    /// The interrupts in `value`, of `interrupts-extended`: each names its controller.
    fn interrupts_extended(&self, mut value: &'t [u8]) -> Vec<Interrupt<'t>> {
        let mut found = Vec::new();
        while let Some((controller, rest)) = value.split_first_chunk() {
            let controller = self.tree.find_phandle(u32::from_be_bytes(*controller));
            let Some(controller) = controller else {
                break;
            };
            let length = interrupt_length(&controller);
            let split = length.and_then(|length| rest.split_at_checked(length));
            let Some((cells, rest)) = split else {
                break;
            };
            found.push(Interrupt { controller, cells });
            value = rest;
        }
        found
    }

    /// The interrupt controller that its `interrupts` go to: the one that it names, or else
    /// the nearest node around it does; or a node around it that is one itself.
    fn interrupt_parent(&self) -> Option<FdtNode<'t, 't>> {
        let (itself, around) = self.path.split_last()?;
        if let Some(named) = itself.property("interrupt-parent") {
            return self.tree.find_phandle(named.as_usize()?.try_into().ok()?);
        }

        for node in around.iter().rev() {
            // One with an `interrupt-map` isn't one: see the top of this file.
            if node.property("interrupt-map").is_some() {
                return None;
            }
            if node.property("interrupt-controller").is_some() {
                return Some(*node);
            }
            if let Some(named) = node.property("interrupt-parent") {
                return self.tree.find_phandle(named.as_usize()?.try_into().ok()?);
            }
        }
        None
    }
}

/// How many bytes an interrupt of `controller`'s takes in a property. None if it doesn't say.
fn interrupt_length(controller: &FdtNode) -> Option<usize> {
    let cells = controller.interrupt_cells()?;
    (cells > 0).then_some(cells * size_of::<u32>())
}
