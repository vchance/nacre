# Nacre: architecture and design goals

Status: exploratory draft. A prototype kernel in this repository covers M0, M1 and much of M2, with threads, domain objects with programs started from user space by a root task, the only program the kernel starts (docs/domains.md), and the counter layer with exact per-thread CPU time (docs/metrics.md step 1). "Nacre" is a working name.

How to read this document:

- The design sections are **proposals**. Nothing here has been built or measured.
- Statements about other systems and about hardware are what I believe to be established. Where I have not verified one, it is marked **(unverified)**.
- Every number in section 15 is a **target**, not a result.

## 1. What this is

A small operating system, written in Rust, that runs inside a virtual machine and hosts many mutually distrusting sandboxes, each holding only the capabilities it was given. The first workload is untrusted code produced or driven by AI agents, delivered as WebAssembly components or as native Rust programs.

The idea in one paragraph: the kernel only multiplexes memory, CPU time and virtio queues, and enforces capabilities. Protocols (TCP/IP, file layout, the WASI runtime) run as libraries inside each sandbox, so there is no shared network stack or file system to attack and no IPC on the data path. Sandboxes talk to the few shared services through shared-memory rings.

## 2. Goals, non-goals and conflict rules

Goals, in priority order:

1. **Isolation and least authority.** A sandbox can affect only what its capabilities name. No ambient authority: no users, no root, no global namespace.
2. **A trusted base one person can hold in their head.** Target: a kernel under 15,000 lines of Rust.
3. **Predictable performance.** Low tail latency and near-linear scaling across cores matter more than peak single-thread throughput.
4. **A usable way to get software:** WASI components first, native Rust second.

Non-goals:

- POSIX, the Linux ABI, `fork`, signals, ttys.
- Desktop, graphics, audio, USB, Wi-Fi, power management, device hot-plug.
- Bare-metal hardware support. Virtio only until further notice.
- 32-bit CPUs and CPUs older than the baseline in section 4.
- Swap, overcommit, and demand paging by the kernel.
- Hard real-time guarantees.
- Full formal verification of the kernel.
- Confidential computing (Arm CCA, SEV-SNP, TDX). The host is trusted; see section 3.

When goals conflict:

1. Isolation between sandboxes is never traded for speed. There is no "trusted fast path" flag.
2. Side-channel mitigations are on between sandboxes by default. The creator of a group of sandboxes may declare them one trust group, and mitigations are skipped inside the group. That is the creator's authority to give away, and nobody else's.
3. Bounds checks and integer-overflow checks stay on in kernel release builds.
4. `unsafe` for speed is allowed only inside the modules listed in section 14, and only with a benchmark showing the gain.
5. When two designs are within about 10% on the target benchmarks, the one with less privileged code wins.

## 3. Threat model

The attacker controls:

- All code inside a sandbox, including native code at EL0 that issues arbitrary system calls and writes arbitrary bytes into any shared ring.
- All network traffic reaching the VM.

Trusted:

- The CPU, the hypervisor and the host. A hostile host can read guest memory, so defending against it is out of scope.
- The kernel, the boot image, and the Rust compiler and core libraries.
- The few shared services (network multiplexer, block service, supervisor), each only for the resources it holds.

Must hold:

- A sandbox cannot read or write another sandbox's memory, capabilities or data.
- A sandbox cannot use more memory, CPU time or kernel objects than its budget.
- A sandbox cannot reach a network destination or storage object it has no capability for.

Not promised:

- Protection from cache-timing channels between cores that share a last-level cache.
- Protection from physical attacks, Rowhammer, or bugs in the hypervisor.
- Availability under a hostile host.

## 4. Target hardware

**First architecture: AArch64, on the QEMU `virt` machine.** Reasons:

- The development machine is Apple silicon, so the guest runs at near-native speed under QEMU with the macOS hypervisor, and performance numbers mean something from the first day.
- There is far less legacy than on x86-64: no real mode, no segmentation, one interrupt controller model, a device tree instead of ACPI.
- Arm server cores such as Neoverse N1, V1 and V2 have no simultaneous multithreading, which removes the whole class of sibling-thread side channels.
- Arm servers are widely available in public clouds for later testing under KVM.

