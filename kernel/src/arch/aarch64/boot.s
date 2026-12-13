// The kernel is linked in the upper half, at DIRECT plus its load address, but
// starts at its load address with the MMU off. Everything here before the
// jump uses only PC-relative addresses, which are then physical.

.equ DIRECT, 0xffff800000000000

.section .text.boot, "ax"
.global _start
_start:
    // Only core 0 continues.
    mrs     x0, mpidr_el1
    and     x0, x0, #0xff
    cbnz    x0, 2f

    // Zero .bss (both ends are 16-byte aligned), which holds the boot tables.
    adrp    x0, __bss_start
    add     x0, x0, :lo12:__bss_start
    adrp    x1, __bss_end
    add     x1, x1, :lo12:__bss_end
1:  cmp     x0, x1
    b.hs    3f
    stp     xzr, xzr, [x0], #16
    b       1b

3:  // Boot tables: one level-1 table under two root entries, so the first 2 GiB
    // appear both at their own addresses and at DIRECT plus them. The first GiB
    // holds the devices, the second the start of RAM and the kernel.
    adrp    x0, boot_level1
    mov     x1, #0x0405                  // valid block, accessed, device
    orr     x1, x1, #0x0060000000000000  // never executable
    str     x1, [x0]
    mov     x1, #0x0701                  // valid block, accessed, shareable, normal
    movk    x1, #0x4000, lsl #16         // at 0x40000000
    str     x1, [x0, #8]
    adrp    x2, boot_root
    orr     x1, x0, #3                   // valid table
    str     x1, [x2]                     // root entry 0: the lower half
    str     x1, [x2, #2048]              // root entry 256: DIRECT
    dsb     sy

    bl      boot_mmu_on
    ldr     x0, =4f
    br      x0

4:  // Now at the linked addresses. Exceptions use SP_EL1, the rest SP_EL0.
    msr     spsel, #1
    ldr     x0, =__exception_stack_top
    mov     sp, x0
    msr     spsel, #0
    ldr     x0, =__stack_top
    mov     sp, x0
    bl      arch_start
2:  wfe
    b       2b

// boot_mmu_on: turns this core's MMU on with the boot tables, which core 0 has
// built, as both TTBR0 and TTBR1. Returns to the physical address it was
// called from, which the boot tables map. Uses x0 to x3.
.global boot_mmu_on
boot_mmu_on:
    mov     x0, #0x00ff                  // attribute 0 normal write-back, 1 device
    msr     mair_el1, x0
    // TCR: 48-bit halves, 4 KiB granules, cacheable inner-shareable walks.
    ldr     x0, =0x00000000b5103510
    mrs     x1, id_aa64mmfr0_el1
    and     x1, x1, #0xf
    mov     x2, #5
    cmp     x1, x2
    csel    x1, x1, x2, lo               // at most 48-bit physical addresses
    orr     x0, x0, x1, lsl #32
    msr     tcr_el1, x0
    adrp    x0, boot_root
    msr     ttbr0_el1, x0
    msr     ttbr1_el1, x0
    isb
    tlbi    vmalle1
    dsb     nsh
    isb
    mrs     x0, sctlr_el1
    orr     x0, x0, #1                   // MMU
    orr     x0, x0, #4                   // data cache
    orr     x0, x0, #0x1000              // instruction cache
    msr     sctlr_el1, x0
    isb
    ret

.ltorg

.section .bss.boot_tables, "aw", @nobits
.balign 4096
boot_root:
    .skip 4096
boot_level1:
    .skip 4096
