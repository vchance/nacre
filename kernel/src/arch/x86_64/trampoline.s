// Copied to a page below 1 MiB, where a start-up interrupt sends each new core
// in 16-bit real mode. It goes straight to 64-bit mode on a copy of the root
// table below 4 GiB, then jumps to ap_long_mode, which may lie anywhere.
// Fixed layout, patched by smp.rs:
//   8  GDT: null, 64-bit code, data (accessed bits set: the page is read-only)
//   32 GDT pointer (limit, base)
//   40 CR3, 44 CR4, 48 CR0, 52 EFER
// then code at 56, ending in a far jump to trampoline_long in this page, which
// jumps to the address at trampoline_entry.
.section .text
.balign 16
.global trampoline_start
trampoline_start:
.code16
    .byte 0xeb, 54
    .skip 6
    .quad 0
    .quad 0x00af9b000000ffff
    .quad 0x00cf93000000ffff
    .word 23
    .long 0
    .skip 2
    .long 0
    .long 0
    .long 0
    .long 0
    cli
    mov ax, cs
    mov ds, ax
    lgdt [32]
    mov eax, dword ptr [44]
    mov cr4, eax
    mov eax, dword ptr [40]
    mov cr3, eax
    mov ecx, 0xc0000080
    mov eax, dword ptr [52]
    xor edx, edx
    wrmsr
    mov eax, dword ptr [48]
    mov cr0, eax
    // Far jump to 64-bit code: selector 0x08, 32-bit offset.
    .byte 0x66, 0xea
.global trampoline_target
trampoline_target:
    .long 0
    .word 0x08
.code64
.global trampoline_long
trampoline_long:
    // mov rax, imm64; jmp rax
    .byte 0x48, 0xb8
.global trampoline_entry
trampoline_entry:
    .quad 0
    .byte 0xff, 0xe0
.global trampoline_end
trampoline_end:
