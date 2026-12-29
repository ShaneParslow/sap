//! Translating addresses between a bus and what it is in: the properties `ranges`, for
//! CPUs that use the registers of devices on the bus, and `dma-ranges`, for those devices when
//! they use memory. Both are lists of ranges of the bus's addresses, each with where it starts
//! on the other side.

use alloc::vec;
use alloc::vec::Vec;

use fdt::node::FdtNode;

use crate::{Error, MOST_CELLS, number};

/// Addresses of a bus that stand for others outside of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    /// The first on the bus, and the first outside.
    pub bus: u64,
    pub outside: u64,
    pub length: u64,
}

impl Range {
    /// All addresses, each for itself: all but the last, whose end is no number of 64 bits.
    const ALL: Range = Range {
        bus: 0,
        outside: 0,
        length: u64::MAX,
    };
}

/// Memory that a device can use by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reach {
    /// The address of its first byte for the device, and for the CPUs.
    pub device: u64,
    pub memory: u64,
    /// In bytes.
    pub length: u64,
}

impl Reach {
    /// All memory, by the addresses that the CPUs have for it.
    pub const ALL: Reach = Reach {
        device: 0,
        memory: 0,
        length: u64::MAX,
    };

    /// What is left of `reach`, whose `memory` is an address on a bus, on the other side of the
    /// bus's `ranges`.
    pub(crate) fn through(reach: &[Reach], ranges: &[Range]) -> Vec<Reach> {
        let mut through = Vec::new();
        for piece in reach {
            for range in ranges {
                let start = piece.memory.max(range.bus);
                let piece_end = piece.memory.saturating_add(piece.length);
                let end = piece_end.min(range.bus.saturating_add(range.length));
                if start >= end {
                    continue;
                }

                // No device can use what would be past the last address.
                let outside = range.outside.checked_add(start - range.bus);
                let device = piece.device.checked_add(start - piece.memory);
                if let (Some(memory), Some(device)) = (outside, device) {
                    through.push(Reach {
                        device,
                        memory,
                        length: end - start,
                    });
                }
            }
        }
        through
    }

    /// The part of it whose addresses the device can write with `bits` bits, if there is one.
    pub fn within(self, bits: u8) -> Option<Reach> {
        let end = 1u64.checked_shl(bits.into()).unwrap_or(u64::MAX);
        let length = self.length.min(end.checked_sub(self.device)?);
        (length > 0).then_some(Reach { length, ..self })
    }
}

/// The entries of the property `name` (`ranges` or `dma-ranges`) of `bus`, which is in the
/// node `around`. None if it has no such property. An empty one stands for all addresses,
/// which are the same on both sides then.
pub(crate) fn ranges(
    bus: &FdtNode,
    around: &FdtNode,
    name: &str,
) -> Result<Option<Vec<Range>>, Error> {
    let Some(property) = bus.property(name) else {
        return Ok(None);
    };
    if property.value.is_empty() {
        return Ok(Some(vec![Range::ALL]));
    }

    let inner = bus.cell_sizes();
    let outer = around.cell_sizes().address_cells;
    if inner.address_cells.max(inner.size_cells).max(outer) > MOST_CELLS {
        return Err(Error::TooLong);
    }
    let [on_bus, outside, length] =
        [inner.address_cells, outer, inner.size_cells].map(|cells| cells * size_of::<u32>());
    let entry = on_bus + outside + length;
    if entry == 0 || !property.value.len().is_multiple_of(entry) {
        return Err(Error::Malformed);
    }

    let entries = property.value.chunks_exact(entry).map(|entry| Range {
        bus: number(&entry[..on_bus]),
        outside: number(&entry[on_bus..on_bus + outside]),
        length: number(&entry[on_bus + outside..]),
    });
    Ok(Some(entries.collect()))
}

/// Where the `length` bytes at `address` on a bus with `ranges` are outside of it, if one range
/// has them all.
pub(crate) fn translated(ranges: &[Range], address: u64, length: u64) -> Option<u64> {
    ranges.iter().find_map(|range| {
        let offset = address.checked_sub(range.bus)?;
        let is_in = offset < range.length && length <= range.length - offset;
        range.outside.checked_add(offset).filter(|_| is_in)
    })
}