The cost: most cloud capacity is still x86-64. An x86-64 port is the second target, and the architecture-specific code is kept in one module (`kernel/src/arch`) to make that port bounded. RISC-V was rejected as the first target because fast hardware is scarce, so performance claims would rest on emulation.

Baseline: Armv8.2-A with a 4 KiB translation granule. Features used:

| Feature | Use |
|---|---|
| EL0/EL1 split, 16-bit ASIDs | Sandbox isolation; address-space switches without TLB flushes |
| PAN (privileged access never) | Always on: the kernel never dereferences user addresses implicitly |
| LSE atomics | Lock-free rings and per-core counters |
| GICv3, generic timer, PSCI | Interrupts, tickless timing, starting secondary cores |
| 2 MiB and 1 GiB block mappings | Large memory objects |
| Pointer authentication, BTI | Kernel control-flow integrity where present. The Rust option for this is, I believe, still unstable **(unverified)** |
| MTE | Not relied on; debugging aid where a host exposes it |
| FEAT_RNG or virtio-rng | Entropy at boot |

Hardware side channels:

- **Spectre v1 (bounds-check bypass).** No hardware fix exists. The kernel masks indices on capability-table lookups, and, more importantly, keeps sandbox memory out of its own address space (section 7), so a kernel gadget has little to leak.
- **Spectre v2 and branch-history injection.** Use the CSV2 guarantees where the CPU reports them; otherwise clear predictor state on a switch between trust groups, using the firmware or instruction sequences Arm documents.
- **Speculative store bypass.** Set SSBS safe mode for sandboxes by default.
- **Meltdown.** Most Arm cores are unaffected (Cortex-A75 was). Check CSV3 at boot and refuse to run without it rather than carry a second page-table scheme.
- **Cross-core cache timing.** Not mitigated. An operator who needs this runs distrusting tenants in separate VMs.
- **Inside a VM**, cross-VM leakage is the host's job, and the guest cannot verify it.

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

**Choice: a small capability kernel with a library OS in each sandbox.** It is the only option where the performance goal and the isolation goal pull the same way: moving the TCP stack into the sandbox removes both the IPC and the shared attack surface.

What I take from the others: per-core kernel state from Barrelfish, a strictly bounded `unsafe` core from the framekernel idea, capabilities and budgeted scheduling from seL4, process construction in user space from Zircon.

Kernel rules:

- One kernel stack per core, interrupts off in the kernel, every system call bounded and non-blocking. Long operations (revoking a large subtree) are restartable.
- Per-core data by default. Shared kernel state is limited to the frame allocator's refill path and cross-core capability operations.
- No `async` in the kernel. Async Rust lives in the user-space runtime.
- No heap allocation that is not charged to a caller's budget, and none that can fail without returning an error.

### How this differs from Redox and others

| System | What it is | Main difference here |
|---|---|---|
| Redox | Rust microkernel, Unix-like, POSIX through its own libc, aimed at general-purpose use on real hardware | No POSIX, no Unix identity model, no global scheme namespace, VM-only, protocols in the sandbox rather than in shared daemons |
| seL4 | Formally verified capability microkernel in C | Not verified; rings rather than synchronous IPC as the main path; the multicore kernel is designed in, where seL4's proof does not, I believe, cover multicore **(unverified)** |
| Hubris | Rust kernel for microcontrollers with a task set fixed at build time | Dynamic sandboxes, MMU, many cores |
| Fuchsia | Zircon (C++) plus a component framework and FIDL | Far smaller scope; Rust kernel; revocation built in (I believe Zircon handles cannot be revoked once transferred **(unverified)**) |
| Asterinas | Rust framekernel with the Linux ABI | Opposite bet on compatibility and on address-space separation |
| Theseus, Singularity | Language-based isolation | Hardware isolation for anything untrusted |

## 6. Capability model

