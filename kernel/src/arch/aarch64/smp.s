.section .text

// secondary_entry: where PSCI starts a core, at EL1 with the MMU off and x0
// pointing at its Boot: stack, exception stack, core number, page table root.
.global secondary_entry
secondary_entry:
    ldr     x1, [x0, #8]
    msr     spsel, #1
    mov     sp, x1
    ldr     x1, [x0]
    msr     spsel, #0
    mov     sp, x1
    ldr     x1, [x0, #24]
    ldr     x0, [x0, #16]
    bl      secondary_start
1:  wfe
    b       1b
