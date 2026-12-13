// ap_long_mode: where the start-up routine lands, in 64-bit mode on the
// copy of the kernel's root table; switches to the real one first. Takes a core number and its stack, then calls ap_entry.
.section .text
.global ap_long_mode
ap_long_mode:
    // Segments first: their descriptors are in the start-up page, which the
    // kernel's own tables leave unmapped.
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov rax, [rip + {root}]
    mov cr3, rax
    mov eax, 1
    lock xadd dword ptr [rip + {count}], eax
    inc eax
    cmp eax, {max}
    jae 2f
    mov edi, eax
    lea rsp, [rip + {stacks}]
    mov ecx, eax
    imul rcx, rcx, {stride}
    add rsp, rcx
    call {entry}
2:  cli
    hlt
    jmp 2b
