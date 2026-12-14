// One stub per CPU exception. Vectors 8, 10-14, 17, 21, 29 and 30 get an error
// code from the CPU; the others push a zero so every frame looks the same.
.altmacro
.macro stub n
exception_\n:
    .if !((\n == 8) || ((\n >= 10) && (\n <= 14)) || (\n == 17) || (\n == 21) || (\n == 29) || (\n == 30))
    push 0
    .endif
    push \n
    jmp save_and_handle
.endm

.macro address n
    .quad exception_\n
.endm

.section .text
.set i, 0
.rept 32
    stub %i
    .set i, i + 1
.endr

// SYSCALL: no stack switch, no frame; rcx holds the return address and r11
// the flags. SWAPGS brings in the per-core data (kernel stack pointer, and a
// scratch slot for the program's), and goes back before anything else runs, so
// interrupts and exceptions always see the program's GS. An NMI or machine
// check between these instructions finds RSP and GS in between states, so they
// run on their own IST stacks and never use GS or the interrupted RSP. Builds the frame an
// interrupt from ring 3 would have pushed, so everything after is shared.
.global syscall_entry
syscall_entry:
    swapgs
    mov gs:[8], rsp
    mov rsp, gs:[0]
    push {user_data}
    push qword ptr gs:[8]
    push r11
    push {user_code}
    push rcx
    swapgs
    push 0
    push 128
    jmp save_and_handle

.global timer_stub
timer_stub:
    push 0
    push 0x20
    jmp save_and_handle

.global kick_stub
kick_stub:
    push 0
    push 0xf0
    jmp save_and_handle

// Needs no acknowledgement.
.global spurious_stub
spurious_stub:
    iretq

save_and_handle:
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    cld
    mov rdi, rsp
    call arch_exception
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16
    iretq

// One stub per device interrupt vector, 0x30 to 0xef.
.section .text
.set i, 48
.rept 192
    stub %i
    .set i, i + 1
.endr

.section .rdata, "dr"
.balign 8
.global device_stubs
device_stubs:
.set i, 48
.rept 192
    address %i
    .set i, i + 1
.endr
.global exception_stubs
exception_stubs:
.set i, 0
.rept 32
    address %i
    .set i, i + 1
.endr
.section .text
.noaltmacro