- A **domain** is the unit of isolation: an address space, a capability table and a budget. "Sandbox" means a domain running untrusted code.
- A capability is an index into the domain's table. Each entry holds an object reference and a rights mask. Capabilities cannot be forged and are never looked up by name.
- Object types, kept few: memory object, address space, domain, thread, scheduling budget, channel, notification, interrupt, virtio queue, and budget (for kernel memory).
- The first domain receives every capability at boot and hands them out according to a signed manifest. After that there is no privileged identity.

**Revocation.** Two mechanisms:

1. *Derivation tree.* Deriving a weaker capability records a child node. Revoking a node invalidates its whole subtree, including memory mappings made from it (with TLB shootdown). The cost is proportional to the subtree and is charged to the revoker. This is seL4's approach, simplified.
2. *Budget teardown.* Every kernel object is paid for by exactly one budget. Destroying a budget destroys everything it paid for. This is how a sandbox is killed, and it is the common case.

Decided (owner, 2026-12-13): both stay. Budget teardown is the rule for reclaiming: destroying a budget destroys everything it paid for, in resumable steps with TLB shootdown, and remaining capabilities to those objects return `GONE`; killing a domain means destroying its budget, which only the budget's holder may do. The derivation tree stays for revoking one grant without killing anyone (sessions, docs/ipc.md section 4.15), stored as a linked tree (parent, first child, next sibling) so revocation costs the size of the subtree, charged to the revoker and preemptible. As built: budget teardown is (ABI 1.5, docs/teardown.md): the caller does it in bounded steps, and a capability to a destroyed object is rewritten to a dead one, so object numbers can be reused. So is the linked tree (docs/revocation.md): `REVOKE` deletes a leaf at a time, in holds of the lock of at most 16 actions, and the caller can be preempted between them; a capability works until the walk reaches it. It still takes every capability table.

## 7. Memory

- Memory objects are capabilities, backed by 4 KiB frames or 2 MiB blocks. Mapping is eager.
- No overcommit, no swap. A page fault in a sandbox is an error reported to its supervisor, not a request to the kernel. Decided (owner, 2026-12-13): faults are delivered through a per-thread fault endpoint, set by whoever created the thread, as in seL4. The thread stops and the kernel sends the fault (kind, address, instruction pointer) to that endpoint; the supervisor may resume it, change it or destroy it. With no fault endpoint, on the thread or as its domain's default, the fault ends the whole domain (owner, 2026-12-14; docs/faults.md). Built as ABI 1.4: the handler answers to resume (optionally at a new address) or end; reading and writing the other registers is not built.
- No `fork`, so no copy-on-write in the general case. One exception is planned: copy-on-write cloning of a prepared sandbox image, to start warm sandboxes quickly.
- **The kernel does not map sandbox memory.** There is no direct map of all physical memory. Data moves through rings that the two endpoints share, so the kernel has no reason to read payloads. Frames are zeroed through a per-core temporary mapping. This limits what a speculative gadget in the kernel can reach. It is a proposal with real cost in page-table code, and may be relaxed if it proves too slow. **Decided (owner, 2026-12-13): a hard rule, and the full mapping is removed now**, before more code depends on it: the frame allocator, page tables and `WRITE` relied on the full map, so they move to a fixed kernel pool and per-core temporary mappings. **Done (docs/no-direct-map.md, "As built")**: the kernel maps only its image, the kernel pool, the frame allocator's bitmaps (sized at boot for the machine's RAM, which all gets used), device registers and the per-core windows; sandbox frames are reached one page at a time through a window. (`WRITE` already copies through raw pointers rather than references, which it needs either way.)
- Kernel memory comes only from budgets, so a sandbox cannot exhaust it. While the kernel pool is fixed, a budget counts the pool frames it may hold apart from its pages (docs/limits.md 1.3).

## 8. Scheduling

- One run queue per core. No global lock and no automatic work stealing; threads move between cores only on request.
- CPU time is a capability: a scheduling budget of the form "X microseconds every Y", as in seL4's mixed-criticality extensions. A sandbox cannot run without one.
- Decided (owner, 2026-12-13): this is the model, seL4 MCS-style, including donation of the caller's scheduling context on `CALL`, and no automatic stealing. The prototype does not follow it yet: slices belong to cores, idle cores steal, and a woken thread goes to the back of its queue.
- Tickless. A core with one runnable thread takes no timer interrupts until its budget expires.
- A thread waiting on rings may poll for a bounded time before sleeping. The bound is part of its budget.

## 9. System calls and IPC

The floated idea was "shared-memory rings as the basic interface". I keep rings as the data path but not as the only interface, for three reasons:

- Capabilities cannot travel through shared memory; only the kernel can move them.
- A ring pins memory at both ends, which is wasteful for thousands of idle connections.
- An idle receiver still needs a wake-up, which is a kernel operation.

So there are two layers:

1. **System calls: synchronous and short.** Create and destroy objects, map memory, derive and revoke capabilities, signal and wait on notifications with a deadline, and call/reply IPC over endpoints with reply objects and badges, which is also how capabilities travel.
2. **Rings.** Bulk data goes through single-producer, single-consumer rings in shared memory, with notification doorbells that are suppressed while both sides are busy, so no system calls occur then.

The message layer is specified in [docs/ipc.md](docs/ipc.md), which replaces the earlier channel design (a pair of rings plus a kernel queue for capability transfer). Where this section and that document disagree, the document wins.

**Versioning.** Decided (owner, 2026-12-13): a `VERSION` system call returns a major and minor ABI version and a bitmap of optional features. The major version changes only when a call's meaning changes, and call numbers are never reused (as with the retired 2 and 3); the minor version grows when calls are added. Programs check once at start. Unknown calls return `INVALID`. The interface is defined once, in the `abi` crate, for the kernel and programs alike. Version 1.1 added the four thread calls (`THREAD_CREATE`, `THREAD_START`, `THREAD_EXIT`, `THREAD_STOP`, numbers 20 to 23), the `CONTROL` right and the `THREADS` feature bit (`docs/threads.md`). Version 1.2 added the five domain calls (numbers 24 to 28), the `EXECUTE` right, the `DOMAINS` feature bit and a domain argument to `THREAD_CREATE` (`docs/domains.md`); the last gives a meaning to a word that 1.1 ignored, as `docs/domains.md` section 3 has it, so a program that passed zero there must now pass `NO_SLOT`. Version 1.3 added the five device calls (numbers 29 to 33) and the `DEVICES` feature bit (`docs/devices.md`). Version 2.0 (owner, 2026-12-15) makes the `user` library, not the call numbers, the stable interface, and has the caller name the slot of every capability a call makes and the window a receive lands capabilities in, so the kernel never searches for a free slot (`docs/ipc.md` 4.4a, `abi/CHANGELOG.md`).

**Typed messages.** Messages are fixed-layout Rust structs, validated on receipt with no parsing step. Interfaces carry a version hash checked at connection time. WASI interfaces, defined in WIT, are mapped onto these at the runtime boundary. I would not design a new schema language until two real services exist.

**Shared memory is hostile.** A peer can change bytes while they are being read. The ring library never forms a Rust reference into shared memory; it copies out with volatile reads, then validates the copy. This is one of the few `unsafe` modules and gets the heaviest testing.

**Spawn.** The parent creates an empty domain, maps code into it, installs capabilities and a budget, and starts a thread. The kernel contains no program loader. As built (docs/domains.md): the `user` library spawns this way, and the kernel's ELF loader is used only to start the root task, which starts the other programs.

## 10. Drivers, storage, networking

**Drivers.** The floated idea was user-space drivers behind an IOMMU. In the first target that protection is not available in the usual form: a virtio device is given guest-physical addresses and can touch any guest memory unless a virtual IOMMU is present, which costs performance and is not offered by every hypervisor. A user-space virtio driver could therefore ask the host to overwrite the kernel.

