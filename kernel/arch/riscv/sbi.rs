//! Calls into the SBI firmware (OpenSBI), through the `sbi-rt` crate.
//!
//! This module only adapts `sbi-rt` to what the kernel needs, so the rest of
//! the arch code doesn't depend on its types.

use sbi_rt::{ColdReboot, HartMask, NoReason, Physical, Shutdown, SystemFailure};

use crate::mm::PAGE_SIZE;

pub fn has_debug_console() -> bool {
    sbi_rt::probe_extension(sbi_rt::Console).is_available()
}

/// Write bytes with the debug console extension. Returns false on SBI error.
/// Firmware reads the bytes by physical address, so `bytes` must be
/// physically contiguous: true for anything in the kernel image or the
/// direct map, which is everything the kernel prints.
pub fn debug_console_write(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    while !rest.is_empty() {
        let pa = super::paging::virt_to_phys(rest.as_ptr() as usize);
        let ret = sbi_rt::console_write(Physical::new(rest.len(), pa, 0));
        if ret.is_err() {
            return false;
        }
        rest = &rest[ret.value.min(rest.len())..];
    }
    true
}

/// Deprecated legacy console, for firmware without DBCN.
pub fn legacy_putchar(byte: u8) {
    #[allow(deprecated)]
    sbi_rt::legacy::console_putchar(byte as usize);
}

/// Start hart `id` at the physical address `entry`, without address translation, with its
/// id and `argument` in its first two argument registers. Returns false if the firmware
/// can't.
pub fn start_hart(id: usize, entry: usize, argument: usize) -> bool {
    sbi_rt::hart_start(id, entry, argument).is_ok()
}

/// Raise a software interrupt on hart `id`, which was started.
pub fn interrupt_hart(id: usize) {
    let sent = sbi_rt::send_ipi(HartMask::from_mask_base(1, id));
    assert!(
        sent.is_ok(),
        "sbi: hart {id} can't be interrupted: {sent:?}"
    );
}

// These do what they say on all harts that were started, this one too, and wait until it is
// done.

/// `fence.i`: have what was written to memory executed.
pub fn fence_code_everywhere() {
    check(sbi_rt::remote_fence_i(HartMask::all()));
}

/// Flush the cached translation of `va`, in address space `asid` as the hardware counts
/// them.
pub fn flush_page_everywhere(asid: usize, va: usize) {
    let all = HartMask::all();
    check(sbi_rt::remote_sfence_vma_asid(all, va, PAGE_SIZE, asid));
}

/// Flush all cached translations of address space `asid`, as the hardware counts them.
pub fn flush_asid_everywhere(asid: usize) {
    let all = HartMask::all();
    check(sbi_rt::remote_sfence_vma_asid(all, 0, usize::MAX, asid));
}

/// Flush all cached translations.
pub fn flush_all_everywhere() {
    check(sbi_rt::remote_sfence_vma(HartMask::all(), 0, usize::MAX));
}

/// Panic if a fence failed: the kernel relies on them.
fn check(result: sbi_rt::SbiRet) {
    let is_done = result.is_ok();
    assert!(is_done, "sbi: a fence for all harts failed: {result:?}");
}

pub fn shutdown(failure: bool) {
    if failure {
        sbi_rt::system_reset(Shutdown, SystemFailure);
    } else {
        sbi_rt::system_reset(Shutdown, NoReason);
    }
}

/// Start the machine again. Returns if the firmware can't.
pub fn restart() {
    sbi_rt::system_reset(ColdReboot, NoReason);
}

/// Request a supervisor timer interrupt when `time` reaches `deadline`;
/// also clears a pending one. `deadline` is in the same units as the `time`
/// CSR (the SBI specification defines it as an absolute `time` value).
///
/// TODO: each call traps into firmware (hundreds of cycles). Hardware with
/// the Sstc extension lets the kernel write `stimecmp` directly; use it when
/// present (pick the path at boot, see design/hardware.md in sap-docs).
pub fn set_timer(deadline: u64) {
    sbi_rt::set_timer(deadline);
}
