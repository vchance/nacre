.section .text

// secondary_entry: where PSCI starts a core, at EL1 or EL2 with the MMU off and
// x0 holding the physical address of its Boot: stack, exception stack, core.
.global secondary_entry
secondary_entry:
    mov     x19, x0
    drop_to_el1 secondary_el1
secondary_el1:
    bl      boot_mmu_on
    adrp    x0, 1f
    add     x0, x0, :lo12:1f
    mov     x1, #DIRECT
    add     x0, x0, x1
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

// secondary_spin_entry: where a core released from a spin table starts, with
// nothing in x0. It finds its Boot by its core number.
.global secondary_spin_entry
secondary_spin_entry:
    mrs     x0, mpidr_el1
    mov     x3, #0xffffff                // affinity levels 3 to 0
    movk    x3, #0xff, lsl #32
    and     x0, x0, x3
    adrp    x4, CORE_MPIDR
    add     x4, x4, :lo12:CORE_MPIDR
    mov     x5, #0
3:  cmp     x5, #{max}
    b.hs    4f                           // not in the table: park
    ldr     x6, [x4, x5, lsl #3]
    add     x5, x5, #1
    cmp     x6, x0
    b.ne    3b
    sub     x0, x5, #1
    mov     x1, #24                      // size_of Boot
    adrp    x2, SECONDARY_BOOT
    add     x2, x2, :lo12:SECONDARY_BOOT
    madd    x0, x0, x1, x2
    b       secondary_entry
4:  wfe
    b       4b

.ltorg
