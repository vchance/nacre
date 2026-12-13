ENTRY(_start)

/* Each group with its own permissions starts on a new page. */
SECTIONS {
    /* RAM starts at 0x40000000 on QEMU virt; the device tree sits at the start. */
    . = 0x40200000;

    __text_start = .;
    .text   : { KEEP(*(.text.boot)) *(.text*) }

    . = ALIGN(4K);
    __rodata_start = .;
    .rodata : { *(.rodata*) }

    . = ALIGN(4K);
    __data_start = .;
    .data   : { *(.data*) }
    .bss    : ALIGN(16) {
        __bss_start = .;
        *(.bss*) *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    /* Exceptions run on their own stack, so an overflow can still be reported. */
    . = ALIGN(16);
    . += 16K;
    __exception_stack_top = .;

    . = ALIGN(4K);
    __stack_guard = .;
    . += 4K;
    __stack_bottom = .;
    . += 64K;
    __stack_top = .;
}
