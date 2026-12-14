/* A position-independent kernel. It is linked at address 0 and the boot code
   relocates it to wherever it was loaded, seen through the direct map (see
   boot.s), so the same image runs where QEMU `virt` loads it, at 0x40080000,
   and where a Raspberry Pi loads it, at 0x80000. The file starts with the Arm64
   Image header, so a boot loader treats it as a Linux kernel and passes the
   device tree in x0. */
ENTRY(_start)

/* One segment: no ELF headers in the image, so offset 0 is the Image header. */
PHDRS {
    image PT_LOAD FLAGS(7);
}

/* Each group with its own permissions starts on a new page. */
SECTIONS {
    . = 0;
    __image_start = .;
    __text_start = .;
    .text   : { KEEP(*(.text.head)) KEEP(*(.text.boot)) *(.text*) } :image

    . = ALIGN(4K);
    __rodata_start = .;
    .rodata : { *(.rodata*) }
    /* Only the boot code reads these: it applies the relocations. */
    .rela.dyn : {
        __rela_start = .;
        *(.rela.dyn) *(.rela*)
        __rela_end = .;
    }
    .dynsym  : { *(.dynsym) }
    .dynstr  : { *(.dynstr) }
    .hash    : { *(.hash) }
    .gnu.hash : { *(.gnu.hash) }

    . = ALIGN(4K);
    __data_start = .;
    .data   : { *(.data*) }
    .got    : { *(.got) *(.got.plt) }
    .dynamic : { *(.dynamic) }
    /* The boot tables come first in .bss, which must be zeroed by the boot
       code: a boot loader loads only the file's contents. */
    .bss    : ALIGN(4K) {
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
    . += 128K;
    __stack_top = .;
    __image_end = .;

    /DISCARD/ : { *(.comment) *(.eh_frame*) *(.note*) *(.interp) }
}

/* What the Image header says: how much memory the kernel needs from its start,
   the zeroed part included. */
__image_size = ABSOLUTE(__image_end - __image_start);
/* The part of the image that is in the file. */
__file_end = ABSOLUTE(__bss_start);
