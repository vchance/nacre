/* Linked in the upper half, at DIRECT plus the load address; loaded at the
   load address. QEMU starts _start_physical with the MMU off. */
DIRECT = 0xffff800000000000;
ENTRY(_start_physical)

/* Each group with its own permissions starts on a new page. */
SECTIONS {
    /* RAM starts at 0x40000000 on QEMU virt; the device tree sits at the start. */
    . = DIRECT + 0x40200000;

    __text_start = .;
    .text   : AT(ADDR(.text) - DIRECT) { KEEP(*(.text.boot)) *(.text*) }

    . = ALIGN(4K);
    __rodata_start = .;
    .rodata : AT(ADDR(.rodata) - DIRECT) { *(.rodata*) }

    . = ALIGN(4K);
    __data_start = .;
    .data   : AT(ADDR(.data) - DIRECT) { *(.data*) }
    .bss    : AT(ADDR(.bss) - DIRECT) ALIGN(4K) {
        __bss_start = .;
        *(.bss.boot_tables) *(.bss*) *(COMMON)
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

_start_physical = _start - DIRECT;
