# Nacre: architecture and design goals

Status: draft, rewritten 2026-12-15 for the owner's decisions of that day (docs/review-2026-12-15.md section 12a). A prototype kernel in this repository boots x86-64 UEFI PCs and AArch64 (QEMU `virt`, Raspberry Pi 4 under QEMU), with capabilities, budgets, threads, domains started from user space by a root task (docs/domains.md), fault handlers, teardown, revocation, fixed priorities and counters. "Nacre" is a working name.

How to read this document:

- The design sections are **proposals** unless they say "built" or "decided". "Built" means the code in this repository does it.
- Statements about other systems and about hardware are what I believe to be established. Where I have not verified one, it is marked **(unverified)**.
- Every number in section 15 is a **target**, not a result.
- Section numbers are fixed: other notes and the source refer to them.

## 1. What this is

A general-purpose operating system for real machines, written in Rust: a small capability kernel, with drivers, file systems, network stacks and everything else as ordinary programs. Each program runs in a domain and holds only the capabilities it was given. Decided (owner, 2026-12-15): this is the aim. Hosting sandboxes inside a virtual machine, the earlier aim, still works and is no longer what the design is measured against.

The idea in one paragraph: the kernel multiplexes memory, CPU time, interrupts and device registers, moves short messages, and enforces capabilities. It contains no driver beyond what it needs to run itself (timer, interrupt controller, console, IOMMU), no file system and no network stack. Bulk data moves through shared-memory rings without the kernel reading it.

## 2. Goals, non-goals and conflict rules

Goals, in priority order:

1. **Isolation and least authority.** A domain can affect only what its capabilities name. No ambient authority: no users, no root, no global namespace.
2. **A trusted base one person can understand.** No line target (the 15,000-line target is dropped, owner 2026-12-15). The measures are: drivers and protocols stay out of the kernel, `unsafe` stays within section 14's list and under 10% of kernel lines, and every kernel path is bounded or preemptible.
3. **Predictable performance.** Low tail latency, CPU-time guarantees for admitted threads (docs/realtime.md), and near-linear scaling across cores matter more than peak single-thread throughput.
4. **Runs on real machines.** x86-64 UEFI PCs and AArch64 boards first; device support grows by user-space drivers.
5. **A usable way to get software:** native Rust programs against the `user` library, and WASI components.

Non-goals:

- POSIX, the Linux ABI, `fork`, signals in the kernel. A POSIX library in user space, which changes nothing in how the kernel protects programs, is planned (docs/design-posix.md; owner, 2026-12-29).
- 32-bit CPUs, CPUs older than the baseline in section 4, and CPUs the speculation policy refuses (docs/speculation.md).
- Kernel drivers for devices, including a kernel virtio transport (section 10).
- Swap, overcommit, and demand paging by the kernel.
- Full formal verification of the kernel.
- Defending against the machine's firmware, or an attacker who can open the case (section 3).
- Confidential computing (Arm CCA, SEV-SNP, TDX): when run in a VM, the host is trusted.

Not yet, but no longer non-goals: graphics beyond the firmware framebuffer, USB, audio, Wi-Fi, power management, hot-plug. Each waits for the driver model (section 10) and a need.

When goals conflict:

1. Isolation between domains is never traded for speed. There is no "trusted fast path" flag.
2. Speculation barriers between domains are a policy, docs/speculation.md, and **not yet code**: today the kernel has the Meltdown refusal (section 4) and no other mitigation. The policy's rule is that barriers apply between trust groups and are skipped inside one; a trust group is a domain attribute set by the domain's creator and by nobody else.
3. Bounds checks and integer-overflow checks stay on in kernel release builds.
4. `unsafe` for speed is allowed only inside the modules listed in section 14, and only with a benchmark showing the gain.
5. When two designs are within about 10% on the target benchmarks, the one with less privileged code wins.

## 3. Threat model

The attacker in every column controls all code in one or more domains: native code that issues arbitrary system calls, writes arbitrary bytes into any shared ring, and measures time. The other columns add what a real machine adds.