Proposal: **the virtio queue transport lives in the kernel** (descriptor handling only, safe Rust, a few hundred lines). It checks that every buffer handed to a device lies in a memory object the caller holds. Everything above the queue, meaning all device-class logic, runs in user space. On bare metal later, full user-space drivers behind an IOMMU become the model.

**Networking.**

- A network multiplexer domain owns the virtio-net queues, one pair per core. It forwards frames to and from per-sandbox rings by address, and enforces egress rules.
- A network capability states what a sandbox may reach (addresses, ports, rate). This is the main control for agent workloads.
- TCP/IP runs inside each sandbox as a library. First implementation: `smoltcp`, an existing Rust stack. Its throughput on fast links is unknown to me **(unverified)** and it may need replacing.

**Storage.**

- A block service domain owns virtio-blk and hands out extent capabilities.
- System images and Wasm modules live in a read-only, content-addressed store, verified by hash on read.
- Each sandbox gets a scratch volume that dies with it. A WASI directory is a capability to a subtree, which matches WASI's own pre-opened directory model.
- A persistent, crash-safe object store is deferred. It is a large project of its own.

## 11. Processors and accelerators

**CPUs.** Every core is treated as identical. Each has its own run queue, a program's address translations are tagged (ASID, PCID) so switching costs no flush, and its floating-point and SIMD registers are saved whenever it stops running. The prototype lets idle cores steal work from busy ones; section 8 proposes moving threads only on request, and which is right is open. Not handled:

- **Mixed core types.** Recent Intel CPUs mix performance and efficiency cores, as do most Arm phones and laptops; the Pi 5 does not (four Cortex-A76). The kernel would read each core's type at boot (CPUID leaf 0x1A on x86-64; MIDR and the device tree's `capacity-dmips-mhz` on Arm) and give the scheduler a capacity per core, so that busy programs prefer fast cores and stealing does not pull them onto slow ones. A scheduling budget (section 8) would be stated against a reference core.
- **NUMA.** None of the target machines has more than one memory node. If one does, frames, run queues and budgets would gain a node, and stealing would prefer the same node.
- **Frequency and deep idle states.** Idle cores sleep (`wfi`, `hlt`) and take no timer interrupts, but the kernel sets no frequencies and uses no deeper idle states (PSCI CPU_SUSPEND, ACPI C-states). On a laptop or a Pi that costs power, not correctness.
- **Core count.** No limit in the kernel: what there is one of per core is made at boot for the cores there are (docs/locking.md section 9). The hardware sets limits: GICv2 reaches 8 cores, and one global lock stops scaling long before 64.

**GPUs and other accelerators.** None are supported. On x86-64 the kernel draws text into the framebuffer the firmware leaves behind; on Arm it has only a serial port. A GPU fits the driver model of section 10 with nothing new in the kernel:

- The driver is an ordinary program. It holds capabilities for the device's registers (a memory object of device memory), its interrupt (a notification) and the memory the device may read and write.
- That last capability is only safe behind an IOMMU (VT-d or AMD-Vi on PCs, the SMMU on Arm), which confines the device's DMA to memory objects the driver holds. Without one the device can write anywhere, and its driver must be trusted like the kernel; that is the situation for virtio devices in a VM (section 10) and for many boards.
- GPU memory, and the system memory a GPU maps, is charged to budgets like any other memory, so one program cannot exhaust it. GPU time would be a budget too, enforced by the driver, since the kernel cannot preempt work running on the GPU.
- Programs submit work through shared rings and notifications, as the prototype's producer and consumer already do.

Order of work, cheapest first: virtio-gpu under QEMU, which is small, documented and testable in the matrix; then the Pi 5's VideoCore VII, whose 3D engine has an open Linux and Mesa driver to learn from. Drivers for NVIDIA, AMD and Apple GPUs are each larger than everything else here together; on PCs the firmware framebuffer stays the display. Other accelerators (NPUs, crypto engines) follow the same pattern and wait for a workload that needs them.

## 12. Boot and updates

