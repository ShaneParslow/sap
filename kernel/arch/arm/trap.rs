//! Taking exceptions (traps), and returning to user mode.
//!
//! Each kind of exception has a vector and, on Arm, a processor mode with a stack pointer
//! and a link register of its own. The kernel uses only those of supervisor mode: each
//! vector's code puts the return address and the interrupted status on supervisor mode's
//! stack (`srsdb`) and goes on in that mode.
//!
//! - **From user mode**, that stack pointer is `CONTEXT_FRAME_END` bytes into the
//!   `UserContext` of the thread that ran, at the start of its TCB: so its registers are
//!   saved straight into the TCB, as seL4 does. Then the code switches to this CPU's
//!   kernel stack and calls `user_trap`. The kernel stack holds nothing between entries,
//!   so one stack serves every thread that runs on the CPU.
//! - **From the kernel** (the idle loop, boot checks, or a kernel bug), it is the kernel
//!   stack: the registers go there, and `kernel_trap` returns to the interrupted code.
//!
//! The interrupted status tells which it was. The kernel runs with interrupts disabled
//! except in the idle loop, so kernel code is never preempted.

use core::arch::{asm, global_asm};

use sap_abi::fault;

/// The bits of the status register (CPSR) for user mode, with interrupts enabled.
///
/// Fast interrupts (FIQ, 0x40) stay off, as the kernel uses none. Errors of accesses that
/// are only reported later (asynchronous aborts) are taken in user mode: they are most
/// likely of the thread that runs.
const USER_MODE: usize = 0x10 | FIQ_OFF;
const FIQ_OFF: usize = 1 << 6;
/// The bits of it that aren't the thread's to choose: the mode, and what is held back.
const PRIVILEGED: usize = 0x1df;
/// Set while the thread runs Thumb instructions.
const THUMB: usize = 1 << 5;

/// Registers holding system call arguments and results: from r0 on.
const A0: usize = 0;
/// Register holding the system call number: r12.
const NUMBER: usize = 12;
const SP: usize = 13;
const LR: usize = 14;

/// Saved registers of a thread, in its TCB. The layout must match the assembly below.
#[repr(C)]
#[derive(Default)]
pub struct UserContext {
    /// r0..r12, sp and lr.
    r: [usize; 15],
    /// The interrupted pc.
    pc: usize,
    status: usize,
    /// The register for user mode's thread pointer (`TPIDRURW`), which user mode can
    /// write itself.
    thread_pointer: usize,
}

/// Where the parts of a `UserContext` are for the assembly: the thread pointer comes
/// right after what the hardware saves.
const PC_OFFSET: usize = core::mem::offset_of!(UserContext, pc);
const CONTEXT_FRAME_END: usize = core::mem::offset_of!(UserContext, thread_pointer);
const _: () = assert!(PC_OFFSET == 60 && CONTEXT_FRAME_END == PC_OFFSET + 8);

impl UserContext {
    /// Registers for a thread that starts at `entry` with stack `sp` and `arg` in its
    /// first argument register, in user mode with interrupts enabled.
    ///
    /// TODO: the floating-point unit is off for user threads, since the kernel doesn't
    /// save its registers on a switch; a thread that uses it faults. Save and restore
    /// them (lazily, on first use) before user code needs it.
    pub fn new_user(entry: usize, sp: usize, arg: usize) -> Self {
        let mut context = Self::default();
        context.r[SP] = sp;
        context.r[A0] = arg;
        context.set_pc(entry);
        context.reset_status();
        context
    }

    pub fn syscall_number(&self) -> usize {
        self.r[NUMBER]
    }

    /// System call argument `i` (0..12).
    pub fn arg(&self, i: usize) -> usize {
        self.r[A0 + i]
    }

    /// Set system call result `i` (0..13), returned in the argument registers and the
    /// one that had the number.
    pub fn set_result(&mut self, i: usize, value: usize) {
        self.r[A0 + i] = value;
    }

    /// The 64-bit word that a system call has from argument register `i` on, the low half
    /// first: a message word.
    pub fn word(&self, i: usize) -> u64 {
        (self.arg(i + 1) as u64) << 32 | self.arg(i) as u64
    }

    /// Set the 64-bit word from result register `i` on: a message word, or a badge.
    pub fn set_word(&mut self, i: usize, word: u64) {
        self.set_result(i, word as usize);
        self.set_result(i + 1, (word >> 32) as usize);
    }

