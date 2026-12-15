// ap_long_mode: where the start-up routine lands, in 64-bit mode on the
// copy of the kernel's root table; switches to the real one first. Takes a core number, waits for core 0 to have
// counted the cores and made their stacks, then calls ap_entry on its own.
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
    mov edi, eax
    // No stack yet: nothing here needs one.
3:  mov ecx, dword ptr [rip + {go}]
    test ecx, ecx
    jnz 4f
    pause
    jmp 3b
    // A core numbered `go` or more arrived too late to be counted: it parks.
4:  cmp edi, ecx
    jae 2f
    // Core k's stack top is entry k - 1.
    mov rax, [rip + {stacks}]
    mov rsp, [rax + rdi * 8 - 8]
    call {entry}
2:  cli
    hlt
    jmp 2b
