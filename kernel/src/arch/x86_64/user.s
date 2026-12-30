.section .text

// enter_user(frame, save_rsp): saves the kernel's callee-saved registers,
// stores its stack pointer at save_rsp, then returns into the program. Comes
// back through leave_user.
.global enter_user
enter_user:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rsi], rsp
    // A program loads DS, ES, FS and GS without the kernel, so whatever runs
    // next on this core would read them. Every way to a program is through
    // here: none finds another's, and no new thread anything but zero. They
    // are not saved. Reading them costs little, loading them more, so they are
    // loaded only where one is not zero. Loading GS changes the program's
    // base alone: the kernel's is in KERNEL_GS_BASE but for the few
    // instructions after SYSCALL.
    mov eax, ds
    mov ecx, es
    or eax, ecx
    mov ecx, fs
    or eax, ecx
    mov ecx, gs
    or eax, ecx
    jnz 3f
4:
    // A program that trapped with SYSCALL (vector 256) goes back with SYSRET,
    // which is faster, unless its return address is not in the lower half:
    // SYSRET to a non-canonical one faults in ring 0 on the program's stack.
    cmp qword ptr [rdi + 120], 256
    jne 1f
    mov rax, [rdi + 136]
    shr rax, 47
    jz 2f
1:
    push qword ptr [rdi + 168]
    push qword ptr [rdi + 160]
    push qword ptr [rdi + 152]
    push qword ptr [rdi + 144]
    push qword ptr [rdi + 136]
    mov r15, [rdi + 0]
    mov r14, [rdi + 8]
    mov r13, [rdi + 16]
    mov r12, [rdi + 24]
    mov r11, [rdi + 32]
    mov r10, [rdi + 40]
    mov r9,  [rdi + 48]
    mov r8,  [rdi + 56]
    mov rbp, [rdi + 64]
    mov rsi, [rdi + 80]
    mov rdx, [rdi + 88]
    mov rcx, [rdi + 96]
    mov rbx, [rdi + 104]
    mov rax, [rdi + 112]
    mov rdi, [rdi + 72]
    iretq

// Interrupts off from here: the stack pointer is the program's before SYSRET
// takes it into ring 3. rcx and r11 hold the return address and flags.
2:
    cli
    mov r15, [rdi + 0]
    mov r14, [rdi + 8]
    mov r13, [rdi + 16]
    mov r12, [rdi + 24]
    mov r10, [rdi + 40]
    mov r9,  [rdi + 48]
    mov r8,  [rdi + 56]
    mov rbp, [rdi + 64]
    mov rsi, [rdi + 80]
    mov rdx, [rdi + 88]
    mov rbx, [rdi + 104]
    mov rax, [rdi + 112]
    mov rcx, [rdi + 136]
    mov r11, [rdi + 152]
    mov rsp, [rdi + 160]
    mov rdi, [rdi + 72]
    sysretq

// eax is not zero here.
3:
    xor eax, eax
    mov ds, eax
    mov es, eax
    mov fs, eax
    mov gs, eax
    jmp 4b

// leave_user(kernel_rsp): back onto the kernel stack, returning from enter_user.
.global leave_user
leave_user:
    mov rsp, rdi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

.section .text
