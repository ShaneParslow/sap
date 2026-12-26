//! The interrupt controller, a GIC (generic interrupt controller) of version 2: which
//! device lines may interrupt this CPU, and which one did. `crate::interrupt` decides
//! what happens then.
//!
//! It consists of a *distributor*, with settings for each line, and an *interface* for
//! each CPU, where that takes interrupts. Lines are numbered as the controller does: the
//! first 32 are a CPU's own (its timer, and interrupts from other CPUs), the others
//! devices'. In a device tree those are counted from 0, as "shared" ones.
//!
//! Taking an interrupt is *claiming* its line, which then can't interrupt again until it
//! is *completed*. The controller itself would hold back all others too until then, so
//! here a claimed line is turned off and the controller told at once that it is dealt
//! with.
//!
//! The controller puts each line in a group, 0 or 1. In secure state, where every line is
//! in group 0 from the start and that raises ordinary interrupts (IRQ), `CONTROL` and
//! `INTERFACE_CONTROL` turn on group 0. Without it, the same bits are group 1's, and
//! firmware has put the lines there. So nothing here depends on the state.
//!
//! Some boards have controllers of the maker's own between their devices and this one
//! (`sigmastar`).
//!
//! Lines of devices interrupt the CPU that booted, and any CPU may turn them on again. The
//! registers for a CPU's own lines are at the same addresses for each, which reaches its own
//! there.

pub mod sigmastar;

use core::sync::atomic::{AtomicUsize, Ordering};

use fdt::Fdt;

use crate::boot::Region;
use crate::cpu::{self, Cpu};

/// The names it goes by in device trees.
const COMPATIBLE: [&str; 4] = [
    "arm,cortex-a15-gic",
    "arm,cortex-a7-gic",
    "arm,gic-400",
    "arm,cortex-a9-gic",
];

/// The first line that a device can have.
pub const FIRST_LINE: usize = 32;
/// The line, one of a CPU's own, that another CPU raises to interrupt it (`crate::cpu::nudge`).
const NUDGE: usize = 0;
/// The controller has no lines from this number on; it says "none" with those.
const MAX_LINES: usize = 1020;

// The distributor's registers, all 32 bits: whether it is on; how many lines there are;
// a bit per line to turn it on, off, and to forget that it waits; a byte per line for its
// priority and for the CPUs it interrupts; and two bits per line for whether it stays
// raised until the device is dealt with, or only says so once. Writing the last one raises
// one of the first 16 lines of other CPUs: its number, and a bit for each CPU from bit 16 on.
const CONTROL: usize = 0x000;
const TYPE: usize = 0x004;
const SET_ENABLE: usize = 0x100;
const CLEAR_ENABLE: usize = 0x180;
const PRIORITY: usize = 0x400;
const TARGETS: usize = 0x800;
const CONFIGURATION: usize = 0xc00;
const INTERRUPT_CPUS: usize = 0xf00;

// The interface's: whether it is on; the priority that interrupts must be above, all if
// it is the lowest; the line that interrupts, taking it; and that it was dealt with.
const INTERFACE_CONTROL: usize = 0x00;
const PRIORITY_MASK: usize = 0x04;
const ACKNOWLEDGE: usize = 0x0c;
const END: usize = 0x10;

/// The priority of every line: in the middle, the same for all.
const PRIORITY_ALL: u32 = 0xa0a0_a0a0;

/// The kernel addresses of the distributor and the interface, 0 if there is no
/// controller, and how many lines there are. Set once at boot.
static DISTRIBUTOR: AtomicUsize = AtomicUsize::new(0);
static INTERFACE: AtomicUsize = AtomicUsize::new(0);
static LINE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Which CPU each of the interfaces belongs to: one more than its id, or 0 while it isn't
/// known. The controller has no more than these.
static OWNERS: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];

/// Find the controller in the device tree. Returns where its registers are, the
/// distributor's and the interface's, for the caller to map; none if the machine has no
/// controller this kernel knows.
pub fn find(tree: &Fdt<'static>) -> Option<[Region; 2]> {
    let mut registers = tree.find_compatible(&COMPATIBLE)?.reg()?;
    let mut next = || {
        let part = registers.next()?;
        let start = part.starting_address as usize;
        let size = part.size?;
        Some(Region { start, size })
    };
    let parts = [next()?, next()?];

    let [distributor, interface] = parts.map(|part| super::paging::device_to_virt(part.start));
    DISTRIBUTOR.store(distributor, Ordering::Relaxed);
    INTERFACE.store(interface, Ordering::Relaxed);
    Some(parts)
}

/// Turn every line off, and let the controller interrupt this CPU. Call on the boot CPU, once
/// the registers are mapped.
pub fn init() {
    if DISTRIBUTOR.load(Ordering::Relaxed) == 0 {
        return;
    }

    let words = (read(&DISTRIBUTOR, TYPE) as usize & 0x1f) + 1;
    LINE_COUNT.store((words * 32).min(MAX_LINES), Ordering::Relaxed);

    write(&DISTRIBUTOR, CONTROL, 0);
    for word in 1..words {
        write(&DISTRIBUTOR, CLEAR_ENABLE + word * 4, u32::MAX);
    }
    for word in FIRST_LINE / 4..words * 8 {
        write(&DISTRIBUTOR, PRIORITY + word * 4, PRIORITY_ALL);
    }

    // The first lines, a CPU's own, have it as their target; the devices' get the same.
    let this_cpu = read(&DISTRIBUTOR, TARGETS);
    for word in FIRST_LINE / 4..words * 8 {
        write(&DISTRIBUTOR, TARGETS + word * 4, this_cpu);
    }
    // Every device's line counts as raised until the device is dealt with.
    // TODO: lines that are only raised for a moment, once a device has one.
    for word in FIRST_LINE / 16..words * 2 {
        write(&DISTRIBUTOR, CONFIGURATION + word * 4, 0);
    }
    write(&DISTRIBUTOR, CONTROL, 1);

    sigmastar::init();
    init_own();
}

