// SPDX-License-Identifier: Apache-2.0
// The start of a program that uses the shared C library
// (docs/design-shared-libraries.md, stage 2): where the program's `main` and
// its own start and end functions are, handed to the library. Nothing else of
// the start is here, so that a new library needs no program built again.

typedef void (*hook)(void);

extern int main(int argc, char **argv);
extern hook __init_array_start[] __attribute__((visibility("hidden")));
extern hook __init_array_end[] __attribute__((visibility("hidden")));
extern hook __fini_array_start[] __attribute__((visibility("hidden")));
extern hook __fini_array_end[] __attribute__((visibility("hidden")));

__attribute__((used, visibility("hidden"))) const struct {
    int (*main)(int, char **);
    hook *init_start, *init_end, *fini_start, *fini_end;
} __nacre_parts = {main, __init_array_start, __init_array_end, __fini_array_start, __fini_array_end};

/* The mark of a program with C in it: no kernel image is made with one. */
__attribute__((used, retain)) const char __nacre_c_mark[] = "NACRE-C-PROGRAM";

/* The stack pointer is as the parent left it only before anything has run:
   what is at it is taken first. */
__attribute__((naked, used)) void _start(unsigned long argument)
{
    __asm__("lea 8(%rsp), %rsi\n"
            "lea __nacre_parts(%rip), %rdx\n"
            "jmp __nacre_program@PLT\n");
}
