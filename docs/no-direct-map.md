# Removing the kernel's map of all RAM

Status: accepted by the owner, 2026-12-13, with the fixed kernel pool. Implements the owner's decision 5
(ARCHITECTURE.md section 7): the kernel does not map sandbox memory; a hard
rule, removed now.

## 1. Today

Every frame of RAM is mapped in the kernel's half at `physical + DIRECT`
(`Arch::virt`). The kernel uses that map for:

| Use | Where | Holds |
|---|---|---|
| Walking and editing page tables | core/src/space.rs, x86 paging.rs | kernel data |
| Kernel objects in frames (`FrameBox`: endpoint chunks, thread and budget records) | core/src/frames.rs, object.rs | kernel data |
| The frame allocator's page lists | core/src/frames.rs | kernel data |
| Zeroing a frame before handing it out | frames.rs, space.rs | sandbox data |
| `WRITE` copying a program's bytes | space.rs `read` | sandbox data |
| The kernel's own setup (`Mapper::map`) | core/src/mm.rs | both |

So a speculative gadget in the kernel can reach every program's memory, and
a kernel bug that writes through a wild pointer can corrupt any of it.

## 2. Proposal

Split frames by what they hold:

- **Kernel frames** (page tables, kernel objects, allocator metadata) stay
  visible to the kernel, in a kernel region (section 3 is the choice).
- **Sandbox frames** (pages a program maps, shared-memory objects) are never
  mapped in the kernel's half, except transiently, one page at a time, in a
  **per-core window**: a few reserved kernel pages whose page-table entries
  only their own core changes. Mapping a frame there costs one entry write and
  one local TLB invalidation; no other core is involved, since no other core
  uses that core's window.
- Zeroing a sandbox frame and `WRITE`'s copy go through the window. `WRITE`
  looks the frame up under the space's lock as today, maps it in the window,
  copies with volatile reads, and unmaps it.
- The allocator's free lists move off the free frames themselves into kernel
  memory (a bitmap per region, already partly there), so a free frame is
  never written by the kernel.
- `Arch::virt` goes away. `Arch::kernel_virt` (kernel frames only) and the
  window replace it; a debug check refuses `kernel_virt` of a sandbox frame.
- A frame changes kind only through the allocator: freed and reallocated as
  the other kind. Sandbox frames are zeroed through the window before reuse;
  kernel frames are zeroed through the kernel region.

## 3. Where kernel frames live (decided: the fixed pool)

- **A fixed kernel pool**, reserved at boot (a share of RAM, e.g. 1/16, with
  a minimum), mapped permanently. Simple: no kernel mapping ever changes after
  boot, so no global TLB shootdowns for kernel memory. Kernel objects can run
  out while RAM is free, and the share is a tuning knob.
- **A kernel window mapped on demand**: kernel frames come from all of RAM
  and are mapped into a kernel virtual range when allocated, unmapped when
  freed. No fixed limit, but freeing a kernel frame needs a shootdown to every
  core (kernel mappings are global) and a kernel virtual-address allocator.

Recommendation: the fixed pool. Kernel memory is already charged to budgets,
so a budget limits each program's share; the pool only bounds the total.

## 4. What it does not change

- Programs' address spaces, `MAP`, shared memory and the rings.
- Budgets and charging.
- The guard against Meltdown (the kernel half is still mapped while a program
  runs; the hardware check already refuses Meltdown-affected CPUs).

## 5. Steps

1. Allocator metadata off the free frames; frame kinds in the allocator.
2. The kernel pool (or window) and `kernel_virt`; page tables and
   `FrameBox` move to it.
3. The per-core window; zeroing and `WRITE` through it.
4. Remove the full map and `Arch::virt`; boot maps only the kernel image,
   the kernel pool, device registers and the windows.
5. Tests: host tests for frame kinds and the window (the fake machine keeps
   a map of what is visible and faults on anything else); a matrix check
   that a kernel read of a sandbox frame outside the window faults (a debug
   self-test at boot); unsafe-line and Miri checks as usual.

## 6. Metrics

Window maps (per core), kernel pool used and free, kernel-object allocation
failures.

## 7. As built (2026-12-13)

All five steps are done; one commit each.

**Frame classes.** `Class::{Kernel, Sandbox}`; each `Frame` carries its class
and `frames::release` returns it to the allocator it came from (freeing to the
wrong one panics). Two `FrameAllocator`s: the sandbox one over RAM as before,
and the kernel pool's, whose bitmap starts at the pool's base. Free lists were
already off the frames (a bitmap in kernel statics), so step 1's metadata part
needed no change. Kernel: page tables, `FrameBox` (object chunks),
the list frame of a memory object. Sandbox: pages a program maps, the pages of
memory objects. The allocator also keeps a low-water mark of free frames.

**Pool size.** `Planner` takes a sixteenth of the unused RAM, rounded up to
2 MiB, at least 4 MiB and at most 256 MiB, or a 128th of the RAM if that is more
(past 32 GiB, since page tables and page lists grow with memory), from the start
of the largest 2 MiB-aligned free range, so it is mapped in blocks. Page tables
need a 512th of what they map and objects are charged to budgets, so a sixteenth
is generous; measured peak in the matrix: 144 of 2048 frames (128 MiB Arm,
8 MiB pool) and 152 of 65536 (6 GiB x86, 256 MiB pool). A machine with under
8 MiB free gets half of it. The pool has no growth: when it is empty, kernel
objects, page tables and memory objects fail with the usual `NO_MEMORY` while
sandbox frames remain (tested both ways). The boot line says how big it is and
where.

