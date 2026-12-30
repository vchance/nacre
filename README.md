# Nacre

An experimental operating system in Rust: a small capability microkernel for
x86-64 (UEFI) and AArch64, with drivers, file systems, network stacks and
everything else meant to be ordinary programs.

> **Work in progress, experimental.** Nacre is a research project in active
> development by one person (with AI assistance). It is not ready for any real
> use. Interfaces, including the system-call interface, change without notice;
> there is no stable release; large parts of the plan are not built; and it
> has had no outside security review. Do not run it where its isolation
> matters. Some of the security protections the design calls for do not exist
> yet (see "Status" below).

## Goals

The aim is a general-purpose operating system for real machines, built around
these goals, in priority order (`ARCHITECTURE.md` section 2 has the full list,
the non-goals and the rules for when goals conflict):

1. **Isolation and least authority.** A program can affect only what its
   capabilities name. There are no users, no root and no global namespace.
2. **A trusted base one person can understand.** Drivers and protocols stay out
   of the kernel; `unsafe` stays under 10% of kernel lines; every kernel path
   is bounded or preemptible.
3. **Predictable performance.** Low tail latency, CPU-time guarantees for
   admitted threads, and scaling across cores matter more than peak
   single-thread speed.
4. **Runs on real machines.** x86-64 PCs and AArch64 boards first; device
   support grows through user-space drivers.
5. **A usable way to get software:** native Rust programs against the `user`
   library, and WASI components.

Not goals: POSIX in the kernel or the Linux ABI, 32-bit CPUs, kernel drivers,
swap and overcommit, full formal verification. A POSIX library in user space is
planned (docs/design-posix.md).

## Status

Built, and tested in QEMU; what has also run on real hardware is listed below.

- **Kernel, on both architectures:** capabilities and budgets, message passing
  with a same-core fast path, threads and domains, fault handling, teardown and
  revocation, fixed priorities, CPU budgets and periods with an admission test,
  memory objects of any size, entropy and wall-clock time, and the first stages
  of fine-grained locking.
- **Console and shell:** over a serial line, or a PC's screen and PS/2 keyboard;
  one kernel, `full`, has files, a network and USB beside them (see below).
- **The IOMMU, on x86-64 with Intel VT-d only** (`docs/iommu.md`): a driver's
  device reaches only the memory the driver was given.
- **Drivers as ordinary programs, on x86-64:** virtio disk and network, NVMe,
  Intel's I210 and 82576 network cards, and USB (xHCI controllers, hubs,
  sticks, a keyboard with the US layout, CDC network adapters). Disk, network
  and USB drivers are restarted when they fail.
- **Pearl, a file system** with checksums and atomic commits, and the file
  service on top of it (`docs/filesystem.md`).
- **A network service:** IPv4, DHCP, DNS, TCP and HTTP; and HTTPS (TLS 1.3 only) in
  a program of its own, built on rustls and about 70 outside packages kept in
  `third_party/` (`docs/design-tls.md`, `docs/third-party.md`).
- **Random addresses** for a program's code, stack, heap and mapping windows
  (`docs/design-aslr.md`). Only the windows of the first program, the root task,
  are random.
- **Signed boot with UEFI Secure Boot** (`docs/design-signed-boot.md`), tested
  with throw-away keys. No real signing key exists and no release is signed.

None of the shell, the drivers or the services is in the default kernel: each
needs a kernel built with a feature.

**On real hardware,** all of it one laptop: boot, the shell, the kernel
benchmarks (`docs/laptop-results.md`), and the NVMe driver with the file service
on its disk (`docs/storage-bench-laptop.md`). USB has run there twice: Nacre took
over the laptop's controller, listed its devices, read 64 MiB of a stick without
an error, and the second time wrote its report to that stick
(`docs/design-usb.md` 10.6 and 10.7). The all-in-one kernel `full` has run there
twice: shell, kernel log and stick, and the second time with the NVMe drive on,
which it can only read (`docs/hardware.md`). The USB keyboard, the network cards and
signed boot have run only in QEMU, and nothing has run on a real AArch64 board.

Planned: the batched call queue, deadline-scheduled CPU reservations, protections
against speculation attacks, the remaining fixed limits, and WASI components.

