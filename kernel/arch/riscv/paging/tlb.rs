//! Which address space is active, and the translations the hardware caches.
//!
//! The `satp` register names the active address space: its root table and an
//! address-space identifier (ASID). The TLB caches translations tagged with
//! the ASID, so switching needs no flush, but an entry changed or removed
//! must be flushed (`sfence.vma`) before the kernel relies on the change.
//! Hardware may implement fewer ASID bits than the kernel hands out, or
//! none: address spaces whose ASID doesn't fit run as ASID 0, and are
//! flushed by flushing everything.

use core::sync::atomic::{AtomicUsize, Ordering};

use riscv::register::satp;

use crate::arch::riscv::sbi;
use crate::cpu;

/// How many ASID bits the hardware implements (0 to 16), found at boot.
static ASID_BITS: AtomicUsize = AtomicUsize::new(0);

/// Find how many ASID bits `satp` implements: write all ones and read back
/// what sticks (the privileged specification's method).
///
/// Called once at boot, in the kernel's address space, before any other is
/// active. Until then every address space runs as ASID 0.
fn probe_asid_bits() -> usize {
    let saved = satp::read();
    // SAFETY: same root and mode, only the ASID changes; the kernel's
    // mappings are global, so they stay valid under any ASID.
    unsafe { satp::set(satp::Mode::Sv39, 0xffff, saved.ppn()) };
    let bits = satp::read().asid().count_ones() as usize;
    // SAFETY: restores the previous value.
    unsafe { satp::set(satp::Mode::Sv39, saved.asid(), saved.ppn()) };

    ASID_BITS.store(bits, Ordering::Relaxed);
    bits
}

/// Whether the hardware can tell address space `asid` apart by its
/// identifier.
fn hardware_asid(asid: u16) -> bool {
    (asid as usize) < 1 << ASID_BITS.load(Ordering::Relaxed)
}

/// Switch from the entry code's page table to the kernel's own, rooted at physical
/// address `root`. Returns how many ASID bits the hardware has.
///
/// # Safety
/// Everything the kernel is about to touch, including its own code, stack and the direct
/// map it uses for page tables, must be mapped.
pub unsafe fn activate_kernel(root: usize) -> usize {
    // SAFETY: everything the kernel touches next is mapped in this space
    // (caller's guarantee). ASID 0 is the kernel's own.
    unsafe { satp::set(satp::Mode::Sv39, 0, root >> 12) };
    riscv::asm::sfence_vma_all();
    probe_asid_bits()
}

/// Switch to the address space rooted at physical address `root` with
/// identifier `asid`, unless it is already active. With hardware ASIDs the
/// TLB keeps every space's entries apart, so switching flushes nothing;
/// without them, every switch flushes the TLB.
pub fn activate(root: usize, asid: u16) {
    let current = satp::read();
    let hardware = if hardware_asid(asid) {
        asid as usize
    } else {
        0
    };
    if current.ppn() == root >> 12 && current.asid() == hardware {
        return;
    }

    // SAFETY: user address spaces share the kernel's upper half, so the
    // kernel stays mapped across the switch.
    unsafe { satp::set(satp::Mode::Sv39, hardware, root >> 12) };
    if hardware == 0 {
        riscv::asm::sfence_vma_all();
    }
}

/// Flush the TLB entry for `va` in address space `asid`, on all harts.
///
/// TODO: only on those that the address space was active on: with several, every page that
/// is mapped or unmapped interrupts them all (design/multicore.md in sap-docs, step 9).
pub fn flush_page(asid: u16, va: usize) {
    let is_alone = cpu::others().next().is_none();
    match hardware_asid(asid) {
        true if is_alone => riscv::asm::sfence_vma(asid as usize, va),
        true => sbi::flush_page_everywhere(asid as usize, va),
        false if is_alone => riscv::asm::sfence_vma_all(),
        false => sbi::flush_all_everywhere(),
    }
}

/// Flush every TLB entry of address space `asid`, on all harts (before it is reused).
pub fn flush_asid(asid: u16) {
    let is_alone = cpu::others().next().is_none();
    match hardware_asid(asid) {
        true if is_alone => {
            // SAFETY: sfence.vma only invalidates TLB entries; rs1 = zero
            // means every address.
            unsafe {
                core::arch::asm!("sfence.vma zero, {}", in(reg) asid as usize, options(nostack))
            };
        }
        true => sbi::flush_asid_everywhere(asid as usize),
        false if is_alone => riscv::asm::sfence_vma_all(),
        false => sbi::flush_all_everywhere(),
    }
}

/// Have the hardware see what was written to page tables until now before what is
/// written to them from now on.
pub fn order_table_writes() {
    // SAFETY: only orders writes.
    unsafe { core::arch::asm!("fence w, w", options(nostack)) };
}
