//! RISC-V (RV64GC, S-mode under SBI firmware).

mod entry;
pub mod interrupts;
pub mod paging;
pub mod program;
mod sbi;
mod test_device;
pub mod timer;
pub mod trap;

pub use paging::{DEVICES_END, PHYSMAP_SIZE, USER_END, phys_to_virt, virt_to_phys};
pub use trap::UserContext;

use core::ptr;
use core::sync::atomic::{AtomicU8, Ordering};

use crate::boot::Region;
use crate::cpu::{self, Cpu};
use crate::devicetree;
use crate::mm::{self, BootAllocator, PAGE_SIZE};

/// Called by the entry code, running at the kernel's linked address on the
/// boot page table, with OpenSBI's arguments and the image's physical
/// address. Turns them into the architecture-neutral `BootInfo`, sets up
/// traps, paging, the interrupt controller and the timer, and enters the
/// generic kernel.
#[unsafe(no_mangle)]
extern "C" fn riscv_start(hart_id: usize, dtb: usize, image_pa: usize) -> ! {
    cpu::init(hart_id);
    paging::set_kernel_pbase(image_pa);
    trap::init();

    // Find QEMU's test device first, so that a panic later in boot still
    // exits the emulator with a failure status.
    let tree = devicetree::open(dtb);
    let test_device = tree.find_compatible(&["sifive,test0"]);
    let test_device = test_device.and_then(|node| node.reg()?.next());
    let test_device = test_device.map(|registers| registers.starting_address as usize);
    if let Some(address) = test_device {
        test_device::init(address);
    }

    crate::clock::init(timer::frequency(&tree));
    timer::init();

    let mut boot = devicetree::parse(dtb, hart_id);
    let reserved = boot.reserved.push(crate::paging::kernel_image());
    assert!(reserved, "boot: no room to reserve the kernel image");
    if let Some(start) = test_device {
        let size = PAGE_SIZE;
        boot.keep_device(Region { start, size });
    }
    if let Some(registers) = interrupts::find(&tree, hart_id) {
        boot.keep_device(registers);
    }

    let mut alloc = BootAllocator::new(mm::free_regions(&boot.memory, &boot.reserved));
    crate::paging::init(&boot, &mut alloc);
    interrupts::init();
    interrupts::enable_nudges();
    #[cfg(feature = "cheri")]
    {
        trap::enable_cheri();
        trap::init_user_root();
    }

    crate::kmain(boot, alloc)
}

/// Whether the kernel can run on the hart that `node` describes: some chips have small ones
/// without address translation besides.
pub fn is_usable_cpu(node: &fdt::standard_nodes::Cpu) -> bool {
    node.property("mmu-type").is_some()
}

/// Start the hart that `cpu` is for, which stopped in the firmware until now. Returns
/// whether that worked; the hart comes some time later (`riscv_start_other`).
pub fn start_cpu(cpu: &'static Cpu) -> bool {
    let entry = virt_to_phys(entry::start_other as *const () as usize);
    sbi::start_hart(cpu.id(), entry, ptr::from_ref(cpu).addr())
}

/// The entry code calls this on a hart that `start_cpu` started, with its `Cpu` in `tp`,
/// running at the kernel's linked address on the boot page table. Sets the hart up as
/// `riscv_start` does the first.
#[unsafe(no_mangle)]
extern "C" fn riscv_start_other() -> ! {
    crate::paging::activate_kernel();
    trap::init();
    timer::init();
    #[cfg(feature = "cheri")]
    trap::enable_cheri();
    interrupts::enable_nudges();
    cpu::run_started()
}

/// Interrupt the hart of `cpu` (`cpu::nudge`).
pub fn interrupt_cpu(cpu: &Cpu) {
    sbi::interrupt_hart(cpu.id());
}

/// Let all CPUs execute what was just written to the `size` bytes of RAM at physical
/// address `pa`: they may have fetched what was there before.
pub fn sync_code(_pa: usize, _size: usize) {
    // SAFETY: only orders instruction fetches after the writes before it. It is for this
    // hart, and for all addresses.
    unsafe { core::arch::asm!("fence.i", options(nostack)) };
    if cpu::others().next().is_some() {
        sbi::fence_code_everywhere();
    }
}