| | Programs | Firmware | DMA devices | Boot | Physical access | Side channels |
|---|---|---|---|---|---|---|
| **Attacker has** | Any domain's code; all network traffic | Nothing: firmware is trusted | A hostile or buggy device, or a driver that programs its device to write anywhere | A changed kernel image or boot medium | Keyboard and ports while running; the case, in the last row | A domain that measures time, caches and predictors, on the same core, a sibling thread or another core |
| **Trusted** | Kernel, root task, the Rust compiler and core libraries; each driver and server only for what it holds | UEFI, SMM, ACPI tables, Arm EL3/EL2 firmware, the device tree, CPU microcode | The IOMMU and the tables the firmware describes it with | The firmware's boot path; whoever holds the signing key | The owner of the machine | The CPU doing what its vendor documents |
| **Must hold** | No domain reads or writes another's memory, capabilities or data, or uses more memory, CPU time or kernel objects than its budget, or reaches a device, network destination or storage object without a capability | A firmware call cannot be made by a program; firmware memory is never handed out | A device reaches only memory its driver holds, and interrupts only as granted; none is handed out without an IOMMU unless named at boot (docs/iommu.md) | The machine runs the image the owner installed, or refuses | A plugged-in device is a DMA or program attacker, no more | Between trust groups, the classes in docs/speculation.md are closed or the CPU is refused |
| **Not promised** | Availability of a service to its own clients | Anything, if firmware or SMM is hostile or buggy; it can read and write all memory | Devices named trusted at boot: their drivers are in the trusted base | Secrecy of data at rest: no disk encryption designed | Cold-boot, bus probing, JTAG, replaced firmware, Rowhammer by design of the DRAM | Cache and timing channels between cores; covert channels between colluding domains |
| **Built today** | Capabilities, budgets, teardown. Domains, threads and DMA spaces are counted per budget, so a program started with a budget uses only its own share of those tables (`LIMITS`, docs/design-program-limits.md; the default share is applied in kernels with the shell). Gaps: the other fixed global pools any budget holder can exhaust (docs/limits.md; endpoints, notifications and replies are bounded by the places and the share, not counted; the 32-place table, docs/design-cap-table.md); CPU time not budgeted (docs/realtime.md) | Boot services are left; nothing checks firmware | Intel VT-d on x86-64, stage 1 (docs/iommu.md 12): a PCI function on the root bus is handed out confined to windows its holder maps, marked WEAKER without interrupt remapping, or TRUSTED if named at boot on a machine with no IOMMU. Not built: units with firmware-reserved regions, devices behind bridges, AMD-Vi, SMMUv3; run only under QEMU | **Nothing.** The image is unsigned, Secure Boot must be off (docs/hardware.md), nothing is measured, the root task's program table is code | Nothing | The Meltdown refusal only (section 4) |

When run in a VM, the hypervisor and host stand where firmware does: trusted, and able to read everything.

## 4. Target hardware

Built for two architectures, kept apart from the rest in `kernel/src/arch`:

- **x86-64, UEFI.** Boots PCs and laptops (one tried, docs/hardware.md) and QEMU, and draws text into the firmware's framebuffer. Uses PCIDs, SMEP, SMAP, XSAVE and the TSC-deadline timer where present.
- **AArch64, Armv8.0-A and later, 4 KiB granule.** Boots as an Arm64 Linux Image with a device tree: QEMU `virt` and QEMU's Raspberry Pi 4. Never run on a real Pi. GICv2 or GICv3, generic timer, PSCI or spin-table; ASIDs; PAN where present.

RISC-V is not planned: fast hardware is scarce, so performance claims would rest on emulation.

Built (docs/entropy-and-time.md): a random number generator seeded from RDSEED/RDRAND, FEAT_RNG, the UEFI generator and the device tree's seeds, which says so and refuses when a machine has none of them; and wall-clock time from the firmware, the CMOS clock or a PL031, read once at boot. Nothing in the kernel uses the random numbers yet.

Planned and not built: 2 MiB and 1 GiB mappings (4 KiB only today); pointer authentication and BTI in the kernel, for which the Rust option is still unstable (docs/review-2026-12-15.md source 2); MTE as a debugging aid only.

Hardware side channels are the subject of docs/speculation.md. What is built is one rule for the machine, the Meltdown check here, and one for the random number generator (SRBDS, section 4.4 there):

- **Meltdown: refuse the CPU.** The kernel has no page-table isolation and will not carry a second page-table scheme. At boot, on every core, it accepts a CPU that reports it is unaffected (CSV3 on Arm; RDCL_NO, or AMD or Hygon, on x86-64) or is on a short list of known-unaffected cores, and panics otherwise.

That check says nothing about later attacks on the same CPUs; the policy lists them and what the kernel must detect before it may run mutually distrusting domains.

## 5. Kernel structure

Alternatives considered:

| Option | Example | For | Against |
|---|---|---|---|
| Monolithic, Linux-compatible | Linux | Software exists | The debt this project is meant to avoid |
| Framekernel: everything in one address space, `unsafe` confined to a small core | Asterinas | Fast calls; small unsafe base | A logic bug or speculative leak in any service sees all memory; one panic stops everything |
| Classic microkernel with shared servers | seL4, Zircon, Redox | Small kernel; fault isolation | IPC on every I/O; shared servers are joint attack surface |
| Language-only isolation, one address space | Singularity, Theseus | No switch cost | Spectre broke language-level confidentiality for untrusted code |
| Multikernel | Barrelfish | Scales by construction | Replicated-state protocols are a lot of machinery for one person |
| **Small kernel plus library OS per sandbox** | Exokernel, Arrakis, Demikernel | No IPC on the data path; a protocol bug stays in its sandbox | Sharing (ports, files) needs explicit, trusted multiplexers |

