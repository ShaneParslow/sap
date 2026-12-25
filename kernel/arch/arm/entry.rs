//! The kernel's first instructions. They run with the MMU off at the image's physical
//! address, so they find things relative to the program counter.
//!
//! What starts the kernel does it as for Linux: in supervisor or hypervisor mode, with
//! interrupts, the MMU and the data cache off, and the device tree's physical address in `r2`.
//! QEMU does that for an ELF image too, but leaves `r2` 0 and has the device tree at the start
//! of RAM. If it is in secure state, the kernel can't tell, and stays there; what starts it
//! then has to set the virtual counter's offset (see `super::timer`).
//!
//! The code leaves hypervisor mode, empties the data caches, zeroes .bss, builds boot page
//! tables (`super::paging` says how addresses are laid out), turns on the MMU and the caches,
//! and jumps to the kernel's linked address, where it calls `arm_start`. The boot tables map:
//! - through TTBR0, the 1 GiB around the image at its physical address, so that the
//!   instructions right after the MMU goes on still have a mapping;
//! - through TTBR1, the direct map of 1.75 GiB from the 512 MiB boundary at or below the
//!   image, so that Rust code can read the device tree and build the real page tables;
//!   and the image where it is linked. All in blocks of 2 MiB.
//!
//! `paging::init` then replaces these with tables that have permissions for each section
//! and map only RAM and known devices.

use super::paging::{KERNEL_VBASE, MEMORY_ATTRIBUTES, PHYSMAP_BASE, RAM_ALIGN, TRANSLATION};

/// The bytes that one entry of a level-1 table maps.
const BLOCK_SIZE: usize = 2 << 20;
/// The low half of a block's entry but for its address: a block (1) of normal memory
/// (attributes 1), for the kernel to read and write, inner shareable (3) and accessed.
const BLOCK: u32 = 1 | 1 << 2 | 3 << 8 | 1 << 10;
/// The high half of an entry whose memory is never executed: neither by the kernel (PXN)
/// nor by programs (XN).
const NEVER_EXECUTE: u32 = 1 << 21 | 1 << 22;
/// The low half of an entry that points at a table, but for its address.
const TABLE: u32 = 3;

// Bits of the system control register.
const SCTLR_MMU: u32 = 1 << 0;
/// Fault every unaligned access.
const SCTLR_ALIGNMENT: u32 = 1 << 1;
const SCTLR_DATA_CACHE: u32 = 1 << 2;
const SCTLR_BRANCH_PREDICTION: u32 = 1 << 11;
const SCTLR_INSTRUCTION_CACHE: u32 = 1 << 12;
/// Exception vectors at 0xffff0000, not where VBAR says.
const SCTLR_HIGH_VECTORS: u32 = 1 << 13;
/// Never execute what is writable: for the kernel, and for what programs may write.
const SCTLR_WXN: u32 = 1 << 19 | 1 << 20;
/// Take exceptions in big-endian order, and in Thumb state.
const SCTLR_BIG_ENDIAN: u32 = 1 << 25;
const SCTLR_THUMB: u32 = 1 << 30;

