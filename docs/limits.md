# Removing the fixed table limits

Status: proposal, nothing built. The owner's requirement: a real operating
system cannot have fixed table limits. Numbers marked *estimate* are derived,
not measured. Claims about other systems that were not checked are marked
**(unverified)**.

The rule: every object is in pages that a budget paid for; how many there can
be follows from memory alone; every search and every lock hold stays bounded
or can be preempted; nothing is allocated that the payer does not cover; the
kernel still does not map sandbox memory.

## 1. The limits

### 1.1 Why programs get about 1 to 1.5 GiB

A memory object is at most 512 pages (2 MiB, one frame of addresses,
`PageList`). A domain has 32 slots (31 free beside its budget) and 16
mappings, and there are 16 domains. A mapping made into another domain keeps
its object alive after the capability goes. So at most 16 x 31 x 2 MiB is held
by capabilities (about 1 GiB), and 16 x 16 x 2 MiB more by such mappings
(0.5 GiB). A domain can map only 32 MiB at once. RAM does not enter into it.

### 1.2 What goes

| Limit | Where | What holds it there | Becomes |
|---|---|---|---|
| 2 MiB a memory object (also an image, a loader step, a heap growth) | `PageList::MAX`, `loader`, `user/src/heap.rs` | one list frame | a tree of list frames (4.1) |
| 16 mappings a domain (and 16 segments, `loader`) | `MAX_MAPPINGS` | an array in the domain | records, paid per mapping (4.2) |
| 128 frames an address space (about 250 MiB of page tables' reach) | `space.rs` `MAX_FRAMES` | an array of owned frames | a count (4.3) |
| Kernel pool: a sixteenth of RAM, at most 256 MiB or RAM/128 | `frames.rs` `Planner` | no kernel mapping changes after boot | grows and shrinks (section 3) |
| 32 slots a domain | `abi::SLOTS` | an array | a capability space (5) |
| 592 tree nodes | `PLACES` | a pool sized from the tables | links in the slots (5) |
| 16 domains | `MAX_DOMAINS` | arrays; every table locked together; TLB tag is domain + 1; shootdown sets, port bitmaps, metrics | a record in pages (6) |
| 64 threads | `MAX_THREADS` | arrays; `u64` masks (`awaited_by`, `handled`, `faulted`); run and timer queues of 64 a core | a record in a page, linked lists (6) |
| 1 024 endpoints, notifications, replies, shared by all budgets | `ENDPOINTS` etc. | static arrays of locks | state inside the object (6) |
| 16 images, one page of boot information | `abi::boot` | one capability each in 32 slots | gone with the slots and 4.1 |
| 32 device claims, 64 MiB a device memory object | `DEVICE_SLOTS`, `port_masks`, `device::MAX_PAGES` | an array; one unpreemptible `MAP` | claim records; stepped `MAP` |
| Heap and stack within 1 GiB | `user` library | user space's choice | the whole of program memory |

The 1 024 pools are also a fault today: one program can take every slot and
nobody else gets one (`scheduler.rs` says so).

### 1.3 A fault found on the way

The root budget is `free_count()` of the **sandbox** allocator, but page
tables, object chunks and page lists are charged to budgets and taken from the
**kernel pool**. So a budget does not cover what it is charged for: budgets
can be in credit while the pool is empty, and one program can empty it.
Section 3 fixes this.

**Fixed narrowly (2026-12-14), ahead of section 3.** A budget now counts
*kernel pages* beside its pages: how many of them may come from the pool. A
page table, a chunk and a page list are charged to both, a page a
program maps only to the first; both are refunded together. The root budget's
kernel pages are what is free in the pool at boot, less a reserve for what the
kernel takes for nobody once programs run (`kernel_reserve`: a chunk for each
of the 32 device claims; object ids are chunks' frame numbers, so there are no
directories to pay for, stage 3 of `docs/locking.md`). So the pool frames held
for programs never exceed what budgets were given of it, and one budget can no
longer empty it for the others. `SPLIT` gives the new budget the same share of
the kernel pages as of the pages, but at least an eighth of its pages and at
least 64, for that minimum never more than its pages, nor than half of what is
left (`kernel_share`; the proportion alone left the shell's budget too little
for the seven programs it holds by pages). No call
changed, and there is no way yet to ask for another share or to read the count.
The limit this leaves is the one of question 1(b): the pool is fixed, so a
budget can run out of kernel pages with pages to spare. Section 3 removes it,
and the second count with it.

### 1.4 What stays, and why it is not a table limit

| Kept | Why |
|---|---|
| 4 message words and 4 capabilities, 256 bytes a `WRITE` | the size of one operation; longer data goes in rings |
| Budgets 16 deep | bounds the walk up the tree on every charge; how many budgets there are is not limited |
| 512 GiB of program memory, 48 or 52 bit physical addresses, 8 cores on GICv2, interrupt lines | hardware or page-table shape |
| 256 priorities, 16 pages zeroed a step | tuning |
| 32 RAM extents, the boot's range and depth limits | boot only; extents are joined, not lost |

## 2. What others do

| System | What it does | Taken or not |
|---|---|---|
| **seL4** | The kernel allocates nothing but a small static amount: user level turns untyped memory into TCBs, endpoints and CNodes (arrays of slots, 2^n of them), and builds its own capability space from CNodes, addressed by an index and a depth ([untyped](https://docs.sel4.systems/Tutorials/untyped.html), [capabilities](https://docs.sel4.systems/Tutorials/capabilities.html)). Capability descendants are tracked in one linked list through the slots **(unverified, from memory of the manual)**. | Object memory from the payer, and links inside the slots: taken. User-built capability spaces: not (question 2). |
| **Zircon** | Handles are a table the kernel manages for a process. Limits are per object instance and deliberately not published ([IPC limits](https://fuchsia.googlesource.com/fuchsia/+/refs/tags/archived-272302884/docs/concepts/kernel/ipc_limits.md)). That handles come from one system-wide arena of fixed size is **(unverified)**. | Kernel-managed handles that are plain numbers: taken. |
| **Linux** | Tables grow on demand; limits are settings, not array sizes: `fs.nr_open`, default 1 048 576 ([sysctl/fs](https://docs.kernel.org/admin-guide/sysctl/fs.html)); the memory cgroup charges kernel memory (stacks, page tables, slab), and `pids.max` defaults to unlimited ([cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html)). Kernel memory comes from the same pages as user memory, through a map of all RAM. ASIDs are handed out by generation and recycled **(unverified, from memory)**. | Growth on demand, one memory account, recycled tags. Not the map of all RAM. |

## 3. Kernel memory: one account

The fixed pool stays as the **floor** (boot needs it), and grows:

- When it is empty, the kernel allocator takes a free sandbox frame, maps it at
  its linear address and marks it kernel. Page granularity, so no contiguity is
  needed; a reserve of pool frames covers the tables the mapping needs.
- Adding a mapping needs a barrier and no shootdown.
- Free kernel frames above a watermark are unmapped and given back, a bounded
  batch a step, by whoever freed them. The frame is reused only after every
  core has dropped the translation: a broadcast invalidation on Arm; on x86-64
  a quarantine until each core has flushed at a kernel entry, so no core waits
  for another.
- The allocator's bitmaps cover all of RAM for both kinds, sized at boot.

Then both kinds come from the same frames, one number per budget is correct
again, and 1.3 is gone. Sandbox frames are still never mapped in the kernel's
half. This changes the accepted choice in docs/no-direct-map.md section 3
(question 1).

## 4. Memory

### 4.1 Large memory objects

The page list becomes a tree of list frames, 512 entries each: two levels hold
1 GiB, three hold 512 GiB, all of program memory. Depth is chosen by size, so
a small object costs what it does now. `ALLOCATE` is the same call: the whole
cost (pages and list frames) is charged first, then 16 pages a step, as now.

Freeing, `MAP`, `MAP_INTO`, unmapping and code synchronisation of a large
object become stepped, as `ALLOCATE` and `REVOKE` are (`After::Work`): at most
512 pages a hold, one shootdown a hold.

- A mapping is recorded before its first page, with how far it got. If it is
  revoked, or a budget or domain goes, the same steps remove what there is.
  The call then answers `GONE`.
- A `DELETE` that drops the last reference keeps a "being freed" object, and
  the caller frees it in steps. If the caller is ended, its domain's end or a
  `DESTROY` of the object's budget finishes.

2 MiB blocks are a separate, later thing.

### 4.2 Mappings

A mapping is a small record paid by the budget of the domain mapped into. It
is a node under the capability it was made through (as docs/locking.md 6.2
already has it) and on a list of its domain. So `REVOKE`, `DELETE` and a
domain's end walk their own lists and search nothing. Overlap needs no search:
the page tables already answer `Taken`.

### 4.3 Page tables

The array of 128 frames goes; the space keeps a count, and charges as now. A
space is freed by walking its own tables, one table a step, with a cursor. The
root task's own pages become memory objects like anyone's.

## 5. Capability spaces

Slots stay plain numbers, so no call changes. A domain's table is a radix tree
of kernel pages: leaves of 64 slots (*estimate*: 64 bytes a slot with links),
under two levels of 512. That is 16 million slots, and a lookup is at most
three reads with masked indices.

- **Who pays.** Each page is charged to the domain's budget when first needed,
  never moves, and is freed when the domain ends. A small domain has one leaf.
- **No search for a free slot.** The caller names every slot (ABI 2.0, `docs/ipc.md`
  4.4a), so no "full" bits are kept at each level and no call walks the
  levels to find room; a program that wants "any free slot" keeps its own
  free list (the `user` library does). The earlier plan of "lowest free slot,
  as now" is withdrawn.
- **Growth is by the domain's own calls** (and `DOMAIN_GIVE` into a chosen
  slot, on the target's budget). Delivering a message never allocates:
  `RECEIVE` makes sure, before it waits, that there is room for 4; if room is
  gone by delivery, or a slot of the receiver's window is taken, the sender
  is told `REFUSED`.
- `BUDGET_SLOT` stays 31.

**The derivation tree** moves into the slots. Each has `first child`, `last
child`, `next`, `previous`. The first of a list of siblings has its parent as
`previous`, the last has it as `next`, each marked as such; those in between
do not name the parent. So derive, move and delete (splicing the children into
its place) are all constant time. That is better than today, where `DELETE`
costs the number of children, which would no longer be bounded. `REVOKE` still
goes down to a leaf and deletes it. Under docs/locking.md 6.2 the root of a
list is the object, under its holders lock, and the pool of nodes claimed by
bitmap is not needed.

A domain's end can now be millions of deletions, so it becomes stepped, done
by the thread that exits, faults or calls `DOMAIN_END`, and finished by a
`DESTROY` if that one is ended.

## 6. Objects, threads and domains

No global table of anything.

- **Endpoints, notifications, reply objects** carry their state and lock
  inside the object. A capability holds the object's place (pool frame and
  index, the id of docs/locking.md 3.2), not a 16-bit slot. It stays valid for
  the reason it does today: every capability is rewritten, under its table's
  lock, before the object is freed. This is new `unsafe` code, kept in one
  module and added to ARCHITECTURE.md section 14's list.
- **A thread** is a page: record, saved registers, links, counters. **A
  domain** is a page, its root page table and its first capability leaf.
  *Estimate*: an idle domain with one thread is about 8 pages, 32 KiB, within
  the 64 KiB target.
- **Before a thread is freed** it is unlinked from every queue, so nothing
  holds a dangling reference. `ThreadId` becomes its place plus a serial
  number never reused.

| Today | Becomes | Bound |
|---|---|---|
| Run queue of 64 a core, inserted by priority | a list a priority a core, and a bitmap of the non-empty | constant |
| Timer queue of 64 a core | a balanced tree through the thread records, admitted threads apart from best-effort so that theirs are served first | logarithmic |
| `u64` masks of threads; scans for a domain's threads | lists through the records | one entry a step |
| Closing an endpoint wakes all; a signal walks all waiters | resumable, a bounded number a hold | constant a hold |
| Looking through senders for one that carries capabilities | a count | constant |
| Finding faults nothing can answer: passes over all threads | the local check of docs/locking.md 7; the search for rings only from an idle core, in steps | a step |
| TLB tag = domain + 1 (8-bit ASIDs on Arm, 255) | tags handed out per generation and recycled, flushing when they run out; 16-bit where the CPU has them | constant |
| Shootdown sets, port bitmap, metric counters in arrays | in the domain and thread records; the metrics page layout changes, so do this before docs/metrics.md step 2 | |

**The lock of every table.** The exclusive mode of docs/locking.md takes every
table, one guard a domain. That cannot survive unlimited domains, and its
section 5 says so. The IPC path has to take the world's shared mark instead,
so that exclusive means the world alone. This amends its sections 4 and 14
("no world mark") and costs the IPC path one store and one load
(*estimate*: a few nanoseconds; measure).

## 7. Real time

Superseded in part (owner, 2026-12-15): admission is now a utilisation test
(docs/realtime.md section 8), constant time at any number of contexts, so the
bound of N admitted contexts a core is no longer needed for the analysis and
question 3 below is answered by that decision, close to its option (b). The
smallest period survives as the floor F there. The rest of this section
stands.

docs/realtime.md decision 4 analyses "at most the 64 threads the kernel has".
Best-effort threads are not in the analysis and become unlimited. Admitted
ones keep a bound: **at most N scheduling contexts admitted a core** (N = 64,
a boot setting), refused `FULL` past it. Response-time analysis also iterates
more the further apart periods are, so admission needs a smallest period and a
cap on iterations, refusing when it is reached; that is needed with 64 threads
too.

Blocking terms count cores, not threads, so docs/locking.md section 8 holds.
The holder of a table lock now does three reads instead of a 32-slot search.
What threads can newly cause is many wake-ups at once: they are served a batch
at a time between interrupt windows, highest priority first.

## 8. Build order

Each stage ends with the matrix passing. "Locking" means docs/locking.md
section 13.

| Stage | What | Follows | Gets |
|---|---|---|---|
| L1 | Kernel memory grows from sandbox memory; one account (3) | now (locking stage 1 is built) | budgets cover what they pay for |
| L2 | List trees, stepped free and `MAP`, mapping records, page-table count, loader, heap and image limits (4) | L1; before locking stage 4, so that domain locks are written once, for the stepped form | **all of RAM usable** |
| L3 | IPC takes the world mark; exclusive drops the tables | part of locking stage 2 | domains no longer tied to lock guards |
| L4 | IPC state in objects; thread records, run queues, timers, lists (6) | locking stage 3 (ids from frame numbers) | threads, endpoints and the rest unlimited |
| L5 | Domain records, TLB tags, shootdown sets; admission bound (6, 7) | locking stage 4 | |
| L6 | Capability spaces, tree in the slots, stepped domain end (5); domain count unlimited | locking stage 5 (holders) | no fixed tables left |
| L7 | Devices, root's boot information | L6 | |

L6 waits for locking stage 5 because teardown today sweeps every table for
each object destroyed, and `MAP_INTO` and fault searches scan every domain.
With holders, an operation costs what the object's own capabilities cost.
Domains stay at 16 until then. Locking stage 6 makes the stepped teardown
shared; nothing here waits for it.

Tests: each structure against a simple model under random operations; the
system-call fuzzer and `check_waits` with small leaves and lists, so that
every level is reached; loom for delivery against capability-space growth and
for freeing a thread against a wake-up; the matrix with a program that holds
most of RAM, and one with a few thousand domains and threads that are then
destroyed with the free count returning.

## 9. Questions for the owner

1. **Kernel memory.** (a) The pool grows and shrinks (section 3). (b) Keep the
   fixed pool, larger and set at boot, with budgets counting kernel and
   sandbox pages apart: no kernel mapping changes, but a share to tune and a
   limit that remains. (c) All kernel memory mapped on demand, no floor.
   **Recommend (a).**
2. **Capability spaces.** (a) Kernel-managed, plain slot numbers (section 5).
   (b) seL4-style CNodes that programs build: more control over sharing and
   placement, a new ABI and much more for user space. (c) Only raise the
   constant: cheap, still a limit. **Recommend (a).**
3. **Admitted real-time threads.** (a) At most N a core, N set at boot.
   (b) A utilisation-bound test, constant time at any count, which refuses
   loads that would have fitted. (c) Response-time analysis over any number,
   preemptibly, paid by the caller. **Recommend (a).**
4. **Order.** (a) L1 and L2 now, ahead of locking stage 2, the rest with the
   locking stages. (b) Finish the locking plan first. (c) Also raise the
   constants now (for example 64 domains, 256 threads) as a stopgap, at the
   price of longer sweeps and holds. **Recommend (a).**
5. **Limits on counts.** (a) Pages are the only limit: a budget that can pay
   for a thread can have it. (b) Budgets also cap threads and domains, as
   `pids.max` can, so that a sandbox with much memory cannot fill the machine
   with threads. **Recommend (a)**: priorities and admission already guard CPU
   time, and every search here is bounded at any count.