**Choice: a small capability kernel, with a library OS in each program where a resource can be divided below the protocol.** Moving the TCP stack into the program removes both the IPC and the shared attack surface. This was chosen for the sandbox host; for a general OS it still holds where a device can be split (network queues, disk extents) and gives way to a shared server where it cannot (a file system several programs write, a window system).

What I take from the others: per-core kernel state from Barrelfish, a strictly bounded `unsafe` core from the framekernel idea, capabilities and budgeted scheduling from seL4, process construction in user space from Zircon.

Kernel rules:

- One kernel stack per core, interrupts off in the kernel, every system call bounded and non-blocking. Long operations (revoking a large subtree) are restartable.
- Per-core data by default. Shared kernel state is limited to the frame allocator's refill path and cross-core capability operations. As built this rule is not met: one world lock, shared or exclusive, guards most state (docs/locking.md). Decided (owner, 2026-12-15): locking pauses after stage 3 until release kernels are measured on a many-core machine and domain ownership is written up as the alternative; the limits work (docs/limits.md L1, L2) comes first.
- No `async` in the kernel. Async Rust lives in the user-space runtime.
- No heap allocation that is not charged to a caller's budget, and none that can fail without returning an error.

### How this differs from Redox and others

| System | What it is | Main difference here |
|---|---|---|
| Redox | Rust microkernel, Unix-like, POSIX through its own libc, aimed at general-purpose use on real hardware | No POSIX, no Unix identity model, no global scheme namespace, protocols in the program where they can be |
| seL4 | Formally verified capability microkernel in C | Not verified; rings rather than synchronous IPC as the main path; the multicore kernel is designed in, where seL4's proof does not, I believe, cover multicore **(unverified)** |
| Hubris | Rust kernel for microcontrollers with a task set fixed at build time | Dynamic sandboxes, MMU, many cores |
| Fuchsia | Zircon (C++) plus a component framework and FIDL | Far smaller scope; Rust kernel; revocation built in (I believe Zircon handles cannot be revoked once transferred **(unverified)**) |
| Asterinas | Rust framekernel with the Linux ABI | Opposite bet on compatibility and on address-space separation |
| Theseus, Singularity | Language-based isolation | Hardware isolation for anything untrusted |

## 6. Capability model

- A **domain** is the unit of isolation: an address space, a capability table and a budget. "Sandbox" means a domain running untrusted code.
- A capability is an index into the domain's table. Each entry holds an object reference and a rights mask. Capabilities cannot be forged and are never looked up by name.
- Object types, kept few: memory object (of RAM or of device memory), address space, domain, thread, scheduling context, endpoint, reply object, notification, interrupt, I/O ports, budget, and the kernel's two services, the random number generator and the wall clock (docs/entropy-and-time.md).
- The first domain receives every capability at boot and hands them out according to its own table of programs (a signed manifest is planned, section 12). After that there is no privileged identity.

**Revocation.** Two mechanisms:

1. *Derivation tree.* Deriving a weaker capability records a child node. Revoking a node invalidates its whole subtree, including memory mappings made from it (with TLB shootdown). The cost is proportional to the subtree and is charged to the revoker. This is seL4's approach, simplified.
2. *Budget teardown.* Every kernel object is paid for by exactly one budget. Destroying a budget destroys everything it paid for. This is how a sandbox is killed, and it is the common case.

Decided (owner, 2026-12-13): both stay. Budget teardown is the rule for reclaiming: destroying a budget destroys everything it paid for, in resumable steps with TLB shootdown, and remaining capabilities to those objects return `GONE`; killing a domain means destroying its budget, which only the budget's holder may do. The derivation tree stays for revoking one grant without killing anyone (sessions, docs/ipc.md section 4.15), stored as a linked tree (parent, first child, next sibling) so revocation costs the size of the subtree, charged to the revoker and preemptible. As built: budget teardown is (ABI 1.5, docs/teardown.md): the caller does it in bounded steps, and a capability to a destroyed object is rewritten to a dead one, so object numbers can be reused. So is the linked tree (docs/revocation.md): `REVOKE` deletes a leaf at a time, in holds of the lock of at most 16 actions, and the caller can be preempted between them; a capability works until the walk reaches it. It still takes every capability table.

## 7. Memory

