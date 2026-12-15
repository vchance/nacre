.section .text

// secondary_entry: where PSCI starts a core, at EL1 or EL2 with the MMU off and
// x0 holding the physical address of its Boot: stack, exception stack, core,
// MPIDR, next. Its stacks are not in the boot tables, so it moves to the
// kernel's before it uses them.
.global secondary_entry
secondary_entry:
    mov     x19, x0
    drop_to_el1 secondary_el1
secondary_el1:
    // With the MMU off these are read from memory, where core 0 wrote them out.
    ldr     x20, [x19]
    ldr     x21, [x19, #8]
    ldr     x22, [x19, #16]
    bl      boot_mmu_on
    adrp    x0, 1f
    add     x0, x0, :lo12:1f
    mov     x1, #DIRECT
    add     x0, x0, x1
    br      x0
1:  adrp    x0, {root}
    add     x0, x0, :lo12:{root}
    ldr     x0, [x0]
    dsb     ish
    msr     ttbr1_el1, x0
    isb
    tlbi    vmalle1
    dsb     nsh
    isb
    msr     spsel, #1
    mov     sp, x21
    msr     spsel, #0
    mov     sp, x20
    mov     x0, x22
    bl      secondary_start
2:  wfe
    b       2b

// secondary_spin_entry: where a core released from a spin table starts, with
// nothing in x0. It finds its Boot by its MPIDR.
.global secondary_spin_entry
secondary_spin_entry:
    mrs     x0, mpidr_el1
    mov     x3, #0xffffff                // affinity levels 3 to 0
    movk    x3, #0xff, lsl #32
    and     x0, x0, x3
    adrp    x1, SPIN_LIST
    add     x1, x1, :lo12:SPIN_LIST
    ldr     x1, [x1]
3:  cbz     x1, 4f                       // not in the list: park
    ldr     x2, [x1, #24]
    cmp     x2, x0
    b.eq    5f
    ldr     x1, [x1, #32]
    b       3b
4:  wfe
    b       4b
5:  mov     x0, x1
    b       secondary_entry

.ltorg