    /// Make the interrupted system call run again when the thread resumes: its return
    /// address is that of the next instruction.
    pub fn restart_syscall(&mut self) {
        self.pc -= if self.is_thumb() { 2 } else { 4 };
    }

    /// Register `i` in `sap_abi::reg` order: pc, lr, sp, thread pointer, r0..r12. The pc
    /// is as `bx` takes it, with bit 0 set in Thumb code.
    pub fn user_reg(&self, i: usize) -> usize {
        match i {
            0 => self.pc | self.is_thumb() as usize,
            3 => self.thread_pointer,
            _ => self.r[Self::reg_index(i)],
        }
    }

    pub fn set_user_reg(&mut self, i: usize, value: usize) {
        match i {
            0 => self.set_pc(value),
            3 => self.thread_pointer = value,
            _ => self.r[Self::reg_index(i)] = value,
        }
    }

    /// The index in `r` of register `i` in `sap_abi::reg` order, but for the two that
    /// aren't there.
    fn reg_index(i: usize) -> usize {
        match i {
            1 => LR,
            2 => SP,
            4..=16 => A0 + i - 4,
            _ => panic!("no register {i}"),
        }
    }

    /// Reset the status to a fresh user thread's, keeping nothing the thread could have
    /// set but which instructions it runs, Thumb or not: that belongs to its pc.
    pub fn reset_status(&mut self) {
        self.status = USER_MODE | self.status & THUMB;
    }

    /// Continue at `address`: in Thumb code if bit 0 is set. The other bits that don't
    /// belong in an instruction's address are dropped, as the hardware leaves open what
    /// returning to such an address does.
    fn set_pc(&mut self, address: usize) {
        if address & 1 != 0 {
            self.pc = address & !1;
            self.status |= THUMB;
        } else {
            self.pc = address & !3;
            self.status &= !THUMB;
        }
    }

    fn is_thumb(&self) -> bool {
        self.status & THUMB != 0
    }
}

/// What the entry code saves on the kernel stack when the kernel itself is interrupted:
/// the same but for the thread pointer.
#[repr(C)]
struct KernelFrame {
    r: [usize; 15],
    pc: usize,
    status: usize,
}

/// The kinds of exceptions, as the vectors number them for `user_trap` and
/// `kernel_trap`.
mod exception {
    pub const UNDEFINED: usize = 0;
    pub const SYSTEM_CALL: usize = 1;
    pub const PREFETCH_ABORT: usize = 2;
    pub const DATA_ABORT: usize = 3;
    pub const INTERRUPT: usize = 4;
    /// Reset, hypervisor calls and fast interrupts, none of which should come.
    pub const OTHER: usize = 5;
}

