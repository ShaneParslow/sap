/* The receiver (receiver.rs) runs where run.py puts it: in RAM that neither U-Boot nor
   the kernel's image uses. */
ENTRY(_start)
SECTIONS
{
    . = 0x26000000;
    .text : { *(.text.start) *(.text .text.*) *(.rodata .rodata.*) *(.data .data.*) }
    .bss : { *(.bss .bss.*) }
    /DISCARD/ : { *(.ARM.*) }
}