- Memory objects are capabilities, backed by 4 KiB frames; 2 MiB blocks are planned, not built. Mapping is eager, except in a region (ABI 4.0, `docs/pager.md`): a range of a domain's addresses with nothing mapped, which a user-level pager fills, on faults or before them. An object has any number of pages up to 509 GiB, listed by a tree of frames its budget pays for; it is made, mapped, unmapped and freed 512 pages a hold of the kernel's lock, the caller preemptible between (docs/limits.md 4.4 step 3, built; ABI 3.2).
- No overcommit, no swap. A page fault in a sandbox is an error reported to its supervisor, not a request to the kernel; a fault in a region goes to the region's pager first, as a message, under a deadline. Decided (owner, 2026-12-13): faults are delivered through a per-thread fault endpoint, set by whoever created the thread, as in seL4. The thread stops and the kernel sends the fault (kind, address, instruction pointer) to that endpoint; the supervisor may resume it, change it or destroy it. With no fault endpoint, on the thread or as its domain's default, the fault ends the whole domain (owner, 2026-12-14; docs/faults.md). Built as ABI 1.4: the handler answers to resume (optionally at a new address) or end; reading and writing the other registers is not built.
- No `fork`, so no copy-on-write in the general case. One exception is planned: copy-on-write cloning of a prepared sandbox image, to start warm sandboxes quickly.
- **The kernel does not map sandbox memory.** There is no direct map of all physical memory. Data moves through rings that the two endpoints share, so the kernel has no reason to read payloads. Frames are zeroed through a per-core temporary mapping. This limits what a speculative gadget in the kernel can reach. It is a proposal with real cost in page-table code, and may be relaxed if it proves too slow. **Decided (owner, 2026-12-13): a hard rule, and the full mapping is removed now**, before more code depends on it: the frame allocator, page tables and the console write call (`WRITE`, now `PRINT` since 6.0, which needs a print capability) relied on the full map, so they move to a fixed kernel pool and per-core temporary mappings. **Done (docs/no-direct-map.md, "As built")**: the kernel maps only its image, the kernel pool, the frame allocator's bitmaps (sized at boot for the machine's RAM, which all gets used), device registers and the per-core windows; sandbox frames are reached one page at a time through a window. (`WRITE` already copies through raw pointers rather than references, which it needs either way.)
- Kernel memory comes only from budgets, so a sandbox cannot exhaust it. A budget counts pages only: the kernel's frames come from a floor reserved at boot and then from sandbox memory, mapped for the kernel while it holds them (docs/limits.md 3, built). An address space's page tables are counted against the budget with no fixed limit, and a domain's end frees them in bounded steps (docs/limits.md 4.3, built). Memory of a large object that nothing names any more is *being freed*: still charged to its budget until each page is free, and freed in steps by the call that dropped it, by `DESTROY`, by a domain's end or by the budget's next `ALLOCATE` (docs/limits.md 4.4 step 3).

## 8. Scheduling

Decided (owner, 2026-12-15), replacing the seL4 MCS-style fixed-priority plan of 2026-12-13; the design is docs/realtime.md:

- CPU time is a capability: a **reservation**, "X microseconds every Y", bound to one thread and one core. Reservations are scheduled earliest deadline first, admitted by a utilisation test per core, and throttled when spent. A small **fixed-priority band** above them is for drivers. Threads with neither are best-effort and share what is left, at least 5% of each core.
- The caller's reservation is donated to the server on `CALL` (docs/ipc.md 4.6). Budgets and donation come before any shared server takes untrusted callers.
- One run queue per core. No automatic migration of admitted threads; moving one is a call, re-admitted on the new core.

As built (stage 5, docs/realtime.md 7c, ABI 5.0, approved 2026-12-30): every context has a budget; it is either a reservation, scheduled earliest deadline first, or in a driver band of 16 levels above them. Before that, fixed priorities with a domain ceiling, and preemption on wake (stage 1); budgets and periods on scheduling contexts (stage 3, docs/realtime.md 7a, ABI 3.4): a context with a budget runs at most that much in each period and is set aside until the next, overruns are counted and can signal a notification, and missed periods are counted. A context with a budget is admitted to its core by a utilisation test and refused if the core cannot promise it, and a domain has a share of CPU split off its parent's that its threads' budgets are charged to (stage 4, docs/realtime.md 7b, ABI 3.5). Donation (docs/realtime.md 9, stage 6a, ABI 5.1, approved 2026-12-30): a call through a donating endpoint lends the caller's scheduling context to the thread that receives it, until that thread answers; a server may then run at its caller's level above its own domain's ceiling. No service has a donating endpoint yet. The timer is set for the next event only (a budget's end, a period's end, a wait deadline, a replenishment, and the 10 ms slice only while something else is queued on the core), so a thread alone on its core runs with no timer. No core takes work from another's queue; a thread with no context is placed once, when it starts, on the next core in turn.

## 9. System calls and IPC

The floated idea was "shared-memory rings as the basic interface". I keep rings as the data path but not as the only interface, for three reasons:

- Capabilities cannot travel through shared memory; only the kernel can move them.
- A ring pins memory at both ends, which is wasteful for thousands of idle connections.
- An idle receiver still needs a wake-up, which is a kernel operation.

So there are two layers:

