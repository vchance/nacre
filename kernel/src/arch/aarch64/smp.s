.section .text

// secondary_entry: where PSCI starts a core, at EL1 with the MMU off and x0
// holding the physical address of its Boot: stack, exception stack, core.
.global secondary_entry
secondary_entry:
    mov     x19, x0
    bl      boot_mmu_on
    ldr     x0, =1f
    br      x0
1:  // The boot tables still map the Boot at its physical address.
    ldr     x1, [x19, #8]
    msr     spsel, #1
    mov     sp, x1
    ldr     x1, [x19]
    msr     spsel, #0
    mov     sp, x1
    ldr     x0, [x19, #16]
    bl      secondary_start
2:  wfe
    b       2b

.ltorg
