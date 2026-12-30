// Shared by the boot code and the code that starts the other cores.

.equ DIRECT, 0xffff800000000000

// drop_to_el1: if running at EL2, continues at `\resume` at EL1 with the MMU
// and caches off, every register but x9 as it was. Uses x9. At EL1, falls
// through. At EL2 on a CPU with the GIC system registers, EL1 is let use them.
.macro drop_to_el1 resume
    mrs     x9, CurrentEL
    cmp     x9, #8
    b.ne    99f
    mov     x9, #(1 << 31)               // EL1 is AArch64
    msr     hcr_el2, x9
    mrs     x9, id_aa64pfr0_el1          // a GIC system register interface?
    ubfx    x9, x9, #24, #4
    cbz     x9, 98f
    mov     x9, #9                       // ICC_SRE_EL2: SRE and Enable, so EL1 can use
    msr     S3_4_C12_C9_5, x9            // the GICv3 system registers (GICv2: harmless)
    isb
98:
    mov     w9, #0x0800                  // SCTLR_EL1's reserved bits, MMU off
    movk    w9, #0x30d0, lsl #16
    msr     sctlr_el1, x9
    mov     x9, #3                       // EL1 may use the physical counter and timer
    msr     cnthctl_el2, x9
    msr     cntvoff_el2, xzr
    mrs     x9, midr_el1
    msr     vpidr_el2, x9
    mrs     x9, mpidr_el1
    msr     vmpidr_el2, x9
    mov     x9, #0x33ff                  // EL1 may use FP and SIMD
    msr     cptr_el2, x9
    msr     hstr_el2, xzr
    // MDCR_EL2, whose reset is UNKNOWN: no trap of EL1's or EL0's debug and
    // performance monitor registers, and debug exceptions to EL1 (every bit
    // 0), with all the event counters EL1's (HPMN, bits 4:0, is PMCR_EL0.N
    // where there is PMUv3: PMUVer not 0 or 0xf).
    mrs     x9, id_aa64dfr0_el1
    ubfx    x9, x9, #8, #4
    cbz     x9, 97f
    cmp     x9, #0xf
    b.eq    96f
    mrs     x9, pmcr_el0
    ubfx    x9, x9, #11, #5
    b       97f
96: mov     x9, #0
97: msr     mdcr_el2, x9
    mov     x9, #0x3c5                   // EL1 with SP_EL1, interrupts masked
    msr     spsr_el2, x9
    adr     x9, \resume
    msr     elr_el2, x9
    eret
99:
.endm

