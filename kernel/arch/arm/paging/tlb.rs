//! Which address space is active, and the translations the hardware caches.
//!
//! The register TTBR0 names the active address space: its root table and an
//! address-space identifier (ASID) of 8 bits. The TLB caches translations with the ASID,
//! so switching needs no flush, but an entry changed or removed must be flushed before
//! the kernel relies on the change. Address spaces whose ASID doesn't fit run as ASID 0,
//! and are flushed on every switch to one of them.
//!
//! The hardware reads page tables as another CPU would, through the caches: a barrier
//! (`dsb`) before each flush makes what was written to them visible to it, and one after
//! waits until the flush is done. A flush is for all CPUs: the hardware tells the others,
//! without interrupting them.

use core::arch::asm;

/// How many ASID bits the hardware has.
const ASID_BITS: usize = 8;

/// The hardware's identifier for address space `asid`: 0 for all that it has no own one
/// for, which the kernel has too, in whose address space nothing is mapped for programs.
fn hardware_asid(asid: u16) -> usize {
    let has_own = (asid as usize) < 1 << ASID_BITS;
    if has_own { asid as usize } else { 0 }
}

/// Switch from the entry code's page tables to the kernel's own, rooted at physical
/// address `root`. Returns how many ASID bits the hardware has.
///
/// The root has no entries for user addresses, so it serves for TTBR0 as well while no
/// program's address space is active.
///
/// # Safety
/// Everything the kernel is about to touch, including its own code, stack and the direct
/// map it uses for page tables, must be mapped.
pub unsafe fn activate_kernel(root: usize) -> usize {
    // SAFETY: everything the kernel touches next is mapped in these tables (caller's
    // guarantee), at the same physical addresses as before, so either translation serves
    // until the old ones are flushed.
    unsafe {
        asm!(
            "dsb ishst",
            "mcrr p15, 0, {root}, {zero}, c2",
            "mcrr p15, 1, {root}, {zero}, c2",
            "isb",
            "mcr p15, 0, {zero}, c8, c7, 0", // TLBIALL
            "dsb ish",
            "isb",
            root = in(reg) root,
            zero = in(reg) 0,
            options(nostack),
        );
    }
    ASID_BITS
}

/// Switch to the address space rooted at physical address `root` with identifier `asid`,
/// unless it is already active.
pub fn activate(root: usize, asid: u16) {
    let hardware = hardware_asid(asid);
    let high = hardware << 16;

    let (current, current_high): (usize, usize);
    // SAFETY: reads TTBR0.
    unsafe {
        asm!("mrrc p15, 0, {}, {}, c2", out(reg) current, out(reg) current_high,
             options(nomem, nostack));
    }
    if (current, current_high) == (root, high) {
        return;
    }

    // SAFETY: TTBR0 has nothing of the kernel's. Root and ASID change at once, so no
    // translation is cached with the wrong ASID.
    unsafe {
        asm!("dsb ishst", "mcrr p15, 0, {}, {}, c2", "isb", in(reg) root, in(reg) high,
             options(nostack));
    }
    if hardware == 0 {
        flush_shared_asid();
    }
}

/// Flush what this CPU has in the TLB for ASID 0, which several address spaces share.
fn flush_shared_asid() {
    // SAFETY: only drops cached translations: TLBIASID, of one address space, on this CPU.
    unsafe {
        asm!("dsb ish", "mcr p15, 0, {}, c8, c7, 2", "dsb ish", "isb", in(reg) 0,
             options(nostack));
    }
}

/// Flush the TLB entry for `va` in address space `asid`, on all CPUs.
pub fn flush_page(asid: u16, va: usize) {
    let page = va & !0xfff | hardware_asid(asid);
    // SAFETY: only drops cached translations: TLBIMVAIS, of one address.
    unsafe {
        asm!("dsb ish", "mcr p15, 0, {}, c8, c3, 1", "dsb ish", "isb", in(reg) page,
             options(nostack));
    }
}

/// Flush every TLB entry of address space `asid`, on all CPUs (before it is reused).
pub fn flush_asid(asid: u16) {
    // SAFETY: only drops cached translations: TLBIASIDIS, of one address space.
    unsafe {
        asm!("dsb ish", "mcr p15, 0, {}, c8, c3, 2", "dsb ish", "isb",
             in(reg) hardware_asid(asid), options(nostack));
    }
}

/// Have the hardware see what was written to page tables until now before what is
/// written to them from now on.
pub fn order_table_writes() {
    // SAFETY: only orders writes.
    unsafe { asm!("dmb ishst", options(nostack)) };
}