/// Turn this CPU's own lines off but the one for other CPUs, and let the controller interrupt
/// it. Each CPU calls this for itself, after `init`.
pub fn init_own() {
    if DISTRIBUTOR.load(Ordering::Relaxed) == 0 {
        return;
    }

    write(&DISTRIBUTOR, CLEAR_ENABLE, u32::MAX);
    for word in 0..FIRST_LINE / 4 {
        write(&DISTRIBUTOR, PRIORITY + word * 4, PRIORITY_ALL);
    }

    // A bit for its interface, unless the machine has only one.
    let interface = (read(&DISTRIBUTOR, TARGETS) & 0xff).trailing_zeros();
    if let Some(owner) = OWNERS.get(interface as usize) {
        owner.store(cpu::this().id() + 1, Ordering::Relaxed);
    }
    enable_own(NUDGE);

    write(&INTERFACE, PRIORITY_MASK, 0xff);
    write(&INTERFACE, INTERFACE_CONTROL, 1);
}

/// Interrupt the CPU of `cpu`, another one, by the line for that. What was written before,
/// it sees when it takes the interrupt.
pub fn interrupt_cpu(cpu: &Cpu) {
    let id = cpu.id() + 1;
    let is_its = |owner: &AtomicUsize| owner.load(Ordering::Relaxed) == id;
    let interface = OWNERS.iter().position(is_its);
    let interface = interface.expect("interrupts: a CPU without an interface");

    // SAFETY: only orders what was written before the write to the controller.
    unsafe { core::arch::asm!("dsb ishst", options(nostack)) };
    let to_it = 1 << (16 + interface) | NUDGE as u32;
    write(&DISTRIBUTOR, INTERRUPT_CPUS, to_it);
}

/// How many lines there are, counting the CPU's own; 0 without a controller.
pub fn line_count() -> usize {
    LINE_COUNT.load(Ordering::Relaxed)
}

/// Let the device line `line` interrupt.
pub fn enable(line: usize) {
    check(line);
    set_bit(SET_ENABLE, line);
}

/// Let `line` interrupt, one of the CPU's own.
pub fn enable_own(line: usize) {
    assert!(
        line < FIRST_LINE && line_count() != 0,
        "interrupts: no line {line}"
    );
    set_bit(SET_ENABLE, line);
}

/// Stop `line` interrupting.
pub fn disable(line: usize) {
    check(line);
    set_bit(CLEAR_ENABLE, line);
}

/// Take an interrupt: the line that raised it, which can't again until it is completed.
/// None if there is no interrupt after all, or it is one of the CPU's own: another CPU's,
/// which this deals with, or the timer's, which came in this moment and interrupts again.
pub fn claim() -> Option<usize> {
    let taken = read(&INTERFACE, ACKNOWLEDGE);
    let line = (taken & 0x3ff) as usize;
    if line >= line_count() {
        return None;
    }

    let is_device = line >= FIRST_LINE;
    if is_device {
        set_bit(CLEAR_ENABLE, line);
    }
    write(&INTERFACE, END, taken);
    if line == NUDGE {
        cpu::on_nudge();
    }
    is_device.then_some(line)
}

/// Let the claimed `line` interrupt again.
pub fn complete(line: usize) {
    sigmastar::complete(line);
    enable(line);
}

/// Panic unless `line` is a device's.
fn check(line: usize) {
    assert!(
        (FIRST_LINE..line_count()).contains(&line),
        "interrupts: no line {line}"
    );
}

/// Set the bit of `line` in the distributor's registers from `offset` on, which do
/// something for each bit that is written as 1.
fn set_bit(offset: usize, line: usize) {
    write(&DISTRIBUTOR, offset + line / 32 * 4, 1 << (line % 32));
}

/// The register at `offset` in `part` of the controller.
fn register(part: &AtomicUsize, offset: usize) -> *mut u32 {
    let address = part.load(Ordering::Relaxed);
    assert!(address != 0, "interrupts: no controller");
    (address + offset) as *mut u32
}

fn read(part: &AtomicUsize, offset: usize) -> u32 {
    // SAFETY: one of the controller's registers, whose place the device tree gives and
    // `paging::init` maps. Taking an interrupt is the only read with an effect.
    unsafe { register(part, offset).read_volatile() }
}

fn write(part: &AtomicUsize, offset: usize, value: u32) {
    // SAFETY: as in `read`; a write only changes which lines interrupt. The barrier has
    // the controller know before what follows, such as returning to user mode.
    unsafe {
        register(part, offset).write_volatile(value);
        core::arch::asm!("dsb sy", options(nostack));
    }
}
