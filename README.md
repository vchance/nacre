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

    core/src/              `nacre-core`: the portable logic, which builds for the
                           host too (see Host tests)
      arch.rs              the trait that is the boundary with a machine
      cap.rs               capability tables and rights
      object.rs            endpoints, notifications, memory, budgets
      frames.rs            free memory allocator, page lists
      mm.rs                page table building
      space.rs             a program's address space
      elf.rs               loads the programs
      queue.rs             per-core run queues with stealing, and the idle mask
      shootdown.rs         the protocol that makes unmapped pages unreachable
      sync.rs              the spin lock (and loom's atomics under `--cfg loom`)
      fake.rs              a simulated machine for tests
    kernel/src/kmain.rs    boot and the test programs
    kernel/src/fault.rs    fault handling
    kernel/src/process.rs  processes, scheduler, system calls and messages
    kernel/src/machine.rs  the real machine, as `nacre-core` sees it
    kernel/src/{mm,frames,space}.rs  `nacre-core`'s types fixed to this machine
    fuzz/                  cargo-fuzz targets (the ELF loader)
    user/                  the programs and their library (system calls,
                           shared-memory channels, heap), built for both
                           targets; `fuzzer` attacks the system calls
    kernel/src/arch/       everything CPU- or boot-specific

## Timing and idle

Nothing ticks on a clock. Before a program runs, its core arms a one-shot 10 ms
slice (the generic timer's virtual counter on Arm; on x86-64 the APIC timer in
TSC-deadline mode, or one-shot if the CPU lacks it, both calibrated against the
legacy PIT at boot). The slice is not restarted by system calls, and is
cancelled when the core goes idle. A core with nothing to run announces itself
in an idle mask, looks once more, then sleeps (`wfi`, or `sti; hlt`). Work
pushed onto a queue, and the last busy core finishing, kick a sleeping core
with the same IPI the TLB shootdown uses. The final report lists each core's
wake-ups and timer ticks.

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

## Host tests

The portable logic lives in `core/` (`nacre-core`) and runs on the host, with
no QEMU. What differs between machines is the `Arch` trait (page table entry
bits, the direct map, the frame allocator, instruction cache sync); the kernel
implements it in `kernel/src/machine.rs`, and the tests with `fake.rs`, whose
physical memory is a heap buffer.

    cargo host-test                                  # unit and property tests
    PROPTEST_CASES=5000 cargo host-test              # more random cases
    RUSTFLAGS="--cfg loom" cargo test -p nacre-core --release --target-dir target/loom loom
                                                     # model-check the lock, queues, shootdown
    cargo +nightly fuzz run elf                      # needs cargo-fuzz and nightly

The kernel itself still only runs under QEMU (`cargo arm`, `cargo x86`).

## Test matrix

`scripts/test-matrix.py` boots the kernel on a range of simulated machines and
checks the output: x86 from a GPT USB stick image through UEFI (1 to 12 cores,
two sockets, the older `pc` chipset, `-cpu max`, 6 GiB RAM), and Arm `virt`
(1 to 12 cores, GICv2 and GICv3, Cortex-A53, `-cpu max`, 2 GiB, and on the
Mac's own cores through Apple's hypervisor). `--repeat N` boots each N times.
The Raspberry Pi 4B is run but marked not yet supported. Logs go to `target/matrix/`. Needs macOS
(`hdiutil` builds the stick image).
