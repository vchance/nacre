.section .text

// enter_user(frame, stack): keeps the kernel's callee-saved registers and stack
// pointer, then returns into the program. Comes back through leave_user.
.global enter_user
enter_user:
    stp     x29, x30, [sp, #-96]!
    stp     x19, x20, [sp, #16]
    stp     x21, x22, [sp, #32]
    stp     x23, x24, [sp, #48]
    stp     x25, x26, [sp, #64]
    stp     x27, x28, [sp, #80]
    adrp    x9, kernel_sp
    mov     x10, sp
    str     x10, [x9, :lo12:kernel_sp]

    // The program uses SP_EL0; its exceptions start on an empty exception stack.
    msr     spsel, #1
    adrp    x9, __exception_stack_top
    add     x9, x9, :lo12:__exception_stack_top
    mov     sp, x9
    msr     sp_el0, x1
    ldp     x9, x10, [x0, #248]
    msr     elr_el1, x9
    msr     spsr_el1, x10
    ldp     x2, x3, [x0, #16]
    ldp     x4, x5, [x0, #32]
    ldp     x6, x7, [x0, #48]
    ldp     x8, x9, [x0, #64]
    ldp     x10, x11, [x0, #80]
    ldp     x12, x13, [x0, #96]
    ldp     x14, x15, [x0, #112]
    ldp     x16, x17, [x0, #128]
    ldp     x18, x19, [x0, #144]
    ldp     x20, x21, [x0, #160]
    ldp     x22, x23, [x0, #176]
    ldp     x24, x25, [x0, #192]
    ldp     x26, x27, [x0, #208]
    ldp     x28, x29, [x0, #224]
    ldr     x30, [x0, #240]
    ldp     x0, x1, [x0]
    eret

.global leave_user
leave_user:
    msr     spsel, #0
    adrp    x9, kernel_sp
    ldr     x10, [x9, :lo12:kernel_sp]
    mov     sp, x10
    ldp     x19, x20, [sp, #16]
    ldp     x21, x22, [sp, #32]
    ldp     x23, x24, [sp, #48]
    ldp     x25, x26, [sp, #64]
    ldp     x27, x28, [sp, #80]
    ldp     x29, x30, [sp], #96
    ret

.section .bss
.balign 8
kernel_sp:
    .quad 0

// The test programs. Position independent: they are copied elsewhere to run.
// System calls take the number in x0 and the argument in x1.
.section .rodata
.balign 4
.global hello_start
hello_start:
    adr     x19, 3f
1:  ldrb    w1, [x19], #1
    cbz     w1, 2f
    mov     x0, #0
    svc     #0
    b       1b
2:  mov     x0, #1
    svc     #0
3:  .asciz  "hello from user mode\n"
.global hello_end
hello_end:

.balign 4
.global intruder_start
intruder_start:
    ldr     x1, [x0]
    mov     x0, #1
    svc     #0
.global intruder_end
intruder_end:
