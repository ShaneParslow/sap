//! RISC-V (RV64GC, S-mode under SBI firmware).

mod caps;
mod entry;
pub mod interrupts;
mod paging;
mod sbi;
mod test_device;
pub mod timer;
pub mod trap;
mod vspace;

pub use caps::{
    ArchCap, FRAME_RIGHTS_ALL, PtMapping, create_object, is_frame_type, object_bits, unmapped_frame,
};
pub use paging::{
    AddressSpace, MAX_UNTYPED_BITS, PHYSMAP_SIZE, USER_END, UserMapping, phys_to_virt, walk_user,
};
pub use trap::UserContext;
pub use vspace::assign_asid;
#[cfg(feature = "audit")]
pub use vspace::audit;

use core::sync::atomic::{AtomicU8, Ordering};

use sap_abi::error;

use crate::boot::Region;
use crate::devicetree;
use crate::mm::{self, BootAllocator, PAGE_SIZE};

/// Called by the entry code, running at the kernel's linked address on the
/// boot page table, with OpenSBI's arguments and the image's physical
/// address. Turns them into the architecture-neutral `BootInfo`, sets up
/// traps, paging, the interrupt controller and the timer, and enters the
/// generic kernel.
#[unsafe(no_mangle)]
extern "C" fn riscv_start(hart_id: usize, dtb: usize, image_pa: usize) -> ! {
    paging::set_kernel_pbase(image_pa);
    trap::init();

    // Find QEMU's test device first, so that a panic later in boot still
    // exits the emulator with a failure status.
    let test_device = devicetree::find_device(dtb, &["sifive,test0"]);
    if let Some(address) = test_device {
        test_device::init(address);
    }

    let mut boot = devicetree::parse(dtb, hart_id);
    let reserved = boot.reserved.push(paging::kernel_image());
    assert!(reserved, "boot: no room to reserve the kernel image");
    if let Some(start) = test_device {
        let size = PAGE_SIZE;
        let kept = boot.kernel_devices.push(Region { start, size });
        assert!(kept, "boot: no room for the test device");
    }
    if let Some(registers) = interrupts::find(&devicetree::open(dtb), hart_id) {
        let kept = boot.kernel_devices.push(registers);
        assert!(kept, "boot: no room for the interrupt controller");
    }

    let mut alloc = BootAllocator::new(mm::free_regions(&boot.memory, &boot.reserved));
    paging::init(&boot, &mut alloc);
    interrupts::init();
    #[cfg(feature = "cheri")]
    trap::enable_cheri();

    timer::init(boot.timer_hz);
    crate::kmain(boot, alloc)
}

/// Switch to the address space a thread's address-space capability names.
/// Returns false if it isn't a live address-space root.
pub fn activate_vspace(cap: crate::cap::Cap) -> bool {
    vspace::activate(cap)
}

/// Handle an invocation of an architecture capability, found in `slot`.
///
/// # Safety
/// `slot` must be the live slot holding `cap`.
pub unsafe fn invoke(
    slot: *mut crate::slots::Slot,
    cap: ArchCap,
    message: &mut crate::invocation::Message,
) -> Result<usize, usize> {
    // SAFETY: `slot` is the live slot holding `cap` (this function's
    // contract), which is `vspace::invoke`'s.
    unsafe { vspace::invoke(slot, cap, message) }
}

/// What deleting an architecture capability does to the page tables.
pub fn finalise_cap(cap: ArchCap, last: bool) {
    vspace::finalise(cap, last)
}

/// Whether `cap` is a live address-space root.
pub fn is_vspace_root(cap: crate::cap::Cap) -> bool {
    vspace::is_root(cap)
}

/// Physical address of a kernel object at kernel address `ptr`.
pub fn kernel_to_phys(ptr: usize) -> usize {
    paging::virt_to_phys(ptr)
}

/// The kernel address of a thread's IPC buffer at user address `va` in the
/// frame `frame` names. The kernel reads and writes messages there on the
/// thread's behalf, so the capability must allow both, and be to RAM, as the
/// kernel can't reach other frames; and the whole buffer, aligned, must be
/// inside the frame. Returns an error code (`sap_abi::error`) otherwise.
pub fn ipc_buffer_address(frame: crate::cap::Cap, va: usize) -> Result<usize, usize> {
    const SIZE: usize = core::mem::size_of::<sap_abi::message::IpcBuffer>();
    let crate::cap::Cap::Arch(ArchCap::Frame {
        pa,
        size_bits,
        rights: FRAME_RIGHTS_ALL,
        device: false,
        ..
    }) = frame
    else {
        return Err(error::INVALID_CAPABILITY);
    };

    let offset = va & ((1 << size_bits) - 1);
    if va % SIZE != 0 || offset + SIZE > 1 << size_bits {
        return Err(error::ALIGNMENT_ERROR);
    }
    Ok(phys_to_virt(pa + offset))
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

/// Power off the machine; under QEMU this exits the emulator.
pub fn shutdown(failure: bool) -> ! {
    test_device::exit(failure, 1);
    sbi::shutdown(failure);
    halt()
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
    pending.stimer() || pending.sext()
}

/// Sleep until an interrupt arrives (or return spuriously).
pub fn wait_for_interrupt() {
    riscv::asm::wfi();
}

pub fn halt() -> ! {
    loop {
        riscv::asm::wfi();
    }
}