Known gaps you should not rely on: no speculation-attack mitigations beyond a
Meltdown check and one for the CPU's random numbers, no address randomisation for the kernel, no IOMMU support on AMD or
AArch64 (so no confined DMA devices there), no measured boot.
`docs/review-2026-12-15.md` is an independent design review of an earlier state,
with the owner's decisions; `docs/` holds a design note for each part.

## Run in QEMU

    cargo arm    # AArch64, QEMU virt
    cargo x86    # x86-64, UEFI

Quit QEMU with Ctrl-A then X.

    MACHINE=raspi4b cargo arm    # AArch64, QEMU's Raspberry Pi 4B

## The shell

To type at the running system, start a kernel built with the shell, which runs
the console and the shell instead of the test programs (`docs/terminal.md`):

    cargo arm-shell    # AArch64 (also MACHINE=raspi4b cargo arm-shell)
    cargo x86-shell    # x86-64

At the `> ` prompt: `help`, `list`, `run demo` (reads a line and echoes it),
`run hog` (ignores Ctrl-C and will not give the terminal back), `end <n>`
(destroys its budget, and every page comes back),
`run crash` (faults, which the shell reports; not in `full`), `stats`, `log` (the kernel's own messages, a screenful at a time), `off` (finishes the files and says when the power may go). Ctrl-C goes to the running program; Ctrl-] takes the terminal back
from it, whatever it does. Quit QEMU with Ctrl-A
then X.

On x86-64 the kernel `full` (below) has the shell with a disk, a network and USB:
`cargo x86-full`, in place of the former `cargo x86-shell-files` and `cargo
x86-shell-net`. With `DISK=target/shell-disk.img cargo x86-full` there is a disk
under the shell (`docs/design-shell-files.md`): `files [folder]`, `show <file>`,
`write <file> <text>`, `remove <file>`, `folder <path>` and `rename <old> <new>`.

A program may also be a file (`docs/design-posix.md`, stage 1): `run /path
args` reads it from the pool and starts it with the console and a budget of its
own, and nothing else. When it ends, the shell says with what exit code.
`run --mem 8M /path` gives it that much memory instead of 2 MiB (the shell's
own budget, 16 MiB, is what it can be taken from). The file must be a static,
position independent program of ours, 4 MiB at most; `--mem` goes up to 16M, and
what it can really be is less. `nacre-fs put <image>
<path> <file>` puts one in a pool from the host; from a stick, `copy NAME:<file>` it first.
`run --read /script.lua /bin/lua /script.lua` hands that file over to be read (Lua needs no `--mem` for a small script);
a program can open no other. Lua is the first program in C
(`docs/design-posix.md`, "Stage 1 as built"; `posix/`).
A name with a blank goes in double quotes (`show "my notes"`). The disk file is made on the first run and
kept. `NET=1 DISK=target/shell-disk.img cargo x86-full` adds a network
(`docs/design-shell-net.md`): `network`, `lookup <name>`, `ping <host>` and
`fetch <url> <file>`, over HTTP or HTTPS. Over HTTPS redirects to HTTPS are followed. HTTPS needs the right date: `date` shows
it and `date set` corrects it.

To see the fault handler work, add `--features fault-test` to either command.
`--features stack-test` overflows the stack into its guard page; every core's kernel and exception stacks have one, and `--features ap-stack-test` overflows core 1's.
`--features memory-test` allocates all free memory; `--features pan-test` has the kernel read program memory directly, which must fault where the CPU has PAN (Arm) or SMAP (x86-64). `MEM=1G` changes the RAM; `CORES=1` changes the core count (default 4). The kernel has no limit of its own; the Arm scripts use GICv2, which reaches at most 8 cores.

For step-by-step instructions (a PC needs no serial port), see docs/hardware.md.

## One kernel with everything

The kernel feature `full` (x86-64 only, `docs/design-one-kernel.md`) has the
shell, the file service, the network service, a USB keyboard and USB sticks, on
the computer's ports or behind hubs. In QEMU, with a disk and a network:

    DISK=target/shell-disk.img NET=1 cargo x86-full

That machine has no USB controller. The test matrix boots `full` with one:
`scripts/test-matrix.py --only x86-full-stick` and `--only x86-usb-kbd`.

Beside the shell's commands above, `volumes` says which volumes there are and
what each is called, which tells one USB stick from another. A path that begins
with a name and `:` is on that volume: `files NAME:` lists a stick, `show
NAME:<file>` prints a file of it, and `copy NAME:<file> <file>` copies one into
Nacre's files (`<folder>/` as the second keeps its name). `alias photos NAME`
gives a volume a name of your own, `run NAME:<file>` starts a program from any
of them, and `default NAME` puts paths with no name there until the next start.
A
file of that name is replaced whole, and a copy that stops half way leaves the
old one. To run it on a PC, build it, and copy the kernel to
`EFI/BOOT/BOOTX64.EFI` on a FAT32 USB stick:

    cargo build --release -p kernel --features full --target x86_64-unknown-uefi
    # target/x86_64-unknown-uefi/release/kernel.efi

Then as under "Boot a PC from USB" below. The drivers need Intel VT-d, turned on
in the firmware. Claiming a USB controller that shares its device with other
functions switches those off for that boot. A USB keyboard types only if its
port is named, as `usb-keyboard=2` (or `2.1`, behind a hub) in
`EFI/BOOT/NACRE.CFG`; the boot log gives each device's port. `usb=off` there
leaves USB alone.

The network can be a USB adapter (CDC-ECM or CDC-NCM) instead of a card: name
its port as `usb-net=3` in the same file. The card is then not used.

Limits:

- On real hardware it has run only on one laptop: shell, kernel log, stick and
  reading the NVMe drive. Real hubs, USB keyboards, network cards and USB network
  adapters are untested; NCM adapters have been tried in host tests only.
- Files need a virtio disk or, where there is none, an NVMe drive that already
  holds a Nacre pool. `full` can only read an NVMe drive: its driver has no Write
  command. A build that writes one (`full-nvme-write`) has the drive's serial
  number and one partition's place fixed into it. It has written files on one laptop.
- The network needs a virtio card, an Intel I210 or 82576, or a USB adapter.
- A stick is only read, and only from the shell. One stick at a time, with one
  FAT32 volume that is not an EFI system partition.
- `copy` needs files that may be written, so on a PC only the build that writes its drive has it. It takes files up to 64 MiB,
  and one at a time: no folder is copied.
- A stick's long names are shown and can be typed. The screen shows ASCII only:
  another character shows as `\u{e9}`, which can be typed as it is shown. The
  short name is shown beside such a name, and where typing the long one might
  not do, unless the short one is an earlier file's too or holds bytes that are
  not ASCII, which cannot be typed: the listing says which. Case is ignored for
  ASCII letters only. A name too long for a command line is copied by its short
  name. Nacre's own names keep their rules. A name with a space goes in double quotes:
  `copy "NAME:Meeting notes.txt" notes`. `write` takes them too.
- The first xHCI controller that may be handed out is the only one used.
- Two programs run at once.

## Boot a PC from USB

1. `cargo x86` (builds and fills `target/usb/`).
2. Copy the `EFI` folder from `target/usb/` to the top of a FAT32 USB stick.
3. Save your BitLocker recovery key, turn Secure Boot off, and pick the stick
   from the boot menu.

The x86-64 build leaves the firmware's boot services and draws its own text. Hold the power button to shut down.

## Raspberry Pi

The AArch64 kernel is a position-independent Arm64 Linux Image: it starts with
the Image header, relocates itself to wherever the loader put it, and takes
everything else from the device tree in x0 (Linux's arm64 boot protocol). That
is how `cargo arm` runs it on both machines; `scripts/make-image.py` flattens
the ELF into `target/.../kernel.img`.

QEMU's `raspi4b` gives a kernel only legacy ATAGS, so `MACHINE=raspi4b` builds
a device tree from `scripts/raspi4b.dts` (needs `dtc`; Homebrew has it) and
passes it with `-dtb`. The machine has 2 GiB, starts the kernel at EL2, parks
cores 1 to 3 in a spin table and has a GIC-400, a PL011 at 0xfe201000 and the
generic timer. The kernel finds all of that in the tree: RAM from `/memory`
(any number of ranges, less what the tree and the kernel reserve), the console
from `/chosen/stdout-path` (an alias or a path, through `/soc`'s `ranges`), the
GIC from its `compatible` and `reg`, and how to start each core from its
`enable-method` (`psci` with `hvc` or `smc`, or `spin-table` with its
`cpu-release-addr`). A core that starts at EL2 drops to EL1.

On a real Raspberry Pi 4 the pieces are the same, but this is not tested there:
copy `kernel.img` to the SD card's boot partition as `kernel8.img` (or name it
with `kernel=`), with `arm_64bit=1` in `config.txt`. The firmware loads it at
0x80000 and passes its own device tree. What is likely still missing: the
firmware's device tree may name the mini UART (`uart1`, 16550-like) as
`serial0` unless `enable_uart` and the `miniuart-bt` or `disable-bt` overlay
make the PL011 the console, and only the PL011 is driven; the timer frequency
comes from `cntfrq_el0`, which the firmware's stub must have set.

A Raspberry Pi 5 differs in ways that are not done: the BCM2712 has a GIC-400
at different addresses (found from the tree, so that part should follow), the
only UART on the 40-pin header is on the RP1 south bridge behind PCIe, which
needs the PCIe controller set up first (the boot console only reaches the
first 4 GiB), cores are numbered by affinity level 1 rather than 0 (the kernel
numbers cores by affinity level 0), and it starts cores with PSCI through
`smc`, which the kernel handles.

## Layout

    core/src/              `nacre-core`: the portable logic, which builds for the
                           host too (see Host tests)
      arch.rs              the trait that is the boundary with a machine
      cap.rs               capability tables and rights
      object.rs            endpoints, notifications, reply objects, memory, budgets
      ipc.rs               who waits on which endpoint, notification or reply
                           object, in what order, and which wake-ups are still
                           wanted
      timer.rs             the per-core deadline queues
      frames.rs            free memory allocator; the trees that list a memory object's pages
      mm.rs                page table building
      space.rs             a program's address space
      elf.rs               loads the root task
      scheduler.rs         processes, system calls, wake-ups, budget charging,
                           behind the `Host` trait; the IPC calls take the
                           locks of the objects they name, not a global one
      scheduler/faults.rs  fault handlers (docs/faults.md)
      scheduler/teardown.rs  budget teardown (docs/teardown.md)
      scheduler/revoke.rs  `REVOKE`, a leaf at a time (docs/revocation.md)
      tree.rs              the derivation tree, linked
      queue.rs             per-core run queues, and the idle mask
      shootdown.rs         the protocol that makes unmapped pages unreachable
      sync.rs              the spin lock, the order its ranked locks are taken in
                           (checked on the host), and loom's atomics under
                           `--cfg loom`
      world.rs             the world lock: exclusive, which is what was the global
                           lock, or shared (docs/locking.md 4)
      slots.rs             fixed pools claimed with atomic bitmaps
      fake.rs              a simulated machine for tests
    kernel/src/kmain.rs    boot, and starting the root task
    kernel/src/fault.rs    fault handling
    kernel/src/process.rs  the per-core run loop and the scheduler's `Host`
                           (queues, timer slice, idle sleep, console)
    kernel/src/machine.rs  the real machine, as `nacre-core` sees it
    kernel/src/{mm,frames,space}.rs  `nacre-core`'s types fixed to this machine
    abi/                   the system-call interface (numbers, status codes,
                           rights, message encoding), shared by the kernel and
                           the programs
    ring/                  the shared-memory ring protocol (descriptors, buffer
                           pools, doorbell suppression); builds on the host
                           (package `nacre-ring`; its loom models are in
                           `ringloom/`)
    rt/                    what a program needs to run: system calls, start-up,
                           heap, entropy, time and the network client (package
                           `nacre-rt`; `user` re-exports it, and the `tls`
                           program is built on it alone)
    tlswire/, klog/        the messages between the shell and the `tls` program, and
                           the kernel's log as programs read it
    sha256/                SHA-256, for the address-space draw and the disk report
    tls/                   the TLS client: `nacre-tls`, its cryptography provider and
                           the program (docs/design-tls.md); a workspace of its
                           own with a pinned compiler. `tls-host/` has its tests
                           and test server
    third_party/           the outside packages it is built from (docs/third-party.md)
    console/               the console protocol, line discipline, UART drivers
                           and the shell's core; builds on the host
    fdt/                   the device tree parser the kernel and the root task
                           share
    net/                   the network stack's packet formats (docs/design-network.md,
                           stage N1): Ethernet, ARP, IPv4, ICMP echo, UDP and the
                           Internet checksum; no `unsafe`; builds on the host
    pci/                   PCI Express enumeration (docs/iommu.md)
    iommu/                 Intel VT-d and the rule for which device may be handed
                           out (docs/iommu.md section 11)
    blk/, nvme/            the logic of the virtio disk and NVMe drivers
                           (docs/virtio-blk.md, docs/design-nvme.md)
    gpt/, store/, fat/     partition tables, a range of the disk for each
                           partition, and FAT32 (docs/gpt.md, docs/storage.md,
                           docs/fat.md)
    supervise/             when a failed service is restarted
                           (docs/design-restart.md)
    report/                saving a report to a USB stick (docs/design-usb.md)
    font/                  the bitmap font
    fs/                    Pearl, the file system's core (docs/filesystem.md, stage
                           F1): no I/O of its own, no `unsafe`, driven through
                           a block-device trait; builds on the host, where its
                           tests cut the power at every write; `nacre-fs` is
                           the host tool (mkfs, check, scrub, export)
    files/                 the file service's protocol and engine
                           (docs/filesystem-service.md, stage F3): sessions,
                           handles and requests over `fs`; no `unsafe`, no
                           system calls, so all of it runs on the host. The
                           program around it is user/src/bin/files.rs
    virtio/                `nacre-virtio`: what every virtio PCI driver shares, the
                           common-configuration sequence for any number of
                           queues, the checks every device type must pass and the
                           split virtqueue layout (docs/design-network.md, stage
                           N0); no `unsafe`, so all of it runs on the host.
                           `nacre-blk` builds on it
    igb/                   `nacre-igb`: the logic of the driver for Intel's I210
                           and 82576 (docs/design-laptop-network.md, stage L2):
                           registers, descriptor rings and the checks on what
                           the device writes; no `unsafe`, so all of it runs on
                           the host. The program is user/src/bin/igb.rs, in a kernel
                           built with the feature igb or full
    usb/                   `nacre-usb`: what of USB is pure code
                           (docs/design-usb.md, stage U1): descriptors, control
                           requests, the filter of a class driver's requests and
                           the rule for what is bound; no `unsafe`; builds on the
                           host. Used by user/src/bin/{xhci,usbdisk,usbkbd}.rs
    xhci/                  `nacre-xhci`: the logic of the driver for xHCI USB
                           controllers (docs/design-usb.md, stage U2): the
                           hand-off from the firmware, reset, the command and
                           event rings, the root ports and hubs; no `unsafe`, so
                           all of it runs on the host. The program is
                           user/src/bin/xhci.rs, in a kernel built with the
                           feature usb or full
    usbstor/               `nacre-usbstor`: USB mass storage (docs/design-usb.md,
                           stage U5): the bulk-only transport and the SCSI
                           commands a stick needs, over a trait for the pipe;
                           writing only with the feature `write`; no `unsafe`,
                           so all of it runs on the host. The program is
                           user/src/bin/usbdisk.rs
    stick/                 `nacre-stick`: the calls on a stick
                           (docs/design-one-kernel.md 3.2): their encoding, what
                           the reader of a stick answers and the shell's checks;
                           it cannot write; no `unsafe`, so all of it runs on the
                           host. The program is user/src/bin/usbread.rs, in a
                           kernel built with the feature full
    usbnic/                `nacre-usbnic`: USB network adapters (docs/design-usb.md,
                           stage U10): CDC-ECM and NCM framing, their
                           notifications and an adapter's start and recovery;
                           no `unsafe`, so all of it runs on the host. The
                           program is user/src/bin/usbnet.rs, in a kernel built
                           with the feature full
    loader/                the user-space program loader (docs/domains.md):
                           parses an image, plans the child, performs the plan
    fuzz/                  cargo-fuzz targets (both ELF loaders, hostile ring
                           peer, system calls)
    user/                  the programs and the rest of their library (the ring
                           link, services; the runtime is in `rt/`), built for both targets; `fuzzer`
                           attacks the system calls
    kernel/src/arch/       everything CPU- or boot-specific
    scripts/               run scripts, the test matrix, make-image.py (ELF to
                           Arm64 Image), raspi4b.dts (device tree for QEMU's Pi)

## Timing and idle

Nothing ticks on a clock. The kernel's clock, `CLOCK` for programs, is the
generic timer's virtual counter on Arm and the time stamp counter on x86-64, in
nanoseconds. Before a program runs, its core arms a one-shot timer (the
generic timer on Arm; on x86-64 the APIC timer in TSC-deadline mode, or
one-shot if the CPU lacks it, both calibrated against the legacy PIT at boot)
for the next thing that must happen on it: the first deadline of a thread
that blocked on that core, the end of the running thread's CPU budget or
period, the time a thread out of budget is due back (`docs/realtime.md` 7a),
or the end of a 10 ms slice, which counts only while another thread is
queued on the core. A thread alone on its core, with no budget, runs with no
timer set. The slice is not restarted by system calls, and is dropped when
the core goes idle. A core runs only its own queue: none takes work from
another. A core with nothing to run
announces itself in an idle mask, looks once more, then sleeps (`wfi`, or
`sti; hlt`), with its timer set for its first deadline, if it has one, so that
a deadline wakes it. Work pushed onto a queue, and the last busy core
finishing, kick a sleeping core with the same IPI the TLB shootdown uses. The
final report lists each core's wake-ups and timer interrupts.

## Memory layout

On both architectures the kernel runs in the upper half, at `DIRECT`
(0xffff_8000_0000_0000) plus each physical address: its own image, the kernel
pool (a sixteenth of RAM, 4 to 256 MiB, or a 128th of it beyond 32 GiB, for page
tables and kernel objects), the frame allocator's bitmaps, and
the devices it uses. It maps no other RAM: a program's pages are reached one at
a time through a per-core window (`docs/no-direct-map.md`). A program's tables hold only its own memory in the lower
half; on x86-64 they also share the kernel's upper-half entries. The kernel
keeps a program's tables active while it handles that program's system calls.
Cached translations are tagged per program (ASIDs; PCIDs where the CPU has
them), so switching programs does not flush them. PAN (Arm) and SMEP and SMAP
(x86-64) stop the kernel from running or touching program memory directly,
where the CPU has them; the boot line `page tables on:` says which are on.

All of the machine's RAM is used, as the UEFI memory map (x86-64) or the device
tree (AArch64) lists it. The allocator's bitmap is taken from RAM at boot, a bit
a frame (1 MiB for 32 GiB), over up to 32 ranges, so holes in the address space
cost nothing. No lock guards it; levels of free-frame counts above it keep the
search for a frame short whatever the size. The only limit on RAM is what a page table entry can name (48 bits on
AArch64, 52 on x86-64), and the kernel pool and bitmaps must lie below 127.5 TiB,
where the kernel can map them.

Programs may use floating point and SIMD; the kernel, itself built soft-float,
saves their registers whenever they stop running (XSAVE, or FXSAVE, on x86-64).
AArch64 programs are built for the hard-float target. x86-64 programs are still
built soft-float and use SIMD only through inline assembly such as
`user::simd`. On x86-64 programs call the kernel with SYSCALL, returning by
SYSRET where the return address allows and IRET otherwise.

A system call takes eight argument words and returns eight, the status first
(`docs/ipc.md` section 4.3). On AArch64 the number is in x8 and the words go in
and out in x0 to x7. On x86-64 the number is in rax, the arguments in rdi, rsi,
rdx, r10, r8, r9, r12 and r13, and the results in rax, rdi, rsi, rdx, r10, r8,
r9 and r12; SYSCALL takes rcx and r11 for the return address and flags.

Programs talk through endpoints (`docs/ipc.md` sections 4.3 to 4.5). A message
is a label, up to four capabilities and four data words. `CALL` (14) sends and
waits for the answer; `SEND` (15) waits only for a server to take it;
`RECEIVE` (16) takes a message with a reply object of the server's own;
`REPLY` (17) answers the caller bound to a reply object; `REPLY_RECEIVE` (18)
answers and receives again in one call. Reply objects are made with `CREATE`
(kind 2), paid for like any object, and can only be moved. Every blocking call
takes a deadline: absolute nanoseconds on `CLOCK`, 0 for "do not wait",
`u64::MAX` for none. The old one-word `SEND` and `RECEIVE` (2 and 3) are
retired. The `echo` and `client` programs are the example: three clients call
the server a thousand times each, on several cores, and check every answer and
the badge the server saw.

A domain may have several threads (`docs/threads.md`). `THREAD_CREATE` (20)
makes a stopped thread, paid for like an endpoint, and gives a capability with
the `CONTROL` right; `THREAD_START` (21) starts it at an entry, with a stack
and an argument, on the caller's core; `THREAD_EXIT` (22) ends the calling
thread (the program ends with its last started thread), and `THREAD_STOP` (23)
ends another and returns when it has stopped, even if it ran on another core.
`EXIT` still ends the whole program, and a fault in any thread does too, unless
it has a fault handler. The
`threads` program is the example: four threads of one program each call the
echo server (the fourth client) and add to a shared counter, then it stops a
spinning thread and exits with another still running.

A program may make other domains (`docs/domains.md`). `DOMAIN_CREATE` (24)
makes an empty one, paid from a budget; `DOMAIN_GIVE` (25) derives a capability
into its table; `MAP_INTO` (26) maps memory into its space, read-only,
read-write or read-execute; `THREAD_CREATE` takes it as its second argument
(`NO_SLOT` for the caller's own); `DOMAIN_END` (27) ends it; and `DOMAIN_INFO`
(28) says whether it runs and how it ended. Every call that makes a capability
takes the slot to put it in from the caller (ABI 2.0, `abi/CHANGELOG.md`): the
kernel never picks one, and the `user` library keeps the free list. `VERSION`
reports the interface's version and a bit for each feature.

Threads may have fixed priorities (`docs/realtime.md`). A scheduling context
(`CREATE`), set with a priority and a core by `CONTEXT_SET` (36) and bound to a
thread by `CONTEXT_BIND` (37), makes that thread run ahead of everything lower
on that core, as soon as it is woken. `DOMAIN_CEILING` (38) sets the highest
priority a domain may use; a new domain has none. Threads with no context are
best-effort, as before. The `threads` program shows it.

A program's maker may take its faults (`docs/faults.md`). `FAULT_HANDLER` (34)
names an endpoint for a thread or for every thread of a domain; a thread that
faults stops and its handler receives a message only the kernel can make,
with the kind, address and instruction pointer. The reply resumes it (mapping
the missing page first, say), ends the thread or ends its domain. With no
handler the fault ends the whole domain. `root` shows this with `lazy`, and the
shell is the handler of what it runs (`run crash`).

The kernel starts one program, the root task (`user/src/bin/root.rs`), with the
other programs' images as read-only memory objects and a budget of all free
memory. It starts them with `user::spawn::spawn`, which parses the image (the
`loader` crate) and builds the child with the calls above, and wires their
endpoints (docs/domains.md section 10). Before that it lends a child, `lodger`,
an endpoint, takes it back with `REVOKE` and ends it. `REVOKE`
(`docs/revocation.md`) takes back everything derived from a capability, in steps
the caller can be preempted between.

There is no one lock on the IPC path. `SEND`, `CALL`, `RECEIVE`, `REPLY`,
`REPLY_RECEIVE`, `SIGNAL` and `WAIT` take the caller's capability table and the
lock of each endpoint, reply object or notification they name, so calls on
different objects from different cores do not wait for each other. Anything that
moves capabilities, and every other system call, takes the global lock and
every table (`docs/ipc.md` section 4.13). A call that blocks its process leaves
it with the object it waits on, so its core first switches away from the
process's page tables and then `park`s it: a wake-up that came meanwhile is
handed back to that core.

When a `CALL` finds its server waiting on the same core, or a `REPLY_RECEIVE`
finds its caller waiting on the same core, and the message carries no
capabilities and the call has no deadline, the core hands the CPU straight to
the partner (`docs/ipc.md` section 4.11): no run queue, timer queue or global
lock is touched, and the partner's page tables replace the caller's before the
caller is parked. Anything else takes the general path, with the same result.
The log line a program leaves at exit says how many of its calls were handed
over (`client exited, ..., 1001 direct switches`), and `arm-hvf-1` and the other
single-core matrix entries check that most were.

The boot line `meltdown:` says why the CPU is taken to be unaffected by
Meltdown (CSV3, or a core on Linux's safe list, on Arm; AMD, Hygon, RDCL_NO
or a design that does not speculate on x86-64). Programs share the kernel's
tables and there is no page-table isolation, so on any other CPU the kernel
panics at boot. The lists and their sources are with `meltdown()` in
`kernel/src/arch`.

## Budgets

Every program the root task starts gets a budget in capability slot 31, of 1024
pages unless it needs more or less (the root task's holds all free memory). Its page
tables, code, stack and every memory object it allocates are charged to it and
refunded when freed; `split` carves out a smaller budget to hand on. Running
out returns an error. Page tables, kernel objects and page lists are paid for
from the same pages; the kernel takes their frames from a small floor and then
from sandbox memory (`docs/limits.md` 3).

`DESTROY` (35, `docs/teardown.md`) destroys a budget, the budgets split from
it and everything they paid for: domains, threads, objects, memory wherever it
is mapped, and devices. Capabilities to what went answer `GONE`. It needs the
`DESTROY` right, which the one who split the budget has and a child given only
`SPEND` does not. The shell's `end` uses it, and `root` shows it on
`stubborn`, a child that will not exit.

## Host tests

The portable logic lives in `core/` (`nacre-core`) and runs on the host, with
no QEMU. What differs between machines is the `Arch` trait (page table entry
bits, the kernel pool and the window, the frame allocator, instruction cache sync); the kernel
implements it in `kernel/src/machine.rs`, and the tests with `fake.rs`, whose
physical memory is a heap buffer. The scheduler asks the kernel for what it
cannot do itself (queueing a runnable process, console output, shootdowns, a
program's saved registers) through `scheduler::Host`; `Fake` implements that
too and records what it was asked, so the system-call tests drive a
`Scheduler` directly with fake processes.

    cargo host-test                                  # unit and property tests of the portable crates
    NACRE_FS_CRASH=full cargo test -p nacre-fs --test crash
                                                     # the file system's power-cut tests
                                                     # without their bounds: tens of minutes
    cargo +nightly fuzz run fs                       # damaged file system images
    cargo +nightly fuzz run files                    # the file service: clients, faults, restarts
    PROPTEST_CASES=5000 cargo host-test              # more random cases
    RUSTFLAGS="--cfg loom" cargo test -p nacre-core --release --target-dir target/loom loom
                                                     # model-check the lock, queues, shootdown,
                                                     # and the scheduler's IPC calls on two cores
    cargo +nightly fuzz run elf                      # needs cargo-fuzz and nightly
    cargo ring-test                                  # the ring library: unit, property tests
    RUSTFLAGS="--cfg loom" cargo test -p nacre-ring-loom --release --target-dir target/loom
                                                     # model-check doorbell suppression
    cargo +nightly fuzz run ring                     # a hostile ring peer
    cargo +nightly fuzz run syscall                  # random system calls from fake processes
    cargo +nightly fuzz run usbstor_answers          # a hostile USB stick
    scripts/miri.sh                                  # ring and nacre-core under Miri, on a
                                                     # build box; CI runs it nightly

The kernel itself still only runs under QEMU (`cargo arm`, `cargo x86`).

## Test matrix

`scripts/test-matrix.py` boots the kernel on a range of simulated machines and
checks the output: x86 from a GPT USB stick image through UEFI (1 to 64 cores,
two sockets, the older `pc` chipset, `-cpu max`, 128 MiB, 6 GiB and 16 GiB of
RAM), and Arm `virt`
(1 to 72 cores, GICv2 and GICv3, Cortex-A53, `-cpu max`, 2 and 16 GiB, and on the
Mac's own cores through Apple's hypervisor). `--repeat N` boots each N times.
The Raspberry Pi 4B (QEMU `raspi4b`, from a device tree in `scripts/`) is run too. Logs go to `target/matrix/`. It runs on
Linux, and on macOS with `NACRE_MAC_BOOTS=allowed` set (the stick image is written by the script itself, in Python; the
Linux runs use TCG and need `qemu-system-x86`, `qemu-system-arm`, `dtc` and the
edk2 firmware, `ovmf` on Debian); the `hvf` machines run only on a Mac. CI runs
it on Linux once a day with `--ci`. See CONTRIBUTING.md.

Three machines of 8 cores also boot a kernel built with `--features scale`,
which runs only `scale`: operations a second on 1, 2, 4 and 8 cores
(docs/locking.md section 10).

Each machine is booted a second time with the kernel built with the shell, and
typed at through its serial port: `help`, `run demo`, Ctrl-C against a program
that keeps the console, `end`, `stats`, and running until there is no room.
Some x86 machines are typed at through QEMU's PS/2 keyboard, one of them with no
serial port, whose screen is read back.

## Licence

Apache License 2.0; see `LICENSE`.