core::arch::global_asm!(
    r#"
    .section .text.entry, "ax"
    .arm
    .arch_extension virt
    .globl _start
_start:
    cpsid   aif
    mov     r11, r2                 @ the device tree, if it is one

    mrs     r0, cpsr
    and     r1, r0, #0x1f
    cmp     r1, #0x1a
    bne     .Lnot_hypervisor

    @ From hypervisor mode, which is to keep nothing for itself: no second translation and
    @ no traps (HCR, HSTR, HCPTR), the timers left to the kernel (CNTHCTL), its virtual
    @ counter the same as the physical one (CNTVOFF), and the CPU's own identity.
    mov     r1, #0
    mcr     p15, 4, r1, c1, c1, 0
    mcr     p15, 4, r1, c1, c1, 3
    ldr     r2, =0x33ff             @ bits that are always 1
    mcr     p15, 4, r2, c1, c1, 2
    mov     r2, #3
    mcr     p15, 4, r2, c14, c1, 0
    mcrr    p15, 4, r1, r1, c14
    mrc     p15, 0, r2, c0, c0, 0
    mcr     p15, 4, r2, c0, c0, 0
    mrc     p15, 0, r2, c0, c0, 5
    mcr     p15, 4, r2, c0, c0, 5
    bic     r0, r0, #0x1f
    orr     r0, r0, #0x13
    msr     spsr_cxsf, r0
    adr     r1, .Lsupervisor
    msr     elr_hyp, r1
    eret

.Lnot_hypervisor:
    cps     #0x13                   @ supervisor mode, as it should be
.Lsupervisor:

    @ TODO: try this after a boot loader that leaves its caches on, once a board has one: so
    @ far there was nothing in them (QEMU has none, the DongshanPi One's are off).
    @
    @ Write back and empty the data caches, level by level (CLIDR) and line by line
    @ (DCCISW). The boot loader may have left something: of the image, which has to get to
    @ RAM, or what would hide what is written here, or overwrite it later. The caches are
    @ off until the MMU is on, so they stay empty.
    dmb     sy
    mrc     p15, 1, r0, c0, c0, 1   @ CLIDR
    mov     r10, #0                 @ the level, times 2
.Llevel:
    add     r2, r10, r10, lsr #1
    lsr     r1, r0, r2
    and     r1, r1, #7
    cmp     r1, #2                  @ no data in it below that
    blo     .Lnext_level
    mcr     p15, 2, r10, c0, c0, 0  @ choose it (CSSELR)
    isb
    mrc     p15, 1, r1, c0, c0, 0   @ its geometry (CCSIDR)
    and     r2, r1, #7
    add     r2, r2, #4              @ log2 of a line's bytes
    ubfx    r5, r1, #3, #10         @ the last way
    clz     r6, r5                  @ where the way goes
    ubfx    r7, r1, #13, #15        @ the last set
.Lset:
    mov     r9, r5
.Lway:
    orr     r8, r10, r9, lsl r6
    orr     r8, r8, r7, lsl r2
    mcr     p15, 0, r8, c7, c14, 2  @ DCCISW
    subs    r9, r9, #1
    bge     .Lway
    subs    r7, r7, #1
    bge     .Lset
.Lnext_level:
    add     r10, r10, #2
    cmp     r10, #14                @ seven levels at most
    blo     .Llevel
    dsb     sy
    isb

    adr     r4, _start              @ the image's physical address
    ldr     r5, =_start
    sub     r5, r4, r5              @ physical minus linked addresses

    @ The image must be 2 MiB-aligned to be mapped with blocks.
    ldr     r0, ={block_size} - 1
    tst     r4, r0
    bne     .Lhang

    @ Take part in coherency (ACTLR.SMP): a Cortex-A7 only uses its data cache if it does.
    @ Written only if needed, as firmware may not let the kernel.
    mrc     p15, 0, r0, c1, c0, 1
    tst     r0, #0x40
    orreq   r0, r0, #0x40
    mcreq   p15, 0, r0, c1, c0, 1
    isb

    @ Zero .bss, which also zeroes the boot page tables in it.
    ldr     r0, =__bss_start
    ldr     r1, =__bss_end
    add     r0, r0, r5
    add     r1, r1, r5
    mov     r2, #0
    mov     r3, #0
1:  cmp     r0, r1
    strdlo  r2, r3, [r0], #8
    blo     1b

    ldr     r6, =boot_identity
    add     r6, r6, r5              @ the root for TTBR0
    ldr     r7, =boot_root
    add     r7, r7, r5              @ the root for TTBR1
    ldr     r8, =boot_blocks
    add     r8, r8, r5              @ two tables of blocks, for the kernel's half

    @ Identity: entry pa >> 30 of the root maps the 1 GiB around the image.
    ldr     r9, ={block}
    lsr     r0, r4, #30
    orr     r2, r9, r0, lsl #30
    mov     r3, #0
    add     r0, r6, r0, lsl #3
    strd    r2, r3, [r0]

    @ The kernel's half: entries 2 and 3 of its root point at the tables of blocks.
    orr     r2, r8, #{table}
    strd    r2, r3, [r7, #16]
    add     r2, r2, #4096
    strd    r2, r3, [r7, #24]

    @ The direct map, from its first entry on.
    ldr     r0, ={ram_align} - 1
    bic     r2, r4, r0
    orr     r2, r2, r9
    ldr     r3, ={never_execute}
    ldr     r10, ={block_size}
    mov     r0, r8
    ldr     r1, =({physmap_end} - {physmap_base}) / {block_size}
2:  strd    r2, r3, [r0], #8
    add     r2, r2, r10
    subs    r1, r1, #1
    bne     2b

    @ The image, executable all of it: `paging::init` tightens that.
    ldr     r0, =({kernel_vbase} - {physmap_base}) / {block_size} * 8
    add     r0, r8, r0
    orr     r2, r4, r9
    mov     r3, #0
    ldr     r1, =__kernel_end
    add     r1, r1, r5              @ where it ends
    sub     r1, r1, r4
3:  strd    r2, r3, [r0], #8
    add     r2, r2, r10
    subs    r1, r1, r10
    bhi     3b

    @ How to translate, and with which tables.
    ldr     r0, ={attributes}
    mcr     p15, 0, r0, c10, c2, 0  @ MAIR0
    mov     r0, #0
    mcr     p15, 0, r0, c10, c2, 1  @ MAIR1
    ldr     r0, ={translation}
    mcr     p15, 0, r0, c2, c0, 2   @ TTBCR
    isb
    mov     r3, #0
    mcrr    p15, 0, r6, r3, c2      @ TTBR0
    mcrr    p15, 1, r7, r3, c2      @ TTBR1

    @ Nothing from before may be left in the TLB, the instruction cache or the branch
    @ predictor.
    mcr     p15, 0, r3, c8, c7, 0   @ TLBIALL
    mcr     p15, 0, r3, c7, c5, 0   @ ICIALLU
    mcr     p15, 0, r3, c7, c5, 6   @ BPIALL
    dsb     sy
    isb

    mrc     p15, 0, r0, c1, c0, 0   @ SCTLR
    ldr     r1, ={sctlr_clear}
    bic     r0, r0, r1
    ldr     r1, ={sctlr_set}
    orr     r0, r0, r1
    mcr     p15, 0, r0, c1, c0, 0
    isb

    @ To the linked address.
    ldr     pc, =.Lhigh_entry

.Lhigh_entry:
    ldr     sp, =__boot_stack_top
    mov     r0, r11
    mov     r1, r4
    bl      arm_start

.Lhang:
    wfi
    b       .Lhang

    .ltorg

    .section .bss.boot_page_tables, "aw", %nobits
    .balign 4096
boot_identity:
    .space  4096
boot_root:
    .space  4096
    .globl  boot_blocks
boot_blocks:
    .space  8192
    .text
"#,
    block_size = const BLOCK_SIZE,
    block = const BLOCK,
    table = const TABLE,
    never_execute = const NEVER_EXECUTE,
    ram_align = const RAM_ALIGN,
    physmap_base = const PHYSMAP_BASE,
    physmap_end = const PHYSMAP_BASE + super::PHYSMAP_SIZE,
    kernel_vbase = const KERNEL_VBASE,
    attributes = const MEMORY_ATTRIBUTES,
    translation = const TRANSLATION,
    sctlr_clear = const SCTLR_ALIGNMENT
        | SCTLR_HIGH_VECTORS
        | SCTLR_WXN
        | SCTLR_BIG_ENDIAN
        | SCTLR_THUMB,
    sctlr_set = const SCTLR_MMU
        | SCTLR_DATA_CACHE
        | SCTLR_BRANCH_PREDICTION
        | SCTLR_INSTRUCTION_CACHE,
);

unsafe extern "C" {
    /// The boot page tables' blocks for the kernel's half, 1,024 entries.
    static mut boot_blocks: [u64; 1024];
}

/// Map the 2 MiB around the registers at physical address `pa`, which are the console's,
/// where the kernel has its devices, in the boot page tables: for messages before
/// `paging::init`, which maps them there too.
pub fn map_console(pa: usize) {
    let at = super::paging::device_to_virt(pa) & !(BLOCK_SIZE - 1);
    let index = (at - PHYSMAP_BASE) / BLOCK_SIZE;
    // Device memory (attributes 0) instead of normal.
    let low = (pa & !(BLOCK_SIZE - 1)) as u32 | BLOCK & !(1 << 2);
    let entry = u64::from(NEVER_EXECUTE) << 32 | u64::from(low);

    // SAFETY: the boot tables are in use, on this one CPU, and nothing else refers to
    // them; the entry was empty, as nothing else is mapped where devices are.
    unsafe {
        let blocks = &raw mut boot_blocks;
        (&raw mut (*blocks)[index]).write_volatile(entry);
        core::arch::asm!("dsb ishst", "isb", options(nostack));
    }
}
