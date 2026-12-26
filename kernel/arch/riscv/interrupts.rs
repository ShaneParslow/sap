//! The interrupt controller, a PLIC (platform-level interrupt controller,
//! the RISC-V PLIC specification): which device lines may interrupt this
//! hart, and which one did. `crate::interrupt` decides what happens then.
//!
//! The controller has a set of registers per *context*, a hart in one
//! privilege mode; the kernel uses that of the boot hart in supervisor mode. Other
//! harts use it too, to say that they are done with a line.
//! Taking an interrupt is *claiming* its line, which then can't interrupt
//! again until it is *completed*.
//!
//! TODO: the AIA (advanced interrupt architecture), which replaces the PLIC
//! on newer machines, once one is a target.
//! TODO: a context for each hart, to have devices interrupt others too
//! (`crate::interrupt`).

use core::sync::atomic::{AtomicUsize, Ordering};

use fdt::Fdt;
use fdt::node::FdtNode;
use riscv::register::{sie, sip};

use crate::boot::Region;

/// The names it goes by in device trees.
const COMPATIBLE: [&str; 3] = ["riscv,plic0", "sifive,plic-1.0.0", "thead,c900-plic"];

/// The cause number of a supervisor external interrupt, which names a
/// context's mode in the device tree.
const SUPERVISOR_EXTERNAL: u32 = 9;

/// The most lines a PLIC can have, line 0, which is none, included.
const MAX_LINES: usize = 1024;
/// The first line that a device can have: the controller says "none" with 0.
pub const FIRST_LINE: usize = 1;

// Where the registers are, all 32 bits: each line's priority; a bit per line
// for each context, set if it may interrupt it; and each context's priority
// threshold, then its claim register (complete, when written).
const PRIORITY: usize = 0;
const ENABLE: usize = 0x2000;
const ENABLE_STRIDE: usize = 0x80;
const THRESHOLD: usize = 0x20_0000;
const CLAIM: usize = THRESHOLD + 4;
const CONTEXT_STRIDE: usize = 0x1000;

/// The controller's kernel address, 0 if there is none; the kernel's context;
/// and how many lines there are, line 0 included. Set once at boot.
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
static CONTEXT: AtomicUsize = AtomicUsize::new(0);
static LINE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Find the controller in the device tree, and the context of the hart
/// `hart_id`. Returns where its registers are, for the caller to map; none
/// if the machine has no controller this kernel knows.
pub fn find(tree: &Fdt<'static>, hart_id: usize) -> Option<Region> {
    let node = tree.find_compatible(&COMPATIBLE)?;
    let registers = node.reg()?.next()?;
    let start = registers.starting_address as usize;
    let size = registers.size?;

    let last_line = node.property("riscv,ndev")?.as_usize()?;
    let context = context_of(tree, node, hart_id)?;
    LINE_COUNT.store((last_line + 1).min(MAX_LINES), Ordering::Relaxed);
    CONTEXT.store(context, Ordering::Relaxed);
    ADDRESS.store(super::phys_to_virt(start), Ordering::Relaxed);
    Some(Region { start, size })
}

/// The context of the hart `hart_id` in supervisor mode: its position in the
/// controller's `interrupts-extended` property, a list of pairs of a hart's
/// own interrupt controller, by its handle, and a cause number there.
fn context_of(tree: &Fdt, controller: FdtNode, hart_id: usize) -> Option<usize> {
    let hart = tree.find_node("/cpus")?.children().find(|node| {
        let is_hart = node.name.starts_with("cpu@");
        is_hart && node.property("reg").and_then(|reg| reg.as_usize()) == Some(hart_id)
    })?;
    let own_controller = hart.children().find_map(|node| {
        node.property("interrupt-controller")?;
        node.property("phandle")?.as_usize()
    })?;

    let word = |bytes: &[u8]| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let contexts = controller.property("interrupts-extended")?.value;
    contexts.chunks_exact(8).position(|pair| {
        word(pair) as usize == own_controller && word(&pair[4..]) == SUPERVISOR_EXTERNAL
    })
}

/// Turn every line off, and let the controller interrupt this hart. Call once
/// its registers are mapped.
pub fn init() {
    let lines = line_count();
    if lines == 0 {
        return;
    }

    let context = CONTEXT.load(Ordering::Relaxed);
    for word in 0..lines.div_ceil(32) {
        write(ENABLE + context * ENABLE_STRIDE + word * 4, 0);
    }
    for line in 1..lines {
        write(PRIORITY + line * 4, 0);
    }
    write(THRESHOLD + context * CONTEXT_STRIDE, 0);

    // SAFETY: enables only the external interrupt source, which the trap
    // handler handles.
    unsafe { sie::set_sext() };
}

/// Let other harts interrupt this one, by a *software interrupt*, which doesn't go through
/// the controller (`crate::cpu::nudge`).
pub fn enable_nudges() {
    // SAFETY: enables only that interrupt source, which the trap handler handles.
    unsafe { sie::set_ssoft() };
}

/// Take another hart's software interrupt.
pub fn take_nudge() {
    // First, so that one that comes from now on interrupts again.
    // SAFETY: only says that it was taken.
    unsafe { sip::clear_ssoft() };
    crate::cpu::on_nudge();
}

/// How many lines there are, counting line 0, which is none; 0 without a
/// controller.
pub fn line_count() -> usize {
    LINE_COUNT.load(Ordering::Relaxed)
}

/// Let `line` interrupt. Its priority, 0 for never, is raised last: QEMU's
/// controller looks for an interrupt already waiting when a priority is
/// written, but not when an enable bit is.
pub fn enable(line: usize) {
    let (register, bit) = enable_bit(line);
    write(register, read(register) | bit);
    write(PRIORITY + line * 4, 1);
}

/// Stop `line` interrupting. Not between claiming and completing it: the
/// controller ignores the completion of a line that is off.
pub fn disable(line: usize) {
    let (register, bit) = enable_bit(line);
    write(PRIORITY + line * 4, 0);
    write(register, read(register) & !bit);
}

/// Take an interrupt: the line that raised it, which can't again until it is
/// completed. None if there is no interrupt after all.
pub fn claim() -> Option<usize> {
    let context = CONTEXT.load(Ordering::Relaxed);
    let line = read(CLAIM + context * CONTEXT_STRIDE) as usize;
    (line != 0).then_some(line)
}

/// Let the claimed `line`, which is on, interrupt again.
pub fn complete(line: usize) {
    let context = CONTEXT.load(Ordering::Relaxed);
    write(CLAIM + context * CONTEXT_STRIDE, line as u32);
}

/// The register and the bit that say whether `line` may interrupt.
fn enable_bit(line: usize) -> (usize, u32) {
    assert!(line < line_count(), "interrupts: no line {line}");
    let context = CONTEXT.load(Ordering::Relaxed);
    let register = ENABLE + context * ENABLE_STRIDE + line / 32 * 4;
    (register, 1 << (line % 32))
}

/// The register at `offset` in the controller.
fn register(offset: usize) -> *mut u32 {
    let address = ADDRESS.load(Ordering::Relaxed);
    assert!(address != 0, "interrupts: no controller");
    (address + offset) as *mut u32
}

fn read(offset: usize) -> u32 {
    // SAFETY: one of the controller's registers, whose place the device tree
    // gives and `paging::init` maps. A claim is the only read with an effect.
    unsafe { register(offset).read_volatile() }
}

fn write(offset: usize, value: u32) {
    // SAFETY: as in `read`; a write only changes which lines interrupt.
    unsafe { register(offset).write_volatile(value) };
}
