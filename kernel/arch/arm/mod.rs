//! 32-bit Arm (ARMv7-A with LPAE, the generic timer and a GICv2: Cortex-A7 and A15), in
//! supervisor mode.

mod cache;
mod console;
mod entry;
pub mod interrupts;
pub mod paging;
pub mod program;
mod psci;
mod reboot_register;
mod start_registers;
pub mod timer;
pub mod trap;
mod write_buffer;

pub use cache::{empty_caches, sync_code};
pub use console::write as console_write;
pub use paging::{DEVICES_END, PHYSMAP_SIZE, USER_END, phys_to_virt, virt_to_phys};
pub use trap::UserContext;
pub use write_buffer::drain_writes;

use core::arch::asm;

use crate::cpu::{self, Cpu};
use crate::devicetree;
use crate::mm::{self, BootAllocator};
use entry::Origin;

/// Called by the entry code, running at the kernel's linked address on the boot page
/// tables, with what may be the device tree's address and the image's physical address.
/// Turns them into the architecture-neutral `BootInfo`, sets up traps, paging, the
/// interrupt controller and the timer, and enters the generic kernel.
#[unsafe(no_mangle)]
extern "C" fn arm_start(dtb: usize, image_pa: usize) -> ! {
    cpu::init(cpu_id());
    paging::set_kernel_pbase(image_pa);
    trap::init();

    // Without one, it is where QEMU puts it for a kernel that isn't Linux.
    let dtb = if dtb == 0 { paging::ram_base() } else { dtb };
    let tree = devicetree::open(dtb);

    // The console first, so that a panic later in boot can be read, then a way to end.
    let console = console::find(&tree);
    if let Some(registers) = console {
        entry::map_console(registers.start);
        console::init(registers);
    }
    psci::init(&tree);

    crate::clock::init(timer::frequency(&tree));
    timer::init();

    let mut boot = devicetree::parse(dtb, cpu_id());
    let reserved = boot.reserved.push(crate::paging::kernel_image());
    assert!(reserved, "boot: no room to reserve the kernel image");
    let controller = interrupts::find(&tree).into_iter().flatten();
    let others = interrupts::sigmastar::find(&tree).into_iter().flatten();
    let reboot = reboot_register::find(&tree);
    let write_buffer = write_buffer::find(&tree);
    let start = start_registers::find(&tree);
    let devices = console.into_iter().chain(controller).chain(others);
    for registers in devices.chain(reboot).chain(write_buffer).chain(start) {
        boot.keep_device(registers);
    }

    let mut alloc = BootAllocator::new(mm::free_regions(&boot.memory, &boot.reserved));
    crate::paging::init(&boot, &mut alloc);
    interrupts::init();

    crate::kmain(boot, alloc)
}

/// Have the kernel find `cpu` as the one it runs on: in the thread pointer register that
/// only the kernel can use (`TPIDRPRW`).
pub fn set_this_cpu(cpu: &'static Cpu) {
    // SAFETY: nothing else uses the register.
    unsafe { asm!("mcr p15, 0, {}, c13, c0, 4", in(reg) cpu, options(nomem, nostack)) };
}

/// The CPU that this runs on.
pub fn this_cpu() -> &'static Cpu {
    let cpu: *const Cpu;
    // SAFETY: only reads the register.
    unsafe { asm!("mrc p15, 0, {}, c13, c0, 4", out(reg) cpu, options(nomem, nostack)) };
    // SAFETY: `set_this_cpu`, first thing at boot, put a reference there that is good for
    // ever.
    unsafe { &*cpu }
}

/// The number of the CPU that this runs on, as the device tree has it: its place in the
/// machine, from MPIDR.
fn cpu_id() -> usize {
    let id: usize;
    // SAFETY: only reads MPIDR.
    unsafe { asm!("mrc p15, 0, {}, c0, c0, 5", out(reg) id, options(nomem, nostack)) };
    id & 0xff_ffff
}

/// Whether the kernel can run on the CPU that `node` describes: if it knows how to start
/// it, which is through the firmware, or by registers for that.
pub fn is_usable_cpu(node: &fdt::standard_nodes::Cpu) -> bool {
    if start_registers::is_for(node.ids().first()) {
        return true;
    }
    let method = node.property("enable-method");
    let method = method.and_then(|method| method.as_str());
    method == Some("psci") && psci::is_there()
}

/// Start the CPU that `cpu` is for, which is off until now. Returns whether that worked; it
/// comes some time later (`arm_start_other`).
pub fn start_cpu(cpu: &'static Cpu) -> bool {
    if start_registers::is_for(cpu.id()) {
        start_registers::start_cpu(entry::prepare_other(cpu, Origin::BootRom));
        return true;
    }
    psci::start_cpu(cpu.id(), entry::prepare_other(cpu, Origin::Firmware))
}

/// The entry code calls this on a CPU that `start_cpu` started, with its `Cpu`, running at
/// the kernel's linked address on the boot page tables. Sets the CPU up as `arm_start` does
/// the first.
#[unsafe(no_mangle)]
extern "C" fn arm_start_other(cpu: &'static Cpu) -> ! {
    set_this_cpu(cpu);
    crate::paging::activate_kernel();
    trap::init();
    interrupts::init_own();
    timer::init();
    cpu::run_started()
}

/// Interrupt the CPU of `cpu` (`cpu::nudge`).
pub fn interrupt_cpu(cpu: &Cpu) {
    interrupts::interrupt_cpu(cpu);
}

/// Resume a thread in user mode with the registers in `context`.
pub fn return_to_user(context: &mut UserContext) -> ! {
    trap::resume_user(context)
}

/// Wait for an interrupt, handle it, and return with interrupts disabled, as they are
/// when this is called. The idle loop.
///
/// The CPU sleeps with interrupts disabled, which still wakes it: with them enabled, one
/// that came just before would be handled first, and the CPU then sleep although the
/// handler made a thread runnable.
pub fn idle_once() {
    // SAFETY: `trap::init` had exceptions handled first thing at boot, and this function
    // holds no references the handler could invalidate: one that waits is taken between
    // the last instructions.
    unsafe {
        asm!(
            "dsb sy",
            "wfi",
            "cpsie i",
            "isb",
            "cpsid i",
            options(nostack)
        )
    };
}

/// Whether an interrupt is waiting to be taken: a long kernel call checks this between
/// steps, and stops to let it in (a preemption point).
pub fn interrupt_pending() -> bool {
    const INTERRUPT: usize = 1 << 7;
    let pending: usize;
    // SAFETY: only reads ISR.
    unsafe { asm!("mrc p15, 0, {}, c12, c1, 0", out(reg) pending, options(nomem, nostack)) };
    pending & INTERRUPT != 0
}

/// Turn the machine off; under QEMU this ends the emulator. Its exit status is 0 even
/// after a failure, which only the log tells. Returns if nothing can.
pub fn power_off(_failure: bool) {
    psci::power_off();
}

/// Start the machine again. Returns if nothing can.
pub fn restart() {
    psci::restart();
    reboot_register::restart();
}

/// Sleep for good. No interrupt is taken.
pub fn halt() -> ! {
    loop {
        // SAFETY: only sleeps, with interrupts disabled.
        unsafe { asm!("wfi", options(nomem, nostack)) };
    }
}