1. **System calls: synchronous and short.** Create and destroy objects, map memory, derive and revoke capabilities, signal and wait on notifications with a deadline, and call/reply IPC over endpoints with reply objects and badges, which is also how capabilities travel.
2. **Rings.** Bulk data goes through single-producer, single-consumer rings in shared memory, with notification doorbells that are suppressed while both sides are busy, so no system calls occur then.

The message layer is specified in [docs/ipc.md](docs/ipc.md), which replaces the earlier channel design (a pair of rings plus a kernel queue for capability transfer). Where this section and that document disagree, the document wins.

**The stable interface is the `user` library, not the call numbers** (owner, 2026-12-15): raw numbers and argument layouts may change with any kernel, and a kernel-provided page of entry stubs comes later. Also decided then: the caller chooses the slot a new capability lands in, and a batched submission and completion queue for kernel operations is designed now and built with the limits work; `CALL` and `REPLY_RECEIVE` stay synchronous. Both are built as ABI 2.0 except the queue (`docs/queue.md`, a proposal); the caller-chosen slots are in the `abi` crate and `abi/CHANGELOG.md`.

**Versioning.** Decided (owner, 2026-12-13), relaxed on 2026-12-15 as above: a `VERSION` system call returns a major and minor ABI version and a bitmap of optional features. The major version changes only when a call's meaning changes, and call numbers are never reused (as with the retired 2 and 3); the minor version grows when calls are added. Programs check once at start. Unknown calls return `INVALID`. The interface is defined once, in the `abi` crate, for the kernel and programs alike. Version 1.1 added the four thread calls (`THREAD_CREATE`, `THREAD_START`, `THREAD_EXIT`, `THREAD_STOP`, numbers 20 to 23), the `CONTROL` right and the `THREADS` feature bit (`docs/threads.md`). Version 1.2 added the five domain calls (numbers 24 to 28), the `EXECUTE` right, the `DOMAINS` feature bit and a domain argument to `THREAD_CREATE` (`docs/domains.md`); the last gives a meaning to a word that 1.1 ignored, as `docs/domains.md` section 3 has it, so a program that passed zero there must now pass `NO_SLOT`. Version 1.3 added the five device calls (numbers 29 to 33) and the `DEVICES` feature bit (`docs/devices.md`). Version 2.0 (owner, 2026-12-15) makes the `user` library, not the call numbers, the stable interface, and has the caller name the slot of every capability a call makes and the window a receive lands capabilities in, so the kernel never searches for a free slot (`docs/ipc.md` 4.4a, `abi/CHANGELOG.md`). Version 3.1 added the entropy and wall-clock calls (numbers 39 to 42), `NOT_READY` and the `ENTROPY` and `WALL_CLOCK` feature bits (`docs/entropy-and-time.md`). Version 3.6 added the unmap notice of `MAP`, the `RECOVER` call (number 56) and the `RECOVERY` feature bit, so that a service outlives a client whose memory it maps, outside the ring library, whose own accesses are not guarded yet (`docs/ipc.md` 4.15 and decisions 46 to 53; read by another in `docs/review-recover-3-6.md`). Versions 3.7 to 3.9 added where a virtio structure sits, ranges of blocks (`RANGE`) and message interrupts (`MESSAGE`). Version 4.0 added demand-paged regions (calls 61 to 64, the `REGIONS` feature bit) and made `RECOVER` report a failure cause (`docs/pager.md`, `abi/CHANGELOG.md`). Version 6.1 added `TIME_SET_FROM` (call 70), the bound, zone and standing of `TIME_READ`, and the `TIME_QUALITY` feature bit (`docs/design-time.md`).

**Typed messages.** Messages are fixed-layout Rust structs, validated on receipt with no parsing step. Interfaces carry a version hash checked at connection time. WASI interfaces, defined in WIT, are mapped onto these at the runtime boundary. I would not design a new schema language until two real services exist.

**Shared memory is hostile.** A peer can change bytes while they are being read. The ring library never forms a Rust reference into shared memory; it copies out with volatile reads, then validates the copy. This is one of the few `unsafe` modules and gets the heaviest testing.

**Spawn.** The parent creates an empty domain, maps code into it, installs capabilities and a budget, and starts a thread. The kernel contains no program loader. As built (docs/domains.md): the `user` library spawns this way, and the kernel's ELF loader is used only to start the root task, which starts the other programs.

## 10. Drivers, storage, networking

**Drivers.** Decided (owner, 2026-12-15): **user-space drivers only.** There is no kernel virtio transport; the earlier proposal for one is withdrawn. A driver is an ordinary program holding capabilities for its device's registers (device memory or I/O ports), its interrupt (a notification) and the memory the device may reach (docs/devices.md, built for devices that do no DMA).

