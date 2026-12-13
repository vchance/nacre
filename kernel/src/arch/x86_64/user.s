.section .text

// enter_user(frame): keeps the kernel's callee-saved registers and stack
// pointer, then returns into the program. Comes back through leave_user.
.global enter_user
enter_user:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rip + kernel_rsp], rsp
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

.global leave_user
leave_user:
    mov rsp, [rip + kernel_rsp]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

.section .data
.balign 8
kernel_rsp:
    .quad 0

// The test programs. Position independent: they are copied elsewhere to run.
// System calls take the number in rax and the argument in rdi.
.section .rdata, "dr"
.global hello_start
hello_start:
    lea rsi, [rip + 3f]
1:  movzx edi, byte ptr [rsi]
    test edi, edi
    jz 2f
    inc rsi
    xor eax, eax
    int 0x80
    jmp 1b
2:  mov eax, 1
    int 0x80
3:  .asciz "hello from user mode\n"
.global hello_end
hello_end:

.global intruder_start
intruder_start:
    mov rax, [rdi]
    mov eax, 1
    int 0x80
.global intruder_end
intruder_end:
.section .text
