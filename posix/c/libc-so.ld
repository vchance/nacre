/* The shared C library's own end functions: `exit` walks them as it does a
   program's, so that the starter is asked to run none (`DT_FINI_ARRAY` is
   refused). Added to what the linker does by itself. */
SECTIONS {
    .fini_table : {
        . = ALIGN(8);
        PROVIDE_HIDDEN(__fini_array_start = .);
        KEEP(*(SORT_BY_INIT_PRIORITY(.fini_array.*))) KEEP(*(.fini_array))
        PROVIDE_HIDDEN(__fini_array_end = .);
    }
}
INSERT AFTER .data.rel.ro;