A DMA-capable device is handed out only behind an IOMMU the kernel controls (VT-d, AMD-Vi, SMMUv3), which confines it to memory its driver holds. Where the hardware has no IOMMU, a device may be named **trusted DMA** at boot, off by default and reported; its driver is then in the trusted base. That covers a VM with no virtual IOMMU and boards that have none. docs/iommu.md is the design; its stage 1 (Intel VT-d, PCI functions and DMA spaces as capabilities) is built and tested with QEMU's test device, and no disk or network driver exists yet.

Order: an entropy source and wall-clock time as capabilities first (built, docs/entropy-and-time.md: the kernel has only the CPU's and the firmware's sources, and a driver for a hardware generator feeds it through a capability), then virtio-blk-pci and virtio-net-pci as ordinary PCI drivers, then real controllers (NVMe, a common Ethernet chip, xHCI for USB keyboards and storage).

**Networking.** Proposal, unchanged in shape:

- A network driver domain owns the device and its queues. It forwards frames to and from per-program rings by address, and enforces egress rules.
- A network capability states what a program may reach (addresses, ports, rate).
- TCP/IP: one `net` service first, on our own sans-I/O `nacre-net` crate (smoltcp only as a host-side test oracle); a library in each program behind an egress multiplexer is a later stage. Owner's decision, 2026-12-21; `docs/design-network.md`. (This replaces the earlier plan of smoltcp inside each program.)

**Storage.** Proposal:

- A block driver domain owns the disk and hands out extent capabilities.
- System images live in a read-only, content-addressed store, verified by hash on read.
- A persistent, crash-safe file system that several programs share is `docs/filesystem.md`, accepted 2026-12-18. Its core (the crate `fs`) is built on the host. The file service (`docs/filesystem-service.md`, accepted 2026-12-17) runs on a pool in memory in the test kernel, and on the data partition of the virtio disk in the kernel built with the `block` feature.

## 11. Processors and accelerators

**CPUs.** Every core is treated as identical. Each has its own run queue, a program's address translations are tagged (ASID, PCID) so switching costs no flush, and its floating-point and SIMD registers are saved whenever it stops running. No core takes work from another (section 8): a thread runs on the core its context names, or the one it was placed on when it started. Not handled:

- **Mixed core types.** Recent Intel CPUs mix performance and efficiency cores, as do most Arm phones and laptops; the Pi 5 does not (four Cortex-A76). The kernel would read each core's type at boot (CPUID leaf 0x1A on x86-64; MIDR and the device tree's `capacity-dmips-mhz` on Arm) and give the scheduler a capacity per core, so that busy programs prefer fast cores and stealing does not pull them onto slow ones. A reservation (section 8) would be stated against a reference core; that unit is part of the interface and must be fixed when reservations get budgets.
- **NUMA.** None of the target machines has more than one memory node. If one does, frames, run queues and budgets would gain a node, and stealing would prefer the same node.
- **Frequency and deep idle states.** Idle cores sleep (`wfi`, `hlt`) and take no timer interrupts, but the kernel sets no frequencies and uses no deeper idle states (PSCI CPU_SUSPEND, ACPI C-states). On a laptop or a Pi that costs power, not correctness.
- **Core count.** No limit in the kernel: what there is one of per core is made at boot for the cores there are (docs/locking.md section 9). The hardware sets limits: GICv2 reaches 8 cores, and one global lock stops scaling long before 64.

**GPUs and other accelerators.** None are supported. On x86-64 the kernel draws text into the framebuffer the firmware leaves behind; on Arm it has only a serial port. A GPU fits the driver model of section 10 with nothing new in the kernel:

- The driver is an ordinary program. It holds capabilities for the device's registers (a memory object of device memory), its interrupt (a notification) and the memory the device may read and write.
- That last capability is only safe behind an IOMMU (VT-d or AMD-Vi on PCs, the SMMU on Arm), which confines the device's DMA to memory objects the driver holds. Without one the device can write anywhere, and its driver must be trusted like the kernel; that is the trusted-DMA case of section 10.
- GPU memory, and the system memory a GPU maps, is charged to budgets like any other memory, so one program cannot exhaust it. GPU time would be a budget too, enforced by the driver, since the kernel cannot preempt work running on the GPU.
- Programs submit work through shared rings and notifications, as the prototype's producer and consumer already do.

Order of work, cheapest first: virtio-gpu under QEMU, which is small, documented and testable in the matrix; then the Pi 5's VideoCore VII, whose 3D engine has an open Linux and Mesa driver to learn from. Drivers for NVIDIA, AMD and Apple GPUs are each larger than everything else here together; on PCs the firmware framebuffer stays the display. Other accelerators (NPUs, crypto engines) follow the same pattern and wait for a workload that needs them.

## 12. Boot and updates

As built:

- **x86-64:** a UEFI application on a FAT volume. It reads the memory map and framebuffer, leaves boot services and runs. Secure Boot must be off: the image is not signed.
- **AArch64:** a position-independent Arm64 Linux Image, loaded by QEMU or the Pi's firmware with a device tree.
- The image holds the kernel and the root task, which holds the other programs and the table of what each is given, as code. The kernel loads only the root task.

Proposed, none built, in this order:

1. **A signed image.** The owner's key enrolled in the firmware (UEFI Secure Boot with an owner key; on boards, whatever the boot ROM verifies), so the machine runs the owner's image or refuses.
2. **A manifest as data**, covered by the same signature: the programs, their capabilities and budgets, read by the root task.
3. **Two image slots and a fallback**: an update writes the other slot; a boot that does not confirm itself falls back. No package manager and no in-place patching.
4. **Measured boot** (a TPM where present) and secrets sealed to the measurement, with disk encryption. Until then data at rest is not protected (section 3).

## 13. Software and compatibility

- **Native Rust** programs link the `user` library (section 9); that is what exists today.
- **WASI components** are the planned way to run existing code. WASI 0.2 and the component model are released; the state of 0.3 (native async) should be checked before committing **(unverified)**.
- The runtime is Wasmtime, which has a `no_std` embedding mode for custom platforms. Modules are compiled ahead of time on the build host, so no JIT runs in the guest and sandboxes never need writable-executable memory.
- **Wasm is not the security boundary.** The hardware domain is. The runtime sits inside the domain, so a runtime bug stays there.
- **C programs** come first of the planned routes: a POSIX library inside each program, over the calls there are, with no change to the kernel's protection (docs/design-posix.md; owner, 2026-12-29). Then a Rust `std` target, then WASI. Nothing of it is built yet.
- There is no Linux compatibility layer, and none is planned.

The honest consequence: most software people expect of a general OS (Python with native extensions, Node, git, shells, compilers, browsers) runs on none of these today. See sections 17 and 18.

## 14. Unsafe Rust

`unsafe` is allowed only in:

1. The architecture module (`kernel/src/arch`): boot, exception vectors, context switch, system registers, page-table writes.
2. The frame allocator and the temporary-mapping code, and the kernel pages typed on top of them: object chunks, page tables, and mapping records (`core/src/records.rs`, 2026-12-15).
3. The capability table internals, if measurement shows safe code is too slow.
4. The shared-memory access primitives in the ring library.
5. The lock primitives (`core/src/sync.rs`). Added 2026-12-13.
6. (Withdrawn 2026-12-15 with the kernel virtio transport. Device registers the kernel itself drives are in item 1.)
7. The static cell for memory that hardware and assembly reach directly (`kernel/src/raw_cell.rs`): the one `unsafe impl Sync` that replaces `static mut` for the architecture module's stacks, page tables and descriptor tables. Listed 2026-12-14.

Every other crate carries `#![forbid(unsafe_code)]`. Target: under 10% of kernel lines sit inside `unsafe` blocks and `unsafe fn` bodies (decided 2026-12-13: counted per line of unsafe code, not per file that permits it, with a CI check that fails above 10%). No `static mut`: shared state is atomics or locks. Every `unsafe` block states its safety argument, which CI enforces with clippy's `undocumented_unsafe_blocks`.

Verification, cheapest first:

- Every `unsafe` block has a written safety argument; CI fails without one.
- The kernel builds as a host library against a mock architecture layer, so most of it runs under ordinary tests, Miri (for undefined behaviour) and Loom (for interleavings).
- Kani, a bounded model checker for Rust, on ring index arithmetic and capability-table operations.
- Coverage-guided fuzzing of the system-call interface and of ring peers, on the host build.
- Stretch: Verus proofs for the page-table code. Verified Rust page tables have been published **(unverified which project)**.

What Rust does not give: freedom from logic errors in capability checks, deadlocks, leaks, kernel stack overflow (guard pages are needed), or compiler soundness bugs. A kernel panic halts the machine; it does not attempt recovery.

Dependencies are few, vendored and audited. No dependency in the kernel may contain `unsafe` outside the list above without review.

## 15. Performance targets

All are **targets**, to be measured with release kernels on real hardware of both architectures (which machines is open), against tuned Linux on the same machine where a comparison is named. The call and IPC rows are for two domains in one trust group; docs/speculation.md section 6 restates them with a barrier between groups.

| Measure | Target |
|---|---|
| Null system call, round trip | ≤ 150 ns |
| Same-core call and reply between two domains | ≤ 500 ns |
| Cross-core ring, 64-byte messages, both sides polling | ≥ 10 million per second per core pair |
| Create an empty domain and reach its first instruction | ≤ 100 µs |
| Start a precompiled Wasm component in a new domain | ≤ 1 ms |
| Kernel entry to first user domain | ≤ 10 ms |
| Kernel entry to network ready | ≤ 50 ms |
| Idle memory: kernel plus shared services | ≤ 16 MiB |
| Memory overhead per idle domain, excluding its program | ≤ 64 KiB |
| TCP throughput and p99 latency, one core, one network device | Within 20% of Linux first; better later |
| 4 KiB random reads, one disk | Within 10% of Linux with io_uring and direct I/O |
| Scaling of independent domains to 64 cores | ≥ 0.9 of linear |