/// Have the `size` bytes of RAM at physical address `pa` in memory, and nothing of them in
/// a cache.
///
/// TODO: with the instructions for it (Zicbom, or T-Head's on the D1), before a driver on a
/// board whose devices don't see the caches. QEMU's do.
pub fn empty_caches(_pa: usize, _size: usize) {}

/// Wait until everything this hart has written is where devices read it.
pub fn drain_writes() {
    // SAFETY: only orders accesses.
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

/// Have the kernel find `cpu` as the one it runs on: in `tp`, which compiled code leaves
/// alone. While a thread runs, which has its own there, it is in the thread's
/// `UserContext`.
pub fn set_this_cpu(cpu: &'static Cpu) {
    // SAFETY: nothing else uses the kernel's `tp`.
    unsafe { core::arch::asm!("mv tp, {}", in(reg) cpu, options(nomem, nostack)) };
}

/// The CPU that this runs on.
pub fn this_cpu() -> &'static Cpu {
    let cpu: *const Cpu;
    // SAFETY: only reads `tp`.
    unsafe { core::arch::asm!("mv {}, tp", out(reg) cpu, options(nomem, nostack)) };
    // SAFETY: `set_this_cpu`, first thing at boot, put a reference there that is good for
    // ever, and the entry code does again whenever the kernel is entered.
    unsafe { &*cpu }
}

/// Resume a thread in user mode with the registers in `context`.
pub fn return_to_user(context: &mut UserContext) -> ! {
    trap::resume_user(context)
}

/// Wait for an interrupt, handle it, and return with interrupts disabled, as
/// they are when this is called. The idle loop.
///
/// The hart sleeps with interrupts disabled, which still wakes it: with them
/// enabled, one that came just before would be handled first, and the hart then
/// sleep although the handler made a thread runnable.
pub fn idle_once() {
    wait_for_interrupt();
    // One that is waiting is taken as soon as they are enabled.
    enable_interrupts();
    disable_interrupts();
}

const CONSOLE_UNPROBED: u8 = 0;
const CONSOLE_DBCN: u8 = 1;
const CONSOLE_LEGACY: u8 = 2;

/// Which SBI console to use, found on first write. Relaxed is enough: every
/// hart that probes stores the same answer, and nothing else is published
/// through this value.
static CONSOLE: AtomicU8 = AtomicU8::new(CONSOLE_UNPROBED);

pub fn console_write(bytes: &[u8]) {
    let mut kind = CONSOLE.load(Ordering::Relaxed);
    if kind == CONSOLE_UNPROBED {
        kind = match sbi::has_debug_console() {
            true => CONSOLE_DBCN,
            false => CONSOLE_LEGACY,
        };
        CONSOLE.store(kind, Ordering::Relaxed);
    }
    if kind == CONSOLE_DBCN && sbi::debug_console_write(bytes) {
        return;
    }
    bytes.iter().copied().for_each(sbi::legacy_putchar);
}

/// Turn the machine off; under QEMU this exits the emulator. Returns if nothing can.
pub fn power_off(failure: bool) {
    test_device::exit(failure, 1);
    sbi::shutdown(failure);
}

/// Start the machine again. Returns if nothing can.
pub fn restart() {
    sbi::restart();
}

/// Let interrupts be taken in supervisor mode (`sstatus.SIE`): only in the
/// idle loop, which holds no references to kernel state.
pub fn enable_interrupts() {
    // SAFETY: `trap::init` installs the trap vector first thing at boot, so
    // an interrupt taken now is handled; the only caller, `idle_once`,
    // holds no references the handler could invalidate.
    unsafe { riscv::register::sstatus::set_sie() };
}

/// Stop interrupts being taken in supervisor mode.
pub fn disable_interrupts() {
    // SAFETY: masking interrupts only delays them; nothing relies on one
    // being taken at once.
    unsafe { riscv::register::sstatus::clear_sie() };
}

/// Whether an interrupt is waiting to be taken: a long kernel call checks
/// this between steps, and stops to let it in (a preemption point).
pub fn interrupt_pending() -> bool {
    let pending = riscv::register::sip::read();
    pending.stimer() || pending.sext() || pending.ssoft()
}

/// Sleep until an interrupt arrives (or return spuriously).
pub fn wait_for_interrupt() {
    riscv::asm::wfi();
}

/// Sleep for good. No interrupt is taken.
pub fn halt() -> ! {
    loop {
        riscv::asm::wfi();
    }
}
