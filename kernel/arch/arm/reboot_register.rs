//! Starting the machine again on boards without firmware to ask (`super::psci`): writing a
//! certain value to a certain register does it. The device tree has both, in a node that is
//! compatible with `syscon-reboot`, as Linux has it.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use fdt::Fdt;
use fdt::node::FdtNode;

use crate::boot::Region;

/// The register's kernel address; 0 if there is none.
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
/// What to write to it, to those of its bits that are in the mask.
static VALUE: AtomicU32 = AtomicU32::new(0);
static MASK: AtomicU32 = AtomicU32::new(0);

/// Find it in the device tree. Returns the registers it is one of, for the caller to have
/// mapped for the kernel.
pub fn find(tree: &Fdt<'static>) -> Option<Region> {
    let node = tree.find_compatible(&["syscon-reboot"])?;
    let number = |name| number(&node, name);
    let registers = tree.find_phandle(number("regmap")?)?.reg()?.next()?;
    let offset = number("offset")? as usize;
    let size = registers.size?;
    if offset + size_of::<u32>() > size {
        return None;
    }

    // With only a mask, that is the value, and for all of the register.
    let (value, mask) = match (number("value"), number("mask")) {
        (Some(value), mask) => (value, mask.unwrap_or(!0)),
        (None, Some(mask)) => (mask, !0),
        (None, None) => return None,
    };
    VALUE.store(value, Ordering::Relaxed);
    MASK.store(mask, Ordering::Relaxed);

    let start = registers.starting_address as usize;
    let address = super::paging::device_to_virt(start + offset);
    ADDRESS.store(address, Ordering::Relaxed);
    Some(Region { start, size })
}

/// The number that is the property `name` of `node`.
fn number(node: &FdtNode, name: &str) -> Option<u32> {
    node.property(name)?.as_usize()?.try_into().ok()
}

/// Start the machine again, once the registers are mapped. Returns if there is no such
/// register.
pub fn restart() {
    let address = ADDRESS.load(Ordering::Relaxed);
    if address == 0 {
        return;
    }
    let register = address as *mut u32;
    let mask = MASK.load(Ordering::Relaxed);
    // SAFETY: the register is mapped by `paging::init`, for the kernel alone.
    unsafe {
        let kept = register.read_volatile() & !mask;
        register.write_volatile(kept | VALUE.load(Ordering::Relaxed) & mask);
    }
}
