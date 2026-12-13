ENTRY(_start)

SECTIONS {
    /* RAM starts at 0x40000000 on QEMU virt; the device tree sits at the start. */
    . = 0x40080000;

    .text   : { KEEP(*(.text.boot)) *(.text*) }
    .rodata : ALIGN(4K) { *(.rodata*) }
    .data   : ALIGN(4K) { *(.data*) }
    .bss    : ALIGN(16) {
        __bss_start = .;
        *(.bss*) *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    . = ALIGN(16);
    . += 64K;
    __stack_top = .;
}
