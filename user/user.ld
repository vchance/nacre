ENTRY(_start)

/* Programs load at the start of program memory (`USER_BASE` in the kernel).
   Each group with its own permissions starts on a new page. */
SECTIONS {
    . = 0x400000000000;
    .text   : { *(.text .text.*) }
    . = ALIGN(4K);
    .rodata : { *(.rodata .rodata.*) }
    . = ALIGN(4K);
    .data   : { *(.data .data.*) *(.data.rel.ro .data.rel.ro.*) *(.got .got.*) }
    .bss    : { *(.bss .bss.*) *(COMMON) }
    /DISCARD/ : { *(.eh_frame*) *(.comment) }
}