**Who may take from the pool** (added 2026-12-14). "Objects are charged to
budgets" did not bound a program's use of the pool, since a budget's pages are
of sandbox memory, far more than the pool has. A budget now also counts the
pool frames it may hold (docs/limits.md 1.3). What is charged to nobody:

| Taken | When | Covered by |
|---|---|---|
| Per-core stacks, tables, cursors; the window's tables; the kernel's mappings of them (`percore`, `window`) | boot, core 0 | the pool is made 256 KiB a core larger; the root budget gets only what is free afterwards |
| Boot images' page lists and the chunk of the kernel's objects | boot | taken before the root budget is made |
| Chunks for device objects (`DEVICE_CLAIM`) | while programs run | `kernel_reserve`, left out of the root budget |
| The boot checks' one frame | boot | given back at once |

Everything else a program causes (page tables, object chunks,
page lists) is charged to a budget's pages before or as it is taken, and comes
from the pool or, when that is empty, from sandbox memory mapped for the
kernel until it is freed (`docs/limits.md` 3, stage L1: this changes the
accepted choice of section 3, that sandbox frames are never in the kernel's half; they
are, one frame at a time, while the kernel holds one as its own).

**The bitmaps** (added 2026-12-14). There is no fixed limit on RAM. Both
allocators' bitmaps follow the pool, in the same reservation, sized at boot: a
bit a frame of RAM (1 MiB for 32 GiB), over up to 32 extents so that holes in
the physical address space cost nothing (more ranges than that, or ones closer
than 64 MiB, are joined). No lock guards it. Above the bitmap are levels of
counts, each of the free frames under 64 entries of the level below, up to one
total. `free` sets a bit and then raises the counts bottom up; `allocate` takes
one off the total, which reserves a frame, then moves the reservation down level
by level to a bit. A count never promises more than is under it, so no frame is
handed out twice or lost and there is no false "out of memory". One pass reads
at most 64 entries a level, whatever the size of memory (160 words for 32 GiB,
512 at the very most), and is repeated only if other cores moved what was under
it meanwhile: lock-free, not wait-free. The kernel
maps the pool and bitmaps and nothing else of free RAM; a frame of RAM above
what it can map is still a sandbox frame, reached through the window. The limit
on RAM is what a page table entry names (48 bits on AArch64, 52 on x86-64); the
pool and bitmaps must lie below 127.5 TiB, where the linear layout ends.

**`kernel_virt`.** `Arch::kernel_virt(physical)` replaces `virt` for kernel
frames; in the kernel and the fake machine it panics (debug assertion in the
kernel) for a frame outside the pool. `Arch::linear` is the unchecked address
the layout would give, used only to build tables (`Mapper::map`).

**The window** (`kernel/src/window.rs`, `Arch::with_window`). One page table,
shared by every address space, at root entry 511, the last (`DIRECT + 255 *
512 GiB`; it was 257 until the kernel used all of RAM), linked
into the kernel's tables by `Mapper::link`. Core `c`, slot `s` is page
`c * 2 + s`; two slots per core. `with_window(slot, frame, f)` masks interrupts,
writes the entry, runs `f` on the page, clears the entry, invalidates that page
on this core only (Arm: `tlbi vaae1`, no `is`; x86: `invlpg`), and restores the
interrupt mask. Entries are global (x86 sets the G bit and CR4.PGE) so one local
invalidation drops the translation whatever ASID or PCID was running. A
translation is never cached for an entry that was invalid, so mapping needs no
invalidation.

*Interrupt and preemption safety.* The kernel runs with interrupts masked except
asleep in `idle`, and programs are preempted only in user mode, so no handler
or other thread runs on the core while a frame is mapped; `with_window` masks
interrupts regardless, so this holds for any future code that runs unmasked, and
a second use of a slot on the same core is a debug assertion (and fails in the
fake machine). Another core never uses this core's addresses. A core that
speculatively walked to another core's window address could cache a translation
that outlives the mapping; it points at a sandbox frame, so it reaches nothing a
sandbox gadget could not already.

Zeroing a sandbox frame, `map`'s fill (and `sync_code` of code pages, now done
inside `AddressSpace::map`) and `AddressSpace::read` (`WRITE`) go through slot 0,
a page at a time. `AddressSpace::map` returns `Option<()>`, no pointer.

**What boot maps.** Arm: the kernel image section by section, the kernel pool and bitmaps,
the RAM the device tree holds or reserves and the spin-table pages (all of RAM
that is not unused), the interrupt controller and console, the window's table.
x86-64: the image (also identity mapped until the move), the kernel pool and bitmaps,
everything below 4 GiB that is not free RAM (devices, ACPI and other firmware
memory), the screen, the window's table. The 256 page tables of x86's boot pool
replace 32 because the free-RAM holes split the 4 GiB map. The assembly boot
tables on Arm (1 GiB blocks of the first 4 GiB) still exist, as before, only
until `install` replaces them on each core; the firmware's tables likewise on
x86-64.

**Tests.** Host: frame classes, wrong-allocator free, pool bounds, low-water,
window use counts, refusal of `kernel_virt` of a sandbox frame, of a kernel frame
in the window and of a slot used twice, `Mapper::link`, pool exhaustion and
sandbox exhaustion at the system-call level, `WRITE` across a page boundary of
shared memory, loom and Miri as before. In the kernel, `direct_map_check` at
boot (every build) prints `no direct map: sandbox frame ... unmapped in the
kernel half; kernel pool ...` after walking the kernel's tables, and the kernel
pool's peak is printed at the end; `scripts/test-matrix.py` expects both. Metrics
(section 6): the peak is printed; per-core window map counts and pool failure
counters are not added yet.