global_asm!(
    r#"
    .section .text
    .arm

    @ The code of a vector, for exceptions of `kind`, whose link register is `ahead` bytes
    @ after the instruction that was interrupted, or after the one to return to.
    .macro exception name, kind, ahead
\name:
    .if \ahead
    sub     lr, lr, #\ahead
    .endif
    srsdb   sp!, #0x13              @ onto supervisor mode's stack: lr, and the status
    cpsid   aif, #0x13
    stmdb   sp, {{r0-r14}}^         @ user mode's registers, below those
    mov     r1, #\kind
    b       trap_entry
    .endm

    exception vector_undefined, {undefined}, 0
    exception vector_system_call, {system_call}, 0
    exception vector_prefetch_abort, {prefetch_abort}, 4
    exception vector_data_abort, {data_abort}, 8
    exception vector_interrupt, {interrupt}, 4
    exception vector_other, {other}, 4

    @ sp is at the saved pc, r1 the kind; the other registers are free, once saved.
trap_entry:
    ldr     r2, [sp, #4]            @ the interrupted status
    sub     r0, sp, #{pc}           @ where the registers were saved
    and     r2, r2, #0x1f
    cmp     r2, #0x10
    bne     .Lfrom_kernel

    @ --- From user mode: r0 is the thread's UserContext. ---
    mrc     p15, 0, r2, c13, c0, 2  @ TPIDRURW
    str     r2, [r0, #{thread_pointer}]

    @ user_trap(*mut UserContext, kind) on this CPU's kernel stack, from its top, which
    @ its `Cpu` has (TPIDRPRW). It never returns; it ends in return_to_user.
    mrc     p15, 0, r2, c13, c0, 4
    ldr     sp, [r2, #{stack_top}]
    bl      user_trap
1:  b       1b

.Lfrom_kernel:
    @ --- From the kernel: r0 is a KernelFrame on its stack, below sp. ---
    @ Its own sp and lr instead of user mode's, which have the same places.
    add     r2, r0, #{pc} + 8
    str     r2, [r0, #13 * 4]
    str     lr, [r0, #14 * 4]
    mov     r4, r0
    bic     sp, r0, #7              @ functions want it aligned to 8 bytes
    bl      kernel_trap

    @ Return to the interrupted kernel code.
    ldr     lr, [r4, #14 * 4]
    mov     sp, r4
    ldm     sp, {{r0-r12}}
    add     sp, sp, #{pc}
    clrex
    rfeia   sp!

    @ return_to_user(context: *mut UserContext) -> !
    .globl return_to_user
return_to_user:
    ldr     r1, [r0, #{thread_pointer}]
    mcr     p15, 0, r1, c13, c0, 2  @ TPIDRURW
    @ Another thread's exclusive access isn't this one's to complete.
    clrex
    add     sp, r0, #{pc}
    ldmdb   sp, {{r0-r14}}^         @ user mode's registers
    nop
    @ The pc and the status; sp is then where the next exception saves them.
    rfeia   sp!
    .ltorg

    .balign 32
    .globl exception_vectors
exception_vectors:
    b       vector_other            @ reset
    b       vector_undefined
    b       vector_system_call
    b       vector_prefetch_abort
    b       vector_data_abort
    b       vector_other            @ a hypervisor call
    b       vector_interrupt
    b       vector_other            @ a fast interrupt
"#,
    undefined = const exception::UNDEFINED,
    system_call = const exception::SYSTEM_CALL,
    prefetch_abort = const exception::PREFETCH_ABORT,
    data_abort = const exception::DATA_ABORT,
    interrupt = const exception::INTERRUPT,
    other = const exception::OTHER,
    pc = const PC_OFFSET,
    thread_pointer = const CONTEXT_FRAME_END,
    stack_top = const crate::cpu::STACK_TOP,
);

unsafe extern "C" {
    fn exception_vectors();
    fn return_to_user(context: *mut UserContext) -> !;
}

/// Have exceptions taken by the code above, and leave nothing on that firmware may have
/// let user mode do.
pub fn init() {
    let vectors = exception_vectors as *const () as usize;
    // SAFETY: that code saves and restores all state it touches. The other registers
    // only change what user mode can do.
    unsafe {
        asm!(
            "mcr p15, 0, {vectors}, c12, c0, 0", // VBAR
            "mcr p15, 0, {zero}, c1, c0, 2",     // CPACR: no floating point
            "mcr p15, 0, {zero}, c13, c0, 3",    // TPIDRURO, which user mode can read
            "mcr p15, 0, {zero}, c9, c14, 0",    // PMUSERENR: no performance counters
            "isb",
            vectors = in(reg) vectors,
            zero = in(reg) 0,
            options(nostack),
        );
    }
}

/// Resume user mode with the registers in `context`.
///
/// The reference is the last use of the registers this kernel entry makes:
/// `return_to_user` restores every register from it, and never comes back.
///
/// The mode is set here, on the only way to a program, rather than trusted to be right:
/// a new TCB is all zeros, which is no mode that programs run in.
pub fn resume_user(context: &mut UserContext) -> ! {
    context.status = context.status & !PRIVILEGED | USER_MODE;

    // SAFETY: `context` is the running thread's saved registers, in its TCB, which
    // outlives the switch to user mode, and where the next exception saves them.
    unsafe { return_to_user(context) }
}

/// The entry code calls this with the current thread's saved registers, in its TCB, after
/// an exception of `kind` in user mode. It never returns; it ends in `sched::run`, which
/// resumes some thread.
///
/// `context` stays a raw pointer: during the call the kernel reads and writes these
/// registers through the thread's TCB too (system call results, IPC, scheduling), so no
/// reference to them may live across it. It is read here only field by field, before
/// anything else touches them; system calls get the thread itself.
#[unsafe(no_mangle)]
extern "C" fn user_trap(context: *mut UserContext, kind: usize) -> ! {
    crate::cpu::this().presence.enter();
    match kind {
        exception::INTERRUPT => on_interrupt(),

        exception::SYSTEM_CALL => {
            let tcb = crate::sched::current();
            // SAFETY: the current thread is live; this only takes the address of its
            // registers.
            let own = unsafe { &raw mut (*tcb).context };
            debug_assert!(own == context, "trap: registers of another thread");
            // SAFETY: the current thread is live and running, and no reference to its
            // registers exists: `context` is a raw pointer.
            unsafe { crate::syscall::handle(tcb) };
        }

        _ => {
            if kind == exception::UNDEFINED {
                // The link register is after the instruction, by its size.
                // SAFETY: the entry code passes the running thread's live registers, and
                // nothing else refers to them.
                unsafe { (*context).restart_syscall() };
            }
            // SAFETY: as above.
            let pc = unsafe { (*context).pc };
            let Abort { status, address } = abort(kind);
            let fault = crate::fault::Fault {
                kind: fault_kind(kind, status),
                pc,
                address,
                cause: status,
            };
            // SAFETY: the current thread is live and running.
            unsafe { crate::fault::deliver(crate::sched::current(), fault) };
        }
    }

    #[cfg(feature = "audit")]
    crate::audit::run();

    crate::sched::run()
}

/// What the hardware says about an abort: a memory access that failed.
struct Abort {
    /// The fault status register: why, in its low 6 bits.
    status: usize,
    /// The address that was accessed.
    address: usize,
}

/// The abort that an exception of `kind` just reported; zeros if it is none.
fn abort(kind: usize) -> Abort {
    let (status, address): (usize, usize);
    // SAFETY: these only read registers.
    unsafe {
        match kind {
            exception::PREFETCH_ABORT => asm!(
                "mrc p15, 0, {}, c5, c0, 1", // IFSR
                "mrc p15, 0, {}, c6, c0, 2", // IFAR
                out(reg) status, out(reg) address, options(nomem, nostack)
            ),
            exception::DATA_ABORT => asm!(
                "mrc p15, 0, {}, c5, c0, 0", // DFSR
                "mrc p15, 0, {}, c6, c0, 0", // DFAR
                out(reg) status, out(reg) address, options(nomem, nostack)
            ),
            _ => (status, address) = (0, 0),
        }
    }
    Abort { status, address }
}

// Reasons in a fault status register, in the format for long descriptors.
const STATUS_REASON: usize = 0x3f;
/// Reported some time after the access: which one isn't known.
const ASYNCHRONOUS: usize = 0b01_0001;
const ASYNCHRONOUS_PARITY: usize = 0b01_1001;
const ALIGNMENT: usize = 0b10_0001;
/// A breakpoint, among others.
const DEBUG: usize = 0b10_0010;

/// The kind of fault (`sap_abi::fault`) that a user exception of `kind` makes, with an
/// abort's `status`: a memory fault, or any other exception.
fn fault_kind(kind: usize, status: usize) -> usize {
    let is_abort = matches!(kind, exception::PREFETCH_ABORT | exception::DATA_ABORT);
    let is_other = matches!(
        status & STATUS_REASON,
        ASYNCHRONOUS | ASYNCHRONOUS_PARITY | ALIGNMENT | DEBUG
    );
    if is_abort && !is_other {
        fault::VM
    } else {
        fault::USER_EXCEPTION
    }
}

/// Take an interrupt: the timer's, or a device's. If both wait, the other one interrupts
/// again.
fn on_interrupt() {
    if super::timer::is_due() {
        crate::clock::on_interrupt();
    } else {
        crate::interrupt::on_interrupt();
    }
}

/// The entry code calls this with the registers it saved on the kernel stack, after an
/// exception of `kind` in the kernel; it returns to the interrupted code. Nothing else
/// refers to `frame`.
#[unsafe(no_mangle)]
extern "C" fn kernel_trap(frame: &mut KernelFrame, kind: usize) {
    let Abort { status, address } = abort(kind);
    let is_debug = status & STATUS_REASON == DEBUG;
    match kind {
        exception::INTERRUPT => crate::cpu::in_interrupt(on_interrupt),

        exception::PREFETCH_ABORT if is_debug => {
            crate::debug!("breakpoint at {:#x}", frame.pc);
            // Go on after it: the kernel has no Thumb code.
            frame.pc += 4;
        }

        _ => {
            let name = match kind {
                exception::UNDEFINED => "undefined instruction, before",
                exception::PREFETCH_ABORT => "prefetch abort at",
                exception::DATA_ABORT => "data abort at",
                _ => "exception",
            };
            panic!(
                "unhandled {name} {:#x}: status {status:#x}, address {address:#x}, lr {:#x}",
                frame.pc, frame.r[LR]
            )
        }
    }
}

/// Trap into the handler and come back; used as a boot check.
pub fn breakpoint() {
    // SAFETY: the handler skips the instruction and returns.
    unsafe { asm!("bkpt #0", options(nostack)) };
}
