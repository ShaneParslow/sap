//! Capabilities that address spaces are made with: page tables (one type for every
//! level, as in seL4 on RISC-V), frames of the three page sizes, and the pool of
//! address-space identifiers.

use sap_abi::{object, rights};

/// Where a page table sits in an address space.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PtMapping {
    Unmapped = 0,

    /// The root of an address space with this address-space identifier.
    Root {
        asid: u16,
    },

    /// A table at `level` (0 = leaf tables, 1 = middle) covering virtual
    /// addresses from `va`, in address space `asid`.
    Mapped {
        asid: u16,
        level: u8,
        va: usize,
    },
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VspaceCap {
    /// A page table at physical address `pa`.
    PageTable { pa: usize, mapping: PtMapping } = 1,

    /// A frame of `1 << size_bits` bytes (12, 21 or 30) at physical `pa`.
    /// Each frame capability can map the frame once, at `va` in address
    /// space `asid`; `asid` 0 (the kernel's) means unmapped. `device` says
    /// that it is a device's registers rather than RAM: the kernel's direct
    /// map doesn't cover those, so it never touches them itself.
    Frame {
        size_bits: u8,
        rights: u8,
        device: bool,
        asid: u16,
        pa: usize,
        va: usize,
    },

    /// The kernel's pool of address-space identifiers.
    ///
    /// TODO: seL4 retypes ASID pools from untyped memory through an ASID
    /// control capability; sap has one fixed pool for now.
    AsidPool,
}

impl VspaceCap {
    /// The physical memory the object occupies: `(base, size_bits)`.
    pub fn extent(&self) -> Option<(usize, u8)> {
        match *self {
            VspaceCap::PageTable { pa, .. } => Some((pa, 12)),
            VspaceCap::Frame { pa, size_bits, .. } => Some((pa, size_bits)),
            VspaceCap::AsidPool => None,
        }
    }

    /// Whether `b` is the same kind of object as `self` and lies inside it:
    /// the same page table, or a frame within this frame.
    pub fn same_region_as(&self, b: &VspaceCap) -> bool {
        match (*self, *b) {
            (VspaceCap::AsidPool, VspaceCap::AsidPool) => true,
            (VspaceCap::PageTable { .. }, VspaceCap::PageTable { .. })
            | (VspaceCap::Frame { .. }, VspaceCap::Frame { .. }) => {
                let (Some((base, bits)), Some((b_base, b_bits))) = (self.extent(), b.extent())
                else {
                    return false;
                };
                base <= b_base && b_base + (1usize << b_bits) <= base + (1usize << bits)
            }
            _ => false,
        }
    }

    /// Whether `b` names exactly the object `self` does.
    pub fn same_object_as(&self, b: &VspaceCap) -> bool {
        match (*self, *b) {
            (VspaceCap::Frame { .. }, VspaceCap::Frame { .. }) => self.extent() == b.extent(),
            _ => self.same_region_as(b),
        }
    }

    /// The object type (`sap_abi::object`) this capability names.
    pub fn object_type(&self) -> usize {
        match *self {
            VspaceCap::PageTable { .. } => object::PAGE_TABLE,
            VspaceCap::Frame { size_bits: 12, .. } => object::FRAME_4K,
            VspaceCap::Frame { size_bits: 21, .. } => object::FRAME_2M,
            VspaceCap::Frame { .. } => object::FRAME_1G,
            VspaceCap::AsidPool => object::ASID_POOL,
        }
    }

    /// Whether this capability maps its frame or page table somewhere.
    pub fn is_mapped(&self) -> bool {
        match *self {
            VspaceCap::PageTable { mapping, .. } => mapping != PtMapping::Unmapped,
            VspaceCap::Frame { asid, .. } => asid != 0,
            VspaceCap::AsidPool => false,
        }
    }

    /// The capability with its rights reduced to `mask` (abi `rights`
    /// bits). Only frames carry rights.
    pub fn masked(&self, mask: usize) -> VspaceCap {
        let mut cap = *self;
        if let VspaceCap::Frame { rights, .. } = &mut cap {
            *rights &= mask as u8;
        }
        cap
    }
}

/// log2 of the size of one of these object types, or None if the type
/// isn't one.
pub fn object_bits(object_type: usize) -> Option<usize> {
    match object_type {
        object::PAGE_TABLE | object::FRAME_4K => Some(12),
        object::FRAME_2M => Some(21),
        object::FRAME_1G => Some(30),
        _ => None,
    }
}

pub fn is_frame_type(object_type: usize) -> bool {
    matches!(
        object_type,
        object::FRAME_4K | object::FRAME_2M | object::FRAME_1G
    )
}

/// The capability for a new page table or frame at physical `pa`, which is
/// device memory if `device` (then only a frame can be made).
pub fn create_object(object_type: usize, pa: usize, device: bool) -> VspaceCap {
    if object_type == object::PAGE_TABLE {
        let mapping = PtMapping::Unmapped;
        return VspaceCap::PageTable { pa, mapping };
    }
    let bits = object_bits(object_type).expect("not a frame type");
    unmapped_frame(pa, bits as u8, FRAME_RIGHTS_ALL, device)
}

/// A frame capability that maps nothing.
pub fn unmapped_frame(pa: usize, size_bits: u8, rights: u8, device: bool) -> VspaceCap {
    VspaceCap::Frame {
        size_bits,
        rights,
        device,
        asid: 0,
        pa,
        va: 0,
    }
}

/// Rights a fresh frame capability carries.
pub const FRAME_RIGHTS_ALL: u8 = (rights::READ | rights::WRITE) as u8;
