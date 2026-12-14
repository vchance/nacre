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
| Kernel objects in frames (`FrameBox`: endpoint chunks, thread and budget records, directories) | core/src/frames.rs, object.rs | kernel data |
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