## 16. Roadmap for one person

The old milestones M0 to M6 and the decision gate after M3 belonged to the sandbox host and are withdrawn. No durations are given.

Built: boot on both architectures, capabilities, budgets, IPC with a same-core fast path, threads, domains, user-space spawn, fault handlers, teardown, revocation, no kernel map of RAM, fixed priorities and bounded paths, devices that do no DMA, a shell on a console, locking stages 0 to 3.

Order from here, each item the owner's decision of 2026-12-15 unless marked:

| # | Work | Note |
|---|---|---|
| 1 | Assurance: the QEMU matrix in CI on Linux, nightly Miri and fuzzing, a missing runner setting fails | review D9 |
| 2 | Owning object handles with a generation checked on lookup | before any locking stage 4 |
| 3 | Limits L1 and L2: one kernel-memory account, large objects, all of RAM usable | docs/limits.md |
| 4 | Caller-chosen slots; the operation queue designed | section 9 |
| 5 | Reservations: budgets, admission, the driver band, then donation | docs/realtime.md stages 3 to 5 |
| 6 | Trust groups, the boot checks and the barriers | docs/speculation.md section 8 |
| 7 | Entropy and wall-clock time (built, docs/entropy-and-time.md); the IOMMU; virtio-blk-pci and virtio-net-pci | section 10, docs/iommu.md |
| 8 | A measurement of release kernels on a many-core machine, and the write-up of domain ownership, before more locking | docs/locking.md |
| 9 | Signed boot and a manifest as data | section 12 |
| 10 | A file system, a network stack in a program, real device drivers, a second machine of each architecture | proposal; order open |

The order of 5 to 9 among themselves is mine, not the owner's. What replaces the M3 gate is question 1 of section 17.

## 17. Open questions

Settled, with where: revocation (section 6), no kernel map of RAM (section 7), the kernel virtio transport (withdrawn, section 10), the workload (a general OS, section 1).

Still open from earlier drafts: the message schema (Rust structs now and WIT at the edge, or WIT everywhere); the baseline CPU (whether to require pointer authentication and BTI on Arm); full-time or part-time.

New, for the owner:

1. **What is the first thing the general OS must do on a real machine, and what result would stop the project?** The M3 gate (TCP echo within twice Linux's cost) measured the sandbox host and is gone; nothing replaces it.
   (a) *Self-hosting slice:* on one PC and one Arm board, boot signed from disk, mount a file system, bring up the network, run a shell and fetch a file. Gate: done on both, with no driver in the kernel and the threat model's "built today" row filled for DMA and boot.
   (b) *Appliance:* one fixed job (a network service or a controller) on one board, with real-time reservations measured on hardware. Gate: its deadlines met under load from an untrusted domain.
   (c) No gate; continue by interest.
   **Recommend (a)**, with (b)'s latency measurement as part of it. It exercises every decision of 2026-12-15 (drivers, IOMMU, boot, reservations), and a general OS that cannot store a file or reach the network has shown nothing yet. It also names the two machines section 15 needs.

Questions 2 and 3 are in docs/speculation.md section 10; 4 and 5 in docs/realtime.md section 11.

## 18. Risks, and reasons this may not be worth building

Biggest risks:

- **No software.** A general OS without POSIX runs only what is written or ported for it. This is the most likely cause of failure, and larger than it was for the sandbox host.
- **Drivers.** Real machines need USB, storage, network and display drivers, each a project, each per device family. Linux has thousands. The plan covers a handful.
- **Shared servers return.** A general OS needs a file system and devices that several programs share, so the IPC path and CPU-time donation carry more weight than the library-OS bet assumed.
- **Performance parity is hard.** Linux's network and block paths have had decades of tuning, and barriers between trust groups cost the IPC path most (docs/speculation.md section 6).
- **One person.** A file system, a network stack and the IOMMU are each large enough to stall the project.
- **Security without scrutiny.** A small Rust kernel is not secure because it is small and in Rust. Without outside review and sustained fuzzing, the claim is untested; the threat model's "built today" row is mostly empty.

Reasons not to build it:

- seL4, Redox, Fuchsia and Genode-based systems each cover part of this space with teams behind them.
- If the real aim is to learn, the kernel as it stands has delivered much of that already.

Reasons it might be worth it anyway: capability-only authority with budgets that own every object, no kernel map of RAM, CPU time as an admitted resource, and refusing hardware it cannot make safe are not, to my knowledge, combined in one small system that boots ordinary PCs.
