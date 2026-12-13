# Nacre

An experimental operating system in Rust. See `ARCHITECTURE.md` for the design.

## Run in QEMU

    cargo arm    # AArch64, QEMU virt
    cargo x86    # x86-64, UEFI

Quit QEMU with Ctrl-A then X.

To see the fault handler work, add `--features fault-test` to either command.
`--features stack-test` overflows the stack into its guard page; every core's kernel and exception stacks have one, and `--features ap-stack-test` overflows core 1's.
`--features memory-test` allocates all free memory; `--features pan-test` has the kernel read program memory directly, which must fault where the CPU has PAN (Arm) or SMAP (x86-64). `MEM=1G` changes the RAM; `CORES=1` changes the core count (default 4, at most 8).

## Boot a PC from USB

1. `cargo x86` (builds and fills `target/usb/`).
2. Copy the `EFI` folder from `target/usb/` to the top of a FAT32 USB stick.
3. Save your BitLocker recovery key, turn Secure Boot off, and pick the stick
   from the boot menu.

The x86-64 build leaves the firmware's boot services and draws its own text. Hold the power button to shut down.

## Layout

    kernel/src/kmain.rs    portable code (no `unsafe`, no assembly)
    kernel/src/fault.rs    portable fault handling
    kernel/src/mm.rs       portable page table building
    kernel/src/frames.rs   portable free memory allocator
    kernel/src/space.rs    a program's address space
    kernel/src/process.rs  processes, scheduler, system calls and messages
    kernel/src/cap.rs      capability tables and rights
    kernel/src/object.rs   endpoints, notifications, memory, budgets
    kernel/src/elf.rs      loads the programs
    kernel/src/sync.rs     the spin lock around the scheduler
    user/                  the programs and their library (system calls,
                           shared-memory channels, heap), built for both
                           targets; `fuzzer` attacks the system calls
    kernel/src/arch/       everything CPU- or boot-specific

## Memory layout

On both architectures the kernel runs in the upper half, at `DIRECT`
(0xffff_8000_0000_0000) plus each physical address: its own image, and all RAM
and devices it uses. A program's tables hold only its own memory in the lower
half; on x86-64 they also share the kernel's upper-half entries. The kernel
keeps a program's tables active while it handles that program's system calls.
Cached translations are tagged per program (ASIDs; PCIDs where the CPU has
them), so switching programs does not flush them. PAN (Arm) and SMEP and SMAP
(x86-64) stop the kernel from running or touching program memory directly,
where the CPU has them; the boot line `page tables on:` says which are on.

Programs may use floating point and SIMD; the kernel, itself built soft-float,
saves their registers whenever they stop running (XSAVE, or FXSAVE, on x86-64).
AArch64 programs are built for the hard-float target. x86-64 programs are still
built soft-float and use SIMD only through inline assembly such as
`user::simd`. On x86-64 programs call the kernel with SYSCALL, returning by
SYSRET where the return address allows and IRET otherwise.

The boot line `meltdown:` says whether the CPU declares itself immune to
Meltdown (CSV3 on Arm, or a core Arm lists as unaffected; RDCL_NO or an AMD
CPU on x86-64). Where it does not, programs share the kernel's tables and
page-table isolation is still to do.

## Budgets

Every program gets a budget of 1024 pages in capability slot 31. Its page
tables, code, stack and every memory object it allocates are charged to it and
refunded when freed; `split` carves out a smaller budget to hand on. Running
out returns an error.

## Test matrix

`scripts/test-matrix.py` boots the kernel on a range of simulated machines and
checks the output: x86 from a GPT USB stick image through UEFI (1 to 12 cores,
two sockets, the older `pc` chipset, `-cpu max`, 6 GiB RAM), and Arm `virt`
(1 to 12 cores, GICv2 and GICv3, Cortex-A53, `-cpu max`, 2 GiB, and on the
Mac's own cores through Apple's hypervisor). `--repeat N` boots each N times.
The Raspberry Pi 4B is run but marked not yet supported. Logs go to `target/matrix/`. Needs macOS
(`hdiutil` builds the stick image).