- Boot directly as a kernel image with a device tree, using the Linux arm64 image header so that QEMU and, I believe, Firecracker and Cloud Hypervisor can load it **(unverified)**. No UEFI at first.
- The image contains the kernel, the first domain and a signed manifest of services and their capabilities.
- Updates replace the whole image. In a VM, updating means starting a new VM. There is no package manager and no in-place patching.

## 13. Software and compatibility

- **WASI components** are the main way to run existing code. WASI 0.2 and the component model are released; the state of 0.3 (native async) should be checked before committing **(unverified)**.
- The runtime is Wasmtime, which has a `no_std` embedding mode for custom platforms. Modules are compiled ahead of time on the build host, so no JIT runs in the guest and sandboxes never need writable-executable memory.
- **Wasm is not the security boundary.** The hardware domain is. The runtime sits inside the sandbox, so a runtime bug stays there.
- **Native Rust** programs link a system crate and get the same interfaces.
- There is no Linux compatibility layer, and none is planned.

The honest consequence: agents today mostly drive Linux tools: Python with native extensions, Node, git, shells, compilers. Much of that does not run on WASI. This system fits code-execution and tool sandboxes built for Wasm, not general "give the agent a Linux box" use. See section 18.

## 14. Unsafe Rust

`unsafe` is allowed only in:

1. The architecture module (`kernel/src/arch`): boot, exception vectors, context switch, system registers, page-table writes.
2. The frame allocator and the temporary-mapping code.
3. The capability table internals, if measurement shows safe code is too slow.
4. The shared-memory access primitives in the ring library.
5. The lock primitives (`core/src/sync.rs`). Added 2026-12-13.
6. MMIO access for the virtio transport.
7. The static cell for memory that hardware and assembly reach directly (`kernel/src/raw_cell.rs`): the one `unsafe impl Sync` that replaces `static mut` for the architecture module's stacks, page tables and descriptor tables. Listed 2026-12-14.

Every other crate carries `#![forbid(unsafe_code)]`. Target: under 10% of kernel lines sit inside `unsafe` blocks and `unsafe fn` bodies (decided 2026-12-13: counted per line of unsafe code, not per file that permits it, with a CI check that fails above 10%). No `static mut`: shared state is atomics or locks. Every `unsafe` block states its safety argument, which CI enforces with clippy's `undocumented_unsafe_blocks`.

Verification, cheapest first:

- Every `unsafe` block has a written safety argument; CI fails without one.
- The kernel builds as a host library against a mock architecture layer, so most of it runs under ordinary tests, Miri (for undefined behaviour) and Loom (for interleavings).
- Kani, a bounded model checker for Rust, on ring index arithmetic and capability-table operations.
- Coverage-guided fuzzing of the system-call interface and of ring peers, on the host build.
- Stretch: Verus proofs for the page-table code. Verified Rust page tables have been published **(unverified which project)**.

What Rust does not give: freedom from logic errors in capability checks, deadlocks, leaks, kernel stack overflow (guard pages are needed), or compiler soundness bugs. A kernel panic halts the VM; it does not attempt recovery.

Dependencies are few, vendored and audited. No dependency in the kernel may contain `unsafe` outside the list above without review.

## 15. Performance targets

All are **targets**, to be measured on an AArch64 guest under KVM on a Neoverse V1-class host, against a tuned Linux guest on the same host where a comparison is named.

| Measure | Target |
|---|---|
| Null system call, round trip | ≤ 150 ns |
| Same-core call and reply between two domains | ≤ 500 ns |
| Cross-core ring, 64-byte messages, both sides polling | ≥ 10 million per second per core pair |
| Create an empty domain and reach its first instruction | ≤ 100 µs |
| Start a precompiled Wasm component in a new sandbox | ≤ 1 ms |
| Kernel entry to first user domain | ≤ 10 ms |
| Kernel entry to network ready | ≤ 50 ms |
| Idle memory: kernel plus shared services | ≤ 16 MiB |
| Memory overhead per idle sandbox, excluding its program | ≤ 64 KiB |
| TCP throughput and p99 latency, one core, virtio-net | Within 20% of Linux first; better later |
| 4 KiB random reads, virtio-blk | Within 10% of Linux with io_uring and direct I/O |
| Scaling of independent sandboxes to 64 cores | ≥ 0.9 of linear |

