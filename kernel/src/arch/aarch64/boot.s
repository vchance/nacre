// The kernel is a position-independent executable linked at address 0 and
// loaded at some physical address P. The boot code runs with the MMU off, from
// P, so every address it computes with adrp is physical. It relocates the image
// to DIRECT plus P, builds boot tables that map the first 4 GiB both where they
// are and at DIRECT, and jumps to the kernel's own addresses.
//
// It follows the Linux arm64 boot protocol: the image starts with the Image
// header, the MMU is off, and x0 holds the physical address of the device tree.
// A core may arrive at EL2, as on a Raspberry Pi, and is dropped to EL1.

// Where a loader that ignores the header puts a kernel: Linux's convention, and
// where the Raspberry Pi firmware loads kernel8.img.
.equ TEXT_OFFSET, 0x80000

.section .text.head, "ax"
.global _start
_start:
    b       _start_code
    .long   0
    .quad   TEXT_OFFSET
    .quad   __image_size
    // Little endian, 4 KiB pages, anywhere in memory.
    .quad   0x0a
    .quad   0
    .quad   0
    .quad   0
    .ascii  "ARM\x64"
    .long   0

.section .text.boot, "ax"
_start_code:
    mov     x19, x0                      // the device tree, kept until arch_start
    // Only core 0 continues. A Raspberry Pi parks the others itself.
    mrs     x0, mpidr_el1
    and     x0, x0, #0xff
    cbnz    x0, 2f
    drop_to_el1 _start_el1
_start_el1:
    // Mask everything until the kernel's vectors are installed.
    msr     daifset, #0xf

    // Relocate: every R_AARCH64_RELATIVE entry holds the offset of a word to
    // fix and the address it points to, both from the link address 0. The word
    // becomes DIRECT plus the physical address of the image plus that address.
    adrp    x20, __image_start           // where the image is
    mov     x1, #DIRECT
    add     x1, x1, x20
    adrp    x2, __rela_start
    add     x2, x2, :lo12:__rela_start
    adrp    x3, __rela_end
    add     x3, x3, :lo12:__rela_end
5:  cmp     x2, x3
    b.hs    6f
    ldp     x4, x5, [x2], #24            // offset, info
    ldr     x6, [x2, #-8]                // addend
    cmp     w5, #1027                    // R_AARCH64_RELATIVE
    b.ne    5b
    add     x6, x6, x1
    str     x6, [x20, x4]
    b       5b
6:

    // Zero .bss (both ends are 16-byte aligned), which holds the boot tables.
    adrp    x0, __bss_start
    add     x0, x0, :lo12:__bss_start
    adrp    x1, __bss_end
    add     x1, x1, :lo12:__bss_end
1:  cmp     x0, x1
    b.hs    3f
    stp     xzr, xzr, [x0], #16
    b       1b

3:  // Boot tables: one level-1 table under two root entries, so the first 4 GiB
    // appear both at their own addresses and at DIRECT plus them. A gigabyte
    // is normal memory if the kernel or the device tree is in it, and device
    // memory otherwise: the devices are somewhere in the rest, below 4 GiB on
    // a Raspberry Pi 4 and QEMU `virt`.
    adrp    x0, boot_level1
    lsr     x1, x20, #30                 // the kernel's gigabyte
    lsr     x2, x19, #30                 // the device tree's
    mov     x3, #0
7:  lsl     x4, x3, #30
    cmp     x3, x1
    ccmp    x3, x2, #4, ne
    b.eq    8f
    mov     x5, #0x0405                  // valid block, accessed, device
    movk    x5, #0x0060, lsl #48         // never executable
    b       9f
8:  mov     x5, #0x0701                  // valid block, accessed, shareable, normal
9:  orr     x5, x5, x4
    str     x5, [x0, x3, lsl #3]
    add     x3, x3, #1
    cmp     x3, #4
    b.lo    7b
    adrp    x2, boot_root
    orr     x1, x0, #3                   // valid table
    str     x1, [x2]                     // root entry 0: the lower half
    str     x1, [x2, #2048]              // root entry 256: DIRECT
    dsb     sy

    bl      boot_mmu_on
    adrp    x0, 4f
    add     x0, x0, :lo12:4f
    mov     x1, #DIRECT
    add     x0, x0, x1
    br      x0

4:  // Now at the linked addresses. Exceptions use SP_EL1, the rest SP_EL0.
    msr     spsel, #1
    adrp    x0, __exception_stack_top
    add     x0, x0, :lo12:__exception_stack_top
    mov     sp, x0
    msr     spsel, #0
    adrp    x0, __stack_top
    add     x0, x0, :lo12:__stack_top
    mov     sp, x0
    mov     x0, x19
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
    ic      iallu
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
