//! SigmaStar's interrupt controllers, which devices' lines go through on their way to the
//! GIC (`super`), as Linux's `irq-mst-intc.c` has them. Each has a range of the GIC's lines.
//! It can hold a line back, turn round what counts as raised, and one kind of them keeps an
//! interrupt until it is told that it was dealt with.
//!
//! Here they let everything through as it is, and only the GIC turns lines on and off.
//!
//! TODO: turn round the lines of devices that signal by a low level, once one of those has
//! a driver.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use fdt::Fdt;
use fdt::node::FdtNode;

use super::FIRST_LINE;
use crate::boot::Region;

const COMPATIBLE: &str = "mstar,mst-intc";

// The registers, of 16 bits each, with one for every 16 lines, 4 bytes from the last. A bit
// that is 1 holds its line back, turns it round, or says that it was dealt with.
const MASK: usize = 0x00;
const REVERSE: usize = 0x10;
const END: usize = 0x20;

/// One of the controllers. Set once at boot.
struct Controller {
    /// The kernel address of its registers; 0 if there is none.
    address: AtomicUsize,
    /// The GIC's lines that go through it: the first, and how many.
    first: AtomicUsize,
    count: AtomicUsize,
    /// Whether it keeps an interrupt until it is told.
    keeps: AtomicBool,
}

impl Controller {
    const NONE: Controller = Controller {
        address: AtomicUsize::new(0),
        first: AtomicUsize::new(0),
        count: AtomicUsize::new(0),
        keeps: AtomicBool::new(false),
    };
}

/// All of them: the chips have one for ordinary interrupts and one for those that used to be
/// fast ones.
static CONTROLLERS: [Controller; 2] = [Controller::NONE; 2];

/// Find them in the device tree. Returns where their registers are, for the caller to have
/// mapped for the kernel.
pub fn find(tree: &Fdt<'static>) -> [Option<Region>; 2] {
    let is_one = |node: &FdtNode| {
        let names = node.compatible();
        names.is_some_and(|names| names.all().any(|name| name == COMPATIBLE))
    };
    let mut nodes = tree.all_nodes().filter(is_one);
    let regions = CONTROLLERS.each_ref().map(|controller| {
        let node = nodes.next()?;
        let registers = node.reg()?.next()?;
        let range = node.property("mstar,irqs-map-range")?.value;
        // They count the GIC's lines from the first that a device can have.
        let first = FIRST_LINE + number(range, 0)?;
        let last = FIRST_LINE + number(range, 1)?;

        let start = registers.starting_address as usize;
        let count = last.checked_sub(first)? + 1;
        let keeps = node.property("mstar,intc-no-eoi").is_none();
        controller.first.store(first, Ordering::Relaxed);
        controller.count.store(count, Ordering::Relaxed);
        controller.keeps.store(keeps, Ordering::Relaxed);
        let address = crate::arch::paging::device_to_virt(start);
        controller.address.store(address, Ordering::Relaxed);
        Some(Region {
            start,
            size: registers.size?,
        })
    });
    let is_any_left = nodes.next().is_some();
    assert!(!is_any_left, "interrupts: more controllers than expected");
    regions
}

/// The number `index` of those in a property's `value`.
fn number(value: &[u8], index: usize) -> Option<usize> {
    let bytes = value.chunks_exact(4).nth(index)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?) as usize)
}

/// Have them let every line through. Call once their registers are mapped, and the GIC has
/// all lines off.
pub fn init() {
    for controller in &CONTROLLERS {
        let address = controller.address.load(Ordering::Relaxed);
        if address == 0 {
            continue;
        }
        for word in 0..controller.count.load(Ordering::Relaxed).div_ceil(16) {
            write(address + REVERSE + word * 4, 0);
            write(address + MASK + word * 4, 0);
        }
    }
}

/// The interrupt of the GIC's line `line` was dealt with: say so to the controller that it
/// goes through, if that keeps it until then.
pub fn complete(line: usize) {
    for controller in &CONTROLLERS {
        let address = controller.address.load(Ordering::Relaxed);
        let first = controller.first.load(Ordering::Relaxed);
        let count = controller.count.load(Ordering::Relaxed);
        let keeps = controller.keeps.load(Ordering::Relaxed);
        if address != 0 && keeps && (first..first + count).contains(&line) {
            let place = line - first;
            write(address + END + place / 16 * 4, 1 << (place % 16));
        }
    }
}

/// Write one of their registers.
fn write(register: usize, value: u16) {
    // SAFETY: `find` took the address from the device tree, and `paging::init` mapped it, for
    // the kernel alone. A write only changes which lines get through. The barrier has the
    // controller know before what follows.
    unsafe {
        (register as *mut u16).write_volatile(value);
        core::arch::asm!("dsb sy", options(nostack));
    }
}
