//! 32-bit Arm: `svc` with arguments and results in `r0`..`r12`.

use core::arch::{asm, naked_asm};

/// Argument and result registers of a system call, in order (`r0`..`r11`): a 64-bit word
/// of a message takes two. The call number goes in the register after them (`r12`), which
/// some calls use to return an error code.
pub type Registers = [usize; 12];

/// Make system call `number` with `regs` as its arguments; on return
/// `regs` holds the results. Returns what the kernel left in the number
/// register.
///
/// # Safety
/// The call must be one whose effects on this program's memory the caller
/// accounts for (most touch none, or only the IPC buffer).
#[inline(always)]
pub unsafe fn syscall(number: usize, regs: &mut Registers) -> usize {
    // SAFETY: `regs` can be read and written; the rest is the caller's guarantee.
    unsafe { supervisor_call(regs, number) }
}

/// `syscall`, as a function of its own: the call uses registers that the compiler keeps
/// for itself (`r7` or `r11`, the frame pointer, and `r6`), so no inline assembly may
/// name them.
#[unsafe(naked)]
unsafe extern "C" fn supervisor_call(regs: *mut Registers, number: usize) -> usize {
    naked_asm!(
        // `r0` last, to find it again below the others.
        "push {{r4-r11, lr}}",
        "push {{r0}}",
        "mov r12, r1",
        "ldm r0, {{r0-r11}}",
        "svc #0",
        // `lr`, which the kernel keeps too, is the only one that holds no result.
        "pop {{lr}}",
        "stm lr, {{r0-r11}}",
        "mov r0, r12",
        "pop {{r4-r11, pc}}",
    )
}

/// The time counter (the virtual one of the generic timer), in ticks of
/// `BootInfo::timer_hz`.
#[inline(always)]
pub fn time() -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: reading a counter the kernel lets user mode read. The barrier keeps it from
    // being read before what comes first in the program is done.
    unsafe {
        asm!("isb", "mrrc p15, 1, {}, {}, c14", out(reg) low, out(reg) high,
             options(nomem, nostack));
    }
    u64::from(high) << 32 | u64::from(low)
}

/// Order memory and device accesses before this against those after it.
#[inline(always)]
pub fn device_fence() {
    // SAFETY: only orders accesses. Without `nomem`, the compiler keeps them in
    // order too.
    unsafe { asm!("dsb sy", options(nostack)) };
}

/// The thread pointer register (`TPIDRURW`), which holds the IPC buffer's
/// address (the thread start convention).
#[inline(always)]
pub fn thread_pointer() -> usize {
    let value: usize;
    // SAFETY: reading a register.
    unsafe { asm!("mrc p15, 0, {}, c13, c0, 2", out(reg) value, options(nomem, nostack)) };
    value
}
