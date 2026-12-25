//! 32-bit Arm: `_start` calls `sap_start` with the thread's start arguments,
//! already in `r0`..`r2` (the thread start convention).

core::arch::global_asm!(
    r#"
    .section .text.entry, "ax"
    .globl _start
    .type _start, %function
_start:
    bl      sap_start
1:  b       1b
"#
);