For reference, Firecracker's published figures are under 125 ms to start a Linux microVM and under 5 MiB of overhead per VM. Those are the numbers a sandbox-per-VM design has to be compared with.

## 16. Roadmap for one person

Durations are full-time months. Part-time, multiply by three or four.

| Milestone | Content | Months |
|---|---|---|
| M0 | Toolchain, boot in QEMU, serial output, exception vectors, host test build | 1 |
| M1 | Frames, page tables, one EL0 domain, system calls, capability table, spawn | 2–3 |
| M2 | Multicore, per-core scheduler, budgets, notifications, channels, capability transfer, revocation | 2–3 |
| M3 | Virtio transport, block and network services, `smoltcp` in a sandbox, TCP echo measured against Linux | 3 |
| M4 | Wasmtime port, a WASI 0.2 subset (clocks, random, files, sockets), an HTTP component running | 3–4 |
| M5 | Budgets enforced end to end, egress capabilities, supervisor control interface, warm-clone spawn, fuzzing campaign | 3 |
| M6 | x86-64 port, persistent store, other hypervisors | open |

M0 to M5 is 14 to 17 months full-time, and the result is a demonstration, not a product.

**Decision gate after M3.** If TCP echo is not within twice Linux's cost per request, and there is no measured advantage in sandbox density or start time, stop or reclassify the project as a learning exercise.

## 17. Open questions

1. **Workload.** Is the target Wasm-shaped tool sandboxes, or general agent environments that need Linux tools? The second requires a Linux ABI layer and changes nearly everything.
2. **Revocation.** *Decided 2026-12-13:* both: budget teardown for reclaiming, and a linked derivation tree for revoking single grants (section 6).
3. **No kernel direct map.** *Decided 2026-12-13:* a hard rule, removed now (section 7). Done: docs/no-direct-map.md.
4. **Virtio transport in the kernel** versus requiring a virtual IOMMU and keeping the kernel free of device code.
5. **Message schema.** Rust structs now and WIT at the edge, or WIT everywhere from the start?
6. **Baseline CPU.** Armv8.2 for reach, or a newer baseline that makes pointer authentication and BTI mandatory?
7. **Time available.** Full-time or part-time decides whether M4 is one year away or four.

## 18. Risks, and reasons this may not be worth building

Biggest risks:

- **No software.** WASI covers a fraction of what agents run today. This is the most likely cause of failure.
- **The library-OS bet.** Per-sandbox TCP stacks make shared concerns (port allocation, connection limits, fair queueing) the multiplexer's problem, and that multiplexer may grow into the shared stack it was meant to avoid.
- **Performance parity is hard.** Linux's network and block paths have had decades of tuning. A new stack on `smoltcp` may lose for a long time.
- **One person.** The Wasmtime port and the storage layer are each large enough to stall the project.
- **Security without scrutiny.** A small Rust kernel is not secure because it is small and in Rust. Without outside review and sustained fuzzing, the claim is untested.

Reasons not to build it:

- Wasmtime on Linux already starts Wasm instances in microseconds, and a microVM per tenant already gives hardware isolation. The remaining gap, many strongly isolated sandboxes inside one VM at lower cost than one microVM each, may be too narrow to matter.
- The guest kernel is not in the host's trusted base. The benefit accrues only when distrusting workloads share a VM, or when a sandbox must be kept away from secrets held in the same VM.
- gVisor, Firecracker and seL4-based systems each cover part of this space with teams behind them.
- If the real aim is to learn, a narrower project (a capability kernel through M2) delivers most of the learning in a quarter of the time.

Reasons it might be worth it anyway: the combination of capability-only authority, per-sandbox protocol stacks and egress control as a first-class capability is not, to my knowledge, available as one small system, and the M3 gate gives an honest early answer for about eight months of work.
