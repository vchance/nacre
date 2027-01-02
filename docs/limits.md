# Removing the fixed table limits

Status: L1 and L2 are built (sections 3, 4.3, 4.4: a memory object, a
mapping, an image and a heap have any size the budget pays for, ABI 3.2);
the rest is a proposal. The owner's requirement: a real operating
system cannot have fixed table limits. Numbers marked *estimate* are derived,
not measured. Claims about other systems that were not checked are marked
**(unverified)**.

The rule: every object is in pages that a budget paid for; how many there can
be follows from memory alone; every search and every lock hold stays bounded
or can be preempted; nothing is allocated that the payer does not cover; the
kernel still does not map sandbox memory.

## 1. The limits

### 1.1 Why programs got about 1 to 1.5 GiB

As it was before L2. Since L2 (4.4) one memory object is as large as its
budget pays for, a domain maps as much as its budget pays the records and
tables of, and the matrix's `large` program holds a quarter of a 16 GiB
machine in one object. The slots, domains and threads below are as they were
then; a table has 64 places since ABI 4.5.

A memory object is at most 512 pages (2 MiB, one frame of addresses,
`PageList`). A domain has 32 slots (31 free beside its budget) and 16
mappings, and there are 16 domains. A mapping made into another domain keeps
its object alive after the capability goes. So at most 16 x 31 x 2 MiB is held
by capabilities (about 1 GiB), and 16 x 16 x 2 MiB more by such mappings
(0.5 GiB). A domain can map only 32 MiB at once. RAM does not enter into it.

### 1.2 What goes

| Limit | Where | What holds it there | Becomes |
|---|---|---|---|
| 2 MiB a memory object (also an image, a loader step, a heap growth) | `PageList::MAX`, `loader`, `rt/src/heap.rs` | one list frame | a tree of list frames (4.1): **gone**, L2 steps 3 and 4 (509 GiB an object) |
| 16 mappings a domain (and 16 segments, `loader`) | `MAX_MAPPINGS` | an array in the domain | records, paid per mapping (4.2): **gone**, L2 steps 2 and 4 |
| 128 frames an address space (about 250 MiB of page tables' reach) | `space.rs` `MAX_FRAMES` | an array of owned frames | a count (4.3): **gone**, L2 step 1 |
| Kernel pool: a sixteenth of RAM, at most 256 MiB or RAM/128 | `frames.rs` `Planner` | no kernel mapping changes after boot | grows and shrinks (section 3) |
| 64 slots a domain (32 until ABI 4.5) | `abi::SLOTS` | an array | a capability space (5) |
| 2 128 tree nodes (592 before the pager places, 1 616 with 32 slots) | `PLACES` | a pool sized from the tables | links in the slots (5) |
| 16 domains | `MAX_DOMAINS` | arrays; every table locked together; TLB tag is domain + 1; shootdown sets, port bitmaps, metrics | a record in pages (6) |
| 64 threads | `MAX_THREADS` | arrays; `u64` masks (`awaited_by`, `handled`, `faulted`); run and timer queues of 64 a core | a record in a page, linked lists (6) |
| 1 024 endpoints, notifications, replies, shared by all budgets | `ENDPOINTS` etc. | static arrays of locks | state inside the object (6) |
| 24 images, one page of boot information | `abi::boot` | one capability each in 64 slots | gone with the slots and 4.1 |
| 32 device claims, 64 MiB a device memory object | `DEVICE_SLOTS`, `port_masks`, `device::MAX_PAGES` | an array; one unpreemptible `MAP` | claim records; stepped `MAP` |
| Heap and stack within 1 GiB | `user` library | user space's choice | the whole of program memory. The heap: **gone**, L2 step 4 (128 GiB of addresses from 256 GiB up, one object a growth). The first stack is still four pages below 1 GiB, the caller's choice in `loader::Stack` |

The 1 024 pools are also a fault today: one program can take every slot and
nobody else gets one (`scheduler.rs` says so).

**Who has the 16 domains and 64 threads (2026-12-31).** `user/src/bin/root.rs` (`top_total`) gives every one out, and a build asserts that the
sums fit. Without USB: root 1 domain and 3 threads, the shell 9 and 36 (itself and eight programs, and a thread of its own for network time),
the console 1 and 3, the file service 1 and 4, the network's supervisor 3 and 10, a disk driver 1 and 3, and 4 threads kept for one restart of
the largest of them: all 16 domains and 63 threads of 64. With USB the shell has 4 and 16 (itself, two programs and the `tls` helper: 15 threads by the
count, and the sixteenth is the thread of network time) and the USB supervisor 5 and 20: all 16 domains and 63 threads of 64. So **all the
domains are given out in both cases, and one thread of 64 is left in both**. Anything new that needs a
domain must take a place of the shell's (the `time` program does: it runs in the place `tls` has, one of the two at a time) or wait for the
tables of section 6.

### 1.3 A fault found on the way

The root budget is `free_count()` of the **sandbox** allocator, but page
tables, object chunks and page lists are charged to budgets and taken from the
**kernel pool**. So a budget does not cover what it is charged for: budgets
can be in credit while the pool is empty, and one program can empty it.
Section 3 fixes this.

**Fixed narrowly (2026-12-14), then for good (stage L1).** For a day a budget
counted "kernel pages" beside its pages, with a share of them handed out by
`SPLIT` (`kernel_share`). Stage L1 (section 3 as built) removed that second
currency: kernel memory grows from sandbox memory, a budget counts pages
only, and a budget with pages left is never refused a frame while the machine
has any free.

## 2. What others do

| System | What it does | Taken or not |
|---|---|---|
| **seL4** | The kernel allocates nothing but a small static amount: user level turns untyped memory into TCBs, endpoints and CNodes (arrays of slots, 2^n of them), and builds its own capability space from CNodes, addressed by an index and a depth ([untyped](https://docs.sel4.systems/Tutorials/untyped.html), [capabilities](https://docs.sel4.systems/Tutorials/capabilities.html)). Capability descendants are tracked in one linked list through the slots **(unverified, from memory of the manual)**. | Object memory from the payer, and links inside the slots: taken. User-built capability spaces: not (question 2). |
| **Zircon** | Handles are a table the kernel manages for a process. Limits are per object instance and deliberately not published ([IPC limits](https://fuchsia.googlesource.com/fuchsia/+/refs/tags/archived-272302884/docs/concepts/kernel/ipc_limits.md)). That handles come from one system-wide arena of fixed size is **(unverified)**. | Kernel-managed handles that are plain numbers: taken. |
| **Linux** | Tables grow on demand; limits are settings, not array sizes: `fs.nr_open`, default 1 048 576 ([sysctl/fs](https://docs.kernel.org/admin-guide/sysctl/fs.html)); the memory cgroup charges kernel memory (stacks, page tables, slab), and `pids.max` defaults to unlimited ([cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html)). Kernel memory comes from the same pages as user memory, through a map of all RAM. ASIDs are handed out by generation and recycled **(unverified, from memory)**. | Growth on demand, one memory account, recycled tags. Not the map of all RAM. |

## 3. Kernel memory: one account

**Status: built (stage L1, ABI 2.1).** The fixed pool stays as the **floor**
(boot needs it), and grows:

- When the floor is empty, the kernel allocator takes a free sandbox frame
  (`FrameAllocator::grow`), maps it at its linear address (`kernel_map`) and
  zeroes it through that mapping. Page granularity, so no contiguity is
  needed. The tables of the linear range for all free RAM are built at boot
  from the floor (`kernel/src/linear.rs`; the planner reserves `total/256` for
  them), so mapping a frame is one entry written: no lock, no allocation, a
  barrier on Arm and nothing on x86-64 (a not-present entry is never cached).
- A grown frame is freed at once, by whoever frees it (`frames::release`): the
  entry is cleared, the translation dropped (`kernel_unmap`) and the frame
  given back to the sandbox allocator *before* the budget is refunded. That
  order keeps the isolation guarantee exact: frames in use from the sandbox
  never exceed the pages budgets are charged, so a budget with credit always
  finds a frame. There is no watermark and no quarantine, which the first
  design had.
- The kernel allocator's bitmap and class tags cover all of RAM, as the
  sandbox's does (the planner counts both); only the floor is free in it.
  Object chunk numbers are frame numbers over all RAM, so the `ObjectId` index
  (u32) bounds the RAM an object table can address to about 340 GiB; past
  that a chunk is refused (`new_chunk`). Stage L4 widens the id.
- The root budget is the sandbox's free pages less a reserve for what the
  kernel makes for nobody (the 32 device claims). The floor is not counted.
- Invalidation. Arm: `tlbi vaae1is` with the barriers, exact. x86-64 has no
  broadcast invalidation; see "The x86-64 invalidation, reviewed" below for
  what L1 did, why it was not sound, and what is built now.

Then both kinds come from the same frames, one number per budget is correct
again, and 1.3 is gone. Sandbox frames are still never mapped in the kernel's
half except while the kernel holds them as its own. This changes the accepted
choice in docs/no-direct-map.md section 3 (question 1).

Tests: the budget-bug regression (`tests/budget.rs`,
`with_a_fixed_pool_a_budget_in_credit_has_no_memory_the_original_fault`, which
fixes the pool as it was and fails the way the original fault did), threaded
isolation tests, a proptest that frames held never exceed what budgets hold,
a loom model of two cores allocating with the floor empty, the fuzzer's
accounting, and the boot's `kernel memory grows` check on both architectures.

### The x86-64 invalidation, reviewed (L2, 2026-12-15)

L1 unmapped a grown frame on x86-64 with one `invlpg` on the core that freed
it, and argued that a stale translation elsewhere was harmless. The review
for L2 found that argument wrong in two ways.

1. *The frame is reused for what the kernel half must not reach.* A grown
   frame goes back to the sandbox allocator, and the next `ALLOCATE` may hand
   it to a program as its memory. Any core that still caches the linear
   translation then has a kernel-half mapping, writable, of a page of sandbox
   memory: exactly what docs/no-direct-map.md section 1 exists to prevent (a
   wild kernel pointer or a speculative gadget reaching sandbox memory). The
   L1 text said "none is"; a sandbox page is.
2. *`invlpg` did not even cover the freeing core.* The linear entries were not
   global, so `invlpg` forgot the translation under the current PCID only. The
   same core kept it under every other domain's PCID, with no bound in time
   (PCIDs are kept across switches with no flush).

Nothing reads through such an entry in correct kernel code, so this was a
weakening of the no-direct-map defence, not a way to corrupt memory by
itself. It is fixed as follows (`kernel/src/linear.rs`,
`arch/x86_64/paging.rs`, `core/src/shootdown.rs` `KernelUnmaps`):

- A grown frame's entry is **global** (CR4.PGE is on; the window's entries
  already were), so the freeing core's `invlpg` forgets it under every PCID.
- Each unmap is **counted** after the entry is cleared and the local
  invalidation is done. Every core keeps the count it last caught up with,
  and compares on its way in from a program, before it runs a program or
  takes a step of kernel work, and when it wakes from idle. If the count
  moved it forgets every translation it has, global ones included (CR4.PGE
  off and on). It reads the count before it flushes, so the flush is after
  the clearing of every entry the count covers.
- The cost when nothing was unmapped (nearly always: only grown frames are
  ever unmapped) is one load of a shared, rarely written word on each kernel
  entry. A flush costs a core its TLB, once for any number of frames.

What is left open, on purpose: a core that is inside the kernel when another
core frees a grown frame keeps the stale entry until it next leaves the
kernel or takes its next step, a hold bounded by docs/realtime.md section 7
with interrupts masked. In that window the frame may already be a program's.
Closing it would take an interrupt to every core and a wait for cores that
are in the kernel, for each kernel frame freed, with locks held, on the path
of every `release`; the kernel's cores do not take interrupts in kernel code
at all, so "wait" would mean each core polling at safe points. That was
judged not worth it: an attacker needs a kernel read or write primitive
aimed at one address, inside one bounded kernel stretch of another core,
that it cannot extend. Arm has no such window.

Tests: `tests/cores.rs` `a_core_catches_up_with_kernel_unmaps_once`, the loom
model `loom_a_core_that_catches_up_holds_no_translation_of_a_frame_unmapped_before`,
and the boot's `kernel memory grows` check, which on x86-64 now also asserts
the unmap was counted and that a core that had not seen it flushes once.

### Measured at L1 (2026-12-15)

Master against the L1 commit, alternating, medians of 5 (host IPC bench) and of
3 (`arm-hvf-8-scale`, debug kernel, a busy Apple host, new run second each
time):

| Measure | master | L1 |
|---|---|---|
| `cargo bench ... ipc_round_trip`, ns a round trip (host, fake machine) | 230.2 | 231.4 (+0.5%) |
| `scale` IPC round trip, 1 core / 8 cores, ops/s a core | 71195 / 39781 | 57100 / 26406 |
| `ALLOCATE` 16 pages, own domain, 1 / 8 cores | 20252 / 776 | 17351 / 1307 |
| `ALLOCATE` 512 pages, own domain, 1 / 8 cores | 882 / 199 | 1290 / 315 |

The `scale` runs differ by -13 to -20% at one core in *every* case, including
the IPC round trip, which no L1 code is on (the host bench, which isolates the
scheduler, says +0.5%), and by -36% to +68% at eight cores in both
directions. That is the host's load and order, not the change, so the honest
reading is: no effect that these runs can see on IPC; `ALLOCATE` takes a
frame from the floor exactly as before except when the floor is empty (then one
more frame claim and one entry written). A quiet host, or the test laptop, is
needed for a finer figure.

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

Since ABI 3.6 a record may carry an **unmap notice** (`docs/ipc.md` 4.15):
sixteen bytes in the record itself, a notification's id and the bits to set,
so a notice costs its mapper nothing beyond the record and there is no table
of them. The notification is named and not held, so destroying one never
walks mappings. The notice is given whenever the mapping's last page goes,
whoever took it out. What is fixed by design, not by an array: a domain has **one
recovery range** (`RECOVER`), three words in the domain. One is what a copy
routine needs; a second range would be a second routine, which can live
beside the first inside the one range.

### 4.3 Page tables

The array of 128 frames goes; the space keeps a count, and charges as now. A
space is freed by walking its own tables, one table a step, with a cursor. The
root task's own pages become memory objects like anyone's.

**Built (L2 step 1).** `core/src/space.rs`: an address space owns only its
page tables, which it counts (`table_count`, a limit the budget sets), and
frees by `free_step(look, most)`: a walk from a cursor that reads at most
`look` entries of upper tables and frees at most `most` tables (and the up to
three upper tables that emptied), giving `(freed, done)`. There is no list of
frames, so no limit of 128.

- *A program's own pages.* The image and stack of a program the kernel starts
  are loaded into memory objects paid for by its budget and mapped like any
  other memory (`load_image`, `map_new_memory`): a list frame each, charged.
  A started program costs about three pages more than before (two lists and
  the chunk that holds the objects), and since step 2 one more for its
  first page of mapping records.
- *A domain's end is stepped.* `end_domain` does what it did (threads,
  capabilities, one log line) and then takes one step of `free_domain_step`:
  mappings, no new one begun once 512 pages are unmapped; then tables,
  `TABLE_STEP` = 2 048 entries read and 128 tables freed, each frame given
  back to the budget as it goes; then the slot. A domain that kept to a
  gigabyte or two ends in that one hold, as before. For a larger one the
  kernel makes a thread *of that domain*, paid by its budget, with no program
  and no page tables, at the best-effort priority (`undertake`,
  `Work::End`), which takes the remaining steps as a `DESTROY` takes its own:
  preemptible between steps, on the dead domain's time and nobody else's.
  docs/teardown.md says "the thread that exits does the work"; that thread's
  slot is what the new thread takes, since the exiting thread's own context
  and tables are among what is freed.
  Its capabilities go in steps too (docs/revocation.md, "A domain's end"):
  at most 16 removed and 128 of their children handed up a hold.
- *Who else steps.* The walk keeps no state but the cursor in the space, so
  any holder of the lock continues it: a `DESTROY` of the budget
  (`teardown_step`), the end of the run (in one go). A `DESTROY` never frees
  the slot under a thread that a core holds: it marks it dying and waits, as
  for any thread, and that core takes the last step.
- *A `DESTROY` of one's own budget* ends the caller's domain; if that takes
  steps, the budget is noted in the domain (`Domain::finish`) and whoever
  takes the domain's last step finishes the `DESTROY`.
- *No thread slot.* A domain that never had a thread, ended while all 64
  slots are taken, waits (`Global::orphans`) until a slot is free; the check
  is in `settle`. It holds only its tables meanwhile, which its budget pays.
- `DOMAIN_END` and `EXIT` return as before; the budget gets the table pages
  back as they are freed, so a parent that ends a large child and at once
  needs every page back either waits or destroys the child's budget.

Tests: `tests/space.rs` (`tables_are_freed_in_bounded_steps_from_a_cursor`,
the proptest with random `look` and `most`), `tests/ending.rs` (five cases:
the per-step bound, `DESTROY` taking over, `DESTROY` of one's own budget, the
end of the run, no free slot), the loom model
`loom_the_steps_of_a_domains_end_racing_a_destroy_of_its_budget`, the
system-call fuzzer with one table a step, and the `heap` program on both
architectures (two domains of 41 tables: one left to free itself, one
destroyed at once).

### 4.4 Status of L2 (2026-12-15)

Raising any one of L2's limits alone would break a bound `docs/realtime.md`
section 7 states, because the fixed sizes *were* the bounds of the holds:
`MAX_FRAMES` (128) bounded the end of an address space, `MAX_MAPPINGS` (16)
bounded a domain's end and a `DELETE`, `PageList::MAX` (512) bounds a free and
a `MAP`. So the pieces go together, in this order, each with its tests.
All four steps are built (4.3, and below).

1. **Built.** Address-space tables counted, not listed (`core/src/space.rs`):
   freed by walking the tables with a cursor, so a domain's end is stepped.
   The kernel-started programs' own pages (image and stack, `spawn`) are
   memory objects of the spawn's budget. See 4.3.
2. **Built.** Mapping records paid by the domain's budget, on rings
   (`core/src/records.rs`, `core/src/scheduler/mapping.rs`); `DELETE` in
   steps with a "being deleted" capability. See "Step 2 as built" below.
3. **Built (ABI 3.2).** List trees and the stepped free, `MAP`, `MAP_INTO`,
   unmap and `sync_code`, with memory "being freed" and a recorded mapping
   progress. See "Step 3: the design" and "Step 3 as built" below.
4. **Built.** `loader` (16 segments, 2 MiB steps), `rt/src/heap.rs` and
   the image limit, which followed once the kernel accepted what they ask
   for. See "Step 4 as built" below.

Review 11.2 holds for each: the mapping records, list frames and table frames
are charged to a budget in the same change that lets them grow. L1 already
supplies what they need (any kernel allocation is a page of a budget).

#### Step 3: the design (2026-12-15; written before the code)

What the last agent found (every release is a free of any size; a half-made
allocation too; a mapping is no longer all or nothing; device memory and
`spawn` come along) is answered as follows.

**The tree** (`core/src/frames.rs`, `PageTree`). A frame of F = 512 entries
lists pages (a *leaf*); a tree of one level is one leaf and is exactly the
old page list. Two levels: a root of leaves; three: a root of frames of
leaves. The root of a tree of more than one level keeps its last three
entries for the being-freed list below (how many pages are left, a ticket,
the next tree), so it has F - 3 = 509 children:

| Levels | Pages at most | Costs, for n pages |
|---|---|---|
| 1 | 512 (2 MiB) | n + 1, as before |
| 2 | 260 608 (1 018 MiB) | n + ceil(n / 512) + 1 |
| 3 | 133 431 296 (509 GiB) | n + ceil(n / 512) + ceil(n / 262 144) + 1 |

The level is chosen from the size asked for. Pages are appended (`extend`)
and taken off the end (`free`), so a tree always holds the pages 0 to
count - 1 and the count is the only cursor; a list frame is taken when its
first page is and freed when its last goes, so a tree of n pages holds
exactly what n costs, at every moment. Finding a page is at most three
reads. Tests make F small (`Global::tree_fan`), so that three levels are
reached with a few dozen pages.

**Being freed.** An object's *identity* goes at once, as today: its last
reference removes it from its chunk, so no id, capability or mapping names
it, and `DESTROY` can still assert that. Its *frames* do not, if the tree has
more than one level: the tree, still charged to its budget, is put last on
that budget's **being-freed list** (the kernel's own list for memory nobody
paid for). A one-level tree is freed in the hold, at most 512 frames, as
before. A half-made `ALLOCATE` that is dropped (cancelled, its thread ended,
its budget's capability gone, out of memory) is the same thing: what it had
not yet taken is refunded at once, the tree with what it had taken goes on
the list.

- *Invariants.* (1) A tree on the list is named by nothing but the list; its
  pages are mapped nowhere (a mapping holds a reference, so the last
  reference went after the last mapping). (2) The budget is charged exactly
  the frames the listed trees still hold, and each tree holds a reference to
  the budget, so a budget with a list is never destroyed and never reads as
  whole (`left == total`). (3) Frames are freed before they are refunded,
  step by step (section 3's order). (4) The list is first in, first out, and
  every tree gets a **ticket**, a number that only grows; "is what I queued
  freed?" is "is the list empty, or its first ticket above mine?": one read,
  no search, no dangling name.
- *Where it lives.* In the trees themselves: the three kept entries of each
  root. The budget has one word (the last tree; the last's next is the
  first). Queuing allocates nothing, so it cannot fail, and it is constant
  work under the budget's lock; it may be done in a shared section.
- *A step* (`Objects::free_step`) takes up to 512 pages off the end of the
  first tree, gives the frames back, then refunds them; an emptied tree
  leaves the list and lets go of the budget. Only holders of the world lock
  exclusively take steps.

**Who frees** (the drainers; each on its own time, never a message path):

1. **The call that dropped it**, before it answers: `DELETE` (the thread
   goes on as `Work::Free` after the capability is gone), an `ALLOCATE` that
   is refused half way (it frees what it had taken, then answers `GONE`,
   `NO_MEMORY` or `OCCUPIED`), the thread that frees an ending domain. They
   free up to their ticket, so they also free what was queued on that budget
   before theirs, and nothing queued after. So when `DELETE` returns, the
   pages are back in the budget, as they always were.
2. **`DESTROY`** of the budget or one above it: a step of it frees a step of
   a list in the subtree, before the budget itself can go.
3. **A domain's end**, for its own budget's list as it stands when the
   domain's mappings and capabilities are gone (every thread of the domain
   has stopped by then, so whatever one of them was freeing, or allocating,
   is on the list): up to the newest ticket of that moment, once. So a
   parent that ends a child and waits finds the child's budget whole even if
   a thread of the child died in the middle of a free. (As first written
   this read "as it stood when the domain ended"; a thread ended half way
   through an `ALLOCATE` queues its tree after that, so the list is read
   last.)
4. **`ALLOCATE`**, when the budget cannot pay and has a list: it frees up to
   the newest ticket and tries once more (`Work::Reclaim`). So memory that a
   stopped thread left being freed is recovered by whoever next needs it.
5. The end of the run (`clear`), in one go.

What is left to nobody until 2, 3 or 4 happens: a tree whose freeing thread
was stopped or ended (`THREAD_STOP`, a fault) with its domain alive. Calls
other than `ALLOCATE` that charge that budget (`CREATE`, `SPLIT`,
`DOMAIN_CREATE`, `THREAD_CREATE`, page tables and records of a `MAP`) do not
free first and can answer `NO_MEMORY` meanwhile. That is the one gap, stated.

`REVOKE` never drops the last reference (the capability revoked through
holds one, and every capability below it names the same object). A message
never does either: `MOVE` and delivery drop no reference. The paths that
could, without steps of their own, are routed to one that has them: a
domain's end no longer deletes capabilities to large memory in the hold that
ends it, but leaves them, being deleted, to the steps that free the domain.

*Rejected.* (a) Keep the dead object in the store as "being freed" (the
first plan, 4.1): every `get`, `DESTROY`'s "nothing names it" assertion and
the generation rule would need a third state, and a half-made allocation
would have to be given a place in a chunk in a path that cannot fail.
(b) One list for the kernel or a list a core: whoever drains pays for
strangers' memory, and a thread that queues 100 GiB and is stopped taxes the
next caller of any budget. (c) A kernel thread a budget that drains
(as `undertake` makes for a domain): a thread needs a domain, and a thread
with no program in a *live* domain breaks every count of "the domain's
threads" (`THREAD_EXIT`'s last-thread rule, `DOMAIN_INFO`, the fault
search); for an ending domain the thread exists already and is used.
(d) Free on the next kernel entry of any thread the budget pays for:
unbounded latency added to calls that have nothing to do with it.
(e) A lazy free only (the next `ALLOCATE` pays): `DELETE` would return with
the budget not refunded, which programs and `SPLIT` see.

**Mappings with progress** (`records.rs`, `scheduler/mapping.rs`). A record
has its length (`pages`) and how many pages from its start are in the page
tables (`mapped`), and, while a `MAP` is still making it, the thread that
is (`maker`).

- *Invariant.* A record on its rings has 1 <= `mapped` <= `pages`, exactly
  the entries `address .. address + mapped` are in the tables, and it holds
  one reference to its object whatever `mapped` is. So a walker needs no
  other state: mapping goes up from `mapped`, unmapping takes from the end
  down, and a record at 0 is removed in the same hold.
- *`MAP`, `MAP_INTO`.* The record is made and linked into its three rings
  before the first page, then at most `MAP_PAGES` = 512 pages a hold (and
  the tables they need, from the domain's budget; code pages are
  synchronised as they are mapped, 512 a hold). Between holds the thread is
  `Work::Map`, preemptible. Each step checks that the capability is the one
  in its slot, that the target domain and the budgets involved are not
  going. If not, or if a table cannot be paid or an address is taken, the
  caller unmaps what it mapped, in steps, and then answers (`GONE`,
  `NO_MEMORY`, `BAD_ADDRESS`): a refused mapping still leaves nothing.
- *Anyone else who touches the record* (`DELETE`, `REVOKE`, the domain's
  end, `DESTROY`) first **disowns** it: the maker is told (its work becomes
  "answer `GONE`") and never names the record again, so no `RecordId`
  outlives its record. The mapping then goes like any other.
- *Unmapping* spends the hold's allowance in pages: a hold unmaps at most
  `UNMAP_PAGES` = 512 pages and frees at most as many, in at most
  `UNMAP_BATCH` = 16 mappings (a shootdown each); a mapping not finished is
  found again at the head of the ring it was taken from.
- *A thread stopped in the middle* leaves a mapping of a prefix, which goes
  with its capability or its domain like a whole one.
- *Device memory* is mapped and unmapped by the same steps: the exception of
  16 384 pages in one hold is gone.

**`ALLOCATE`** takes any size up to three levels; the whole cost is charged
first (pages and list frames), 16 pages a step as before, list frames taken
as their first page is. **`spawn`** (boot only) makes one object a segment
and maps it whole; nothing runs yet, so no bound applies.

**Bounds of one hold** (docs/realtime.md section 7 has the table): `MAP`
512 pages and at most 3 new tables a 512 (4 at the start); unmapping 512
pages in at most 16 mappings; a free step 512 pages and at most 3 list
frames; queuing a tree a constant; `ALLOCATE` unchanged (16 pages zeroed with
no lock). Under `docs/queue.md` each is a request like any other: nothing is
held between holds but the record's count, the list and the thread's `Work`.

#### Step 4 as built (2026-12-15)

No kernel change and no ABI version: the libraries stop cutting their
requests into 2 MiB (`abi/CHANGELOG.md`, "The `user` and `loader` libraries
at 3.2").

- **`loader`** has no table. `parse` checks every program header and keeps
  the image; `Image::segments` reads the headers again, and `Plan::steps`
  gives one step a segment, then the stack's: an image has as many segments
  as its 16-bit header count allows, each one memory object of any size.
  Without a table the old check of every segment against every other would
  be quadratic in an untrusted count, so segments must come in ascending
  order of address (which ELF requires and the toolchains emit): one pass,
  each against the one before (`ElfError::Unordered`, `Overlap`).
  *Rejected:* a sorted copy (needs a table or a heap, which `loader` has
  not); keeping 16 and raising it (still a limit).
- **Accounting.** A larger object is charged as step 3 charges it. The
  loader maps each object whole in the parent to fill it and deletes that
  mapping; the parent's budget keeps the page tables of the window (one
  for every 512 pages of the largest segment it ever loaded). `root` checks
  this of `large`: starting it costs `root` at most two pages of its own,
  and the destroyed budget comes back whole.
- **`user::heap`** grows by one object of the size needed, or twice its last
  growth if that is more. When the budget cannot pay for so much it takes half,
  half again, and so on down to what is needed (`blocks::largest_object`), so
  that the end of a budget is taken in few objects, each of which costs a
  capability slot. Until the file service's budget grew it fell back to exactly
  what was needed, an object for each request from there on. So a program near
  the end of its budget may now map more heap than it asked for, leaving less
  of the budget for what else it pays for (children, threads, other objects);
  one whose doubled growth fits sees no change. A growth that cannot be mapped (the budget
  paid for the pages and not for their tables) is deleted, not leaked. It
  starts 256 GiB into program memory and may reach 128 GiB; before, it was
  in the first 1.5 GiB and would have met the stack at 512 MiB.
- **Images.** The kernel copies a boot image into one object of its size
  (`Object::memory_holding`, any size since step 3); `user::boot` maps each
  in 1 GiB of addresses of its own.
- **What still limits a program**, beside its budget: 64 capability slots
  (section 5; each heap growth and each mapped object holds one), 24 boot
  images (one slot each), 16 domains and 64 threads (section 6), and 509
  GiB an object, which is also all the addresses a program has.

Tests: `loader/tests` (5 000 segments parsed and 300 planned; a segment of
6 MiB as one step; order and overlap; the property tests and the comparison
with the kernel's loader as before); `core/src/tests/large.rs`
`a_started_program_and_a_boot_image_may_be_larger_than_one_frame_lists`; on
every machine, `large` is started by `root` from an image with a 3 MiB
segment, and `heap` takes a 2.7 MiB block as one object (it counts its free
slots before and after).

**How steps 3 and 4 were verified on machines.** By owner rule the matrix
(`scripts/test-matrix.py`) runs on the GitHub-hosted runners only, with
`--ci`, and no longer on the development machine: the verdict of the matrix
for this stage is the hosted run of the commit, not a local one. Before the
rule, on the development machine: step 3 (rebased on ABI 3.1) passed 68 of
69, the other a shell machine that timed out under load and passed alone;
step 4 was run once in full, where every machine that runs `root`'s tests
failed one check (`root` asked for every page back after `large` and had
itself spent a page table on the window it loads a 3 MiB segment through;
the check now counts that page), and after the correction the 18 machines
named `x86-usb-q35-4*` passed; the full run after it was stopped by the
rule, unfinished. The object of the matrix's `large` test is at most 1.14
GiB, which a hosted runner of 16 GB carries.

#### Step 3 as built (2026-12-15)

Built as designed above, with the one correction marked there (a domain's
end reads its budget's list last). ABI 3.2 (`abi/CHANGELOG.md`): `ALLOCATE`
takes up to `MEMORY_PAGES_MAX` = 133 431 296 pages; `abi::memory_cost` says
what an object costs.

| Piece | Where |
|---|---|
| The tree: `PageTree`, levels from the size, `extend`, `free(most)`, the three kept words of a root | `core/src/frames.rs` |
| Being freed: `release_noting`, `enqueue`, `Owed`, `owed`, `free_step`, a budget's `freeing` word | `core/src/object.rs` |
| Mapping progress: `Record::{pages, mapped, maker}` (a record was 80 bytes, 50 a page; 96 and 42 since the unmap notice, ABI 3.6) | `core/src/records.rs` |
| `MAP` in steps (`map_begin`, `continue_map`, `Work::Map`), `disown`, unmapping within an `Allowance` of pages, `drain`, `Work::Free` | `core/src/scheduler/mapping.rs` |
| `ALLOCATE` of any size, a refused one freed in steps, `Work::Reclaim` | `core/src/scheduler/allocate.rs` |
| `DESTROY`'s step at a list (`Victim::Freeing`), `Work::Reply` | `core/src/scheduler/teardown.rs` |
| A domain's end: large memory left to its steps, `DomainState::{owed, swept}` | `core/src/scheduler.rs` |

**Accounting (review 11.2).** The limit raised is the size of an object. Its
cost, pages and every frame of the tree, is charged whole to the budget
before the first frame is taken, as before; a tree being freed stays charged
frame for frame until each is free (`Rig::check`, and the fuzzer's, hold
with trees on lists: the frames in use are exactly what budgets are charged).
A mapping of any size costs its page tables and its record's page, from the
budget of the domain mapped into, as before.

**What is not as one might expect.**

- Page tables made for a mapping stay with the domain until it ends, as
  before; a program that maps 4 GiB once keeps about 2 050 pages of tables.
- The one-level tree (512 pages or fewer) is freed in the hold that drops
  it, as before, and such an object costs what it did: nothing changes for
  small objects but the name of the type.
- A hold that removes 16 mappings may release 16 small objects (16 x 513
  frames marked free). That was so at step 2; the allowance counts pages
  unmapped and pages of *large* trees freed, not these.
- The gap stated in the design stands: memory left being freed by a thread
  that was stopped is recovered by `ALLOCATE`, `DESTROY` or a domain's end,
  and by no other call that charges the budget.
- `g.queued` (what the last release in a hold left being freed) holds one
  `Owed`. Every path that can drop the last reference to large memory looks
  at it after each release (a `DELETE`'s mappings are all of one object; the
  steps of a domain's end take one record or capability at a time), so one
  is enough; a path added later that releases two large objects of different
  budgets in one hold would have to do the same.

**Tests.** `core/src/tests/large.rs` (13 tests: cost, the per-hold counts of
`MAP`, unmapping and freeing, `GONE` half way for `DELETE`, `REVOKE`, a
domain's end and `DESTROY`, a `MAP` refused half way, a stopped thread's
leftover recovered by `ALLOCATE`, an allocation dropped half way, a domain
and a budget ended with large memory, and a property test of mapping
progress against a model with random step sizes); `core/src/tests/frames.rs`
(a property test of trees of 1 to 3 levels against a list of pages, with
frames of 8, 16 and 32 entries, steps, listing and running out of memory;
the interface's `memory_cost` against the kernel's); eight loom models
(`loom_a_map_in_steps_racing_*`, `loom_a_map_into_in_steps_racing_*`,
`loom_the_steps_that_free_an_object_*`: a `MAP` step against `DELETE`,
`REVOKE`, a domain's end and `DESTROY`; a free step against `MAP_INTO`,
against `DESTROY` and against an `ALLOCATE` that reclaims; each asserts that
some interleaving cut the call half way); the system-call fuzzer with frames
of 8 entries, 2 pages mapped and 3 unmapped or freed a hold; and the `large`
program on every machine of the matrix (below).

**On the machines** (`user/src/bin/large.rs`, started by `root` on a budget
that pays for one object of a quarter of the machine's free memory, at most
300 000 pages, and the tables of two mappings of it; `scripts/test-matrix.py`
`check_large`). On a machine with 5 GiB or more that is one object of 1.14
GiB, a tree of three levels; on the 128 MiB machine, 25 MiB and two levels.
The 300 000 are `root`'s (`LARGE_MOST`), not the kernel's: the object was a
quarter of the machine, 4 GiB of 16, when the numbers below were taken, and
the two 16 GiB machines passed so, alone. It is less in the matrix because
every page the kernel clears is a page the host must find, and three
emulated machines at once with 4 GiB each, twice over, was more than a 16
GiB host had (it ran out of memory and the run was stopped). The program makes the object, maps it
and writes a word to about 4 000 of its pages and reads them back; shares it
with a child domain (a capability and a mapping); deletes its own
capability, which unmaps it here in steps; is refused the same again (the
child holds the pages); ends the child, which holds the last reference,
mapped, and allocates the same size as soon as the kernel has freed it in
steps; deletes that, the last capability, with a second thread counting
meanwhile; allocates and maps again and finds every page cleared; runs its
budget to its edge (it is refused the same again, takes smaller and smaller
objects until one page is refused); and is then destroyed with its budget,
two threads running and the object mapped, after which `root` finds every
page of the budget back.

**Measured at L2 step 3** (2026-12-15). One object of a quarter of a 16 GiB
machine (about 1 027 000 pages, 4 GiB, a tree of three levels), 4 cores,
emulated without acceleration (QEMU TCG) with the debug kernel, each machine
alone on the host; milliseconds on the guest's clock:

| | arm `virt` | x86 `q35` |
|---|---|---|
| `ALLOCATE` (take and clear every page, 512 a hold) | 6 639 | 16 157 |
| `MAP` (512 pages a hold) | 2 633 | 3 538 |
| `DELETE` of the capability mapped through (unmap in steps) | 1 848 | 1 930 |
| The child that held the last reference ends, mapped, to a new object of the same size made | 21 193 | 14 035 |
| `DELETE` of the last capability (free in steps) | 1 290 | 1 079 |
| `DESTROY` of the budget with the object mapped, to every page back | 7 494 | 5 535 |

These are emulated times, good for their proportions and for showing that
each call is cut (a second thread counted throughout): about 6 to 16
microseconds a page to clear, 1 to 2 to free. They are not times of real
hardware.

*Not measured: the comparison with before.* The IPC round trip, `ALLOCATE`
of 1 and of 512 pages, `DERIVE`/`MAP`/`DELETE` and `scale` were run before
and after, alternating, but on a host other work kept at a load average of
55 to over 500 throughout, and the runs differ more among themselves than
between the two trees (host IPC bench: before 350 to 461 ns, median 365;
after 328 to 486 ns, median 436; `scale` gave a sixth of its usual figures
on both). No conclusion can be drawn from them and none is recorded; the
comparison is owed on a quiet host. What changed on those paths is small
and counted: `ALLOCATE` of 512 pages or fewer is still one hold and one
list frame; `MAP` of 512 pages or fewer is one hold and records its
progress in two more words; the paths of IPC are untouched.

#### Step 2 as built (2026-12-15)

The owner decided (`docs/review-2026-12-15.md` 12d) that `DELETE` becomes
stepped, with a capability that is "being deleted" and refused by other
calls. Built so:

- **Records.** A mapping is a `Record` of 80 bytes in a kernel page of 50
  (96 bytes and 42 a page since ABI 3.6, when a record gained its unmap
  notice, `docs/ipc.md` decision 48),
  taken from the budget of the domain mapped into when the domain's pages of
  records are full, and given back when a page empties (`Pool`, in the
  domain). `domain.charged` is page tables plus pages of records. `MAP` and
  `MAP_INTO` answer `NO_MEMORY`, never `FULL`; a mapping that fails takes
  nothing. A program the kernel starts has its first page of records (for its
  image and stack) from its own budget: one page more than before.
- **Three rings.** Every record is on a circular list of its domain (walked
  by the domain's end), of its memory object (walked by `DESTROY` and by the
  last capability to device memory; the head is in the object), and of what
  it goes with: the capability it was mapped through (`MAP`, or `MAP_INTO`
  into the caller's own domain) or the capability it was derived from
  (`MAP_INTO` into another domain). The heads of the last are two a place of
  the derivation tree (`Global::heads`), so they follow a capability that
  moves without being touched. Nothing is ever searched for: `unmap_where`
  and `mapping_of` are gone.
- **Re-tying is constant.** Only the first record of a ring names the
  capability it belongs to. Deleting the capability a `MAP_INTO` was made
  from splices its ring into its parent's (or leaves it headless, to go with
  the domain): two records written, whatever the number (`hand_up`).
- **`DELETE` in steps.** The capability is marked being deleted
  (`cap::Table::deleting`): it stays in its slot, `get` refuses it
  (`Error::Deleting`, `GONE` to the caller), nothing is mapped through or
  derived from it. Then what stands in its way is unmapped (`blocking`: what
  its holder mapped through it; for the last usable capability to device
  memory, every mapping of the device), at most `UNMAP_BATCH` = 16 mappings a
  hold and none begun once `UNMAP_PAGES` = 512 pages are done; then it is
  removed as it always was (`delete_finish`), in a hold that does not depend
  on what it had mapped. Between holds the thread is `Work::Delete`,
  preemptible like a `REVOKE`. No cursor: a step looks at what is left, so
  another `DELETE` of the slot, a `REVOKE` that reaches it, the domain's end
  or a `DESTROY` takes the next. The owner's text allows `DELETE` to answer
  "in progress"; as built it does not return until the capability is gone,
  which keeps `user::delete` as it was. A thread stopped in the middle
  (`THREAD_STOP`, or a `DESTROY` of the budget that pays for the thread alone)
  leaves the capability being deleted, for the next `DELETE` of the slot or the
  domain's end. Nobody waits for that: a hold that leaves work first wakes the
  threads that wait for what only this capability let the domain do, and closes
  an endpoint that nobody else receives from (`tell_deleted`).
- **Who else changed.** A domain's end marks all its capabilities being
  deleted, removes at once those with nothing mapped, and leaves the rest to
  `free_domain_step`, which unmaps along the domain's ring within the same
  allowance and then deletes what is left; both a bounded number a hold
  (docs/revocation.md, "A domain's end"). `REVOKE` takes a mapping by a
  ring's head. `DESTROY` removes one mapping of the object a step, by the
  object's ring, and makes a capability dead in place whether or not it is
  being deleted.
- **`MOVE`.** A moved capability used to have its sender's mappings removed
  in the delivery, which one hold cannot do for any number of them, and a
  message delivery has no steps. Now the ring of what the sender mapped is
  spliced into the ring of what is derived from the capability
  (`leave_mapped`, constant): the mappings stay in the sender's domain and
  the receiver's `REVOKE` removes them. This changes what a program sees
  (ABI 3.0). **For the owner:** the alternative is to refuse `MOVE` of a
  capability with mappings (`FULL` or a new status), which keeps the old
  guarantee and makes the sender unmap first; it was not chosen because
  `MOVE` never gave the receiver the memory to itself (the sender may hold
  capabilities derived from it), so a receiver that cares already revokes.

Under `docs/queue.md` (a proposal, not built) these steps are requests like
any other: a step holds nothing between holds but the capability's mark.

Tests: `tests/records.rs` (proptest models of pools and rings against a
model, with full pages), `tests/mapping.rs` (the per-hold bounds counted in
shootdowns; `GONE` while being deleted; a second `DELETE` joining; a stopped
thread; hand-up in one hold; the budget's edge; `DESTROY` overtaking a
`DELETE`; a proptest of random `MAP`, `MAP_INTO`, `DERIVE`, `DELETE`,
`REVOKE`, `MOVE` and domain ends against a model of what each mapping goes
with), `tests/devices.rs`
(`the_last_capability_to_device_memory_with_many_mappings_goes_in_steps`),
`check_mappings` after every call of every host test (rings, pools, page
tables, heads and charges agree), four loom models (`DELETE` in steps
against `MAP`, against `REVOKE`, against the domain's end, against
`DESTROY`), the system-call fuzzer with three records a page and one mapping
a hold, and the `heap` program on both architectures (a domain mapped into
until its budget of 40 pages cannot pay, ended with every mapping; a
capability mapped 300 times, deleted).

### Measured at L2 step 1 (2026-12-15)

Master (`6f1b5df`) against step 1 with the x86-64 invalidation change,
alternating, new run second each time; medians of 5 (host IPC bench) and of 3
(`scale`, debug kernels, a busy Apple host). Ops/s a core at 1 / 8 cores.

| Measure | master | step 1 |
|---|---|---|
| `cargo bench ... ipc_round_trip`, ns (host, fake machine) | 232.4 | 233.7 (+0.6%) |
| `arm-hvf-8-scale` IPC round trip | 94467 / 57091 | 97828 / 56683 |
| `arm-hvf-8-scale` `ALLOCATE` 16 pages, own domain | 21888 / 2029 | 22556 / 2174 |
| `arm-hvf-8-scale` `ALLOCATE` 512 pages, own domain | 2362 / 638 | 2413 / 664 |
| `arm-hvf-8-scale` map and delete, own domain | 19415 / 1506 | 20097 / 1558 |
| `arm-hvf-8-scale` create, start and destroy a domain (1 core) | 932 | 887 (-4.8%) |
| `x86-usb-q35-8-scale` (TCG) IPC round trip | 936 / 1495 | 1042 / 1616 |
| `x86-usb-q35-8-scale` (TCG) `ALLOCATE` 16 pages, own domain | 334 / 25 | 481 / 199 |
| `x86-usb-q35-8-scale` (TCG) map and delete, own domain | 318 / 15 | 363 / 132 |

On Arm everything is inside the runs' spread except starting and destroying
a domain, about 5% slower: a started program is two more memory objects and
two more mappings. The x86-64 figures are QEMU's emulation, not hardware, and
are no timing reference; the large gain at 8 cores there was not explained
(the global linear entries are the likely cause, since they are the only
x86-only change) and has not been measured on a real machine. The cost the
change was expected to add, one load a kernel entry, does not show.

### Measured at L2 step 2 (2026-12-15)

Master (`fabd6a2`, step 1) against step 2, alternating, new run second each
time; medians of 5 (host IPC bench) and of 3 (`arm-hvf-8-scale`, debug
kernels, a busy Apple host). Ops/s a core at 1 / 8 cores.

| Measure | master | step 2 |
|---|---|---|
| `cargo bench ... ipc_round_trip`, ns (host, fake machine) | 231.2 (228.5 to 235.6) | 235.8 (231.9 to 237.1), +2.0% |
| IPC round trip | 94909 / 54863 | 92879 / 54559 |
| `ALLOCATE` 16 pages, own domain | 22449 / 2210 | 22852 / 2470 |
| `ALLOCATE` 512 pages, own domain | 2299 / 671 | 2555 / 662 |
| map and delete, own domain | 20107 / 1574 | 20495 / 1655 |
| map and delete, one domain | 20149 / 1252 | 20454 / 1350 |
| create, start and destroy a domain (1 core) | 878 | 898 |
| derive, send and revoke a session | 10215 / 824 | 10845 / 899 |

Map and delete is no slower with a record on three rings than with a slot of
an array (the array was searched at each unmap). The IPC path was not
touched; the host bench's 2% and the 1-core `scale` figure (-2.1%, two of
three runs) are at the edge of the runs' spread and were not explained. The
x86-64 figures under QEMU's emulation were not taken this time: they are no
timing reference (see step 1).

## 5. Capability spaces

See `docs/design-cap-table.md` (2026-12-27): what of this section no longer matches the code, and the smaller step
recommended first.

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

**Waiters and timer entries are of two kinds** (added 2026-12-16, for
`docs/queue.md` sections 11 and 19; that note is accepted, 2026-12-18, and this
paragraph binds L4 when stage Q3 is built). Stage Q3 of the queue parks
requests, so L4's lists must not be written for threads alone:

- A notification has two waiter lists, thread records and queue records,
  each resumable with a fixed number a hold. A signal serves the threads
  first. The link node (next, previous, mask) is one type, embedded in a
  thread record and in a queue's in-flight record.
- The timer tree takes entries of two kinds: a thread's and a queue's (one a
  queue, whatever its requests). A pass takes a fixed number, threads' first.
  A queue's entry is kept under its owner thread, one a thread a core,
  replaced by that thread's next (the queue note, section 11, second read
  of 2026-12-16): a queue that goes leaves its entry behind, and entries
  kept by queue would be as many as the queues a program makes and kills.
- A notification that an interrupt is bound to has no queue records (the
  queue's rule P8, owner decision 12i.3 of 2026-12-16): an interrupt's
  delivery walks thread waiters only, so its walk is L4's walk for threads
  and nothing more.
- A signal that readies queue records does so inside one shared section of
  the world lock (the queue note, section 11, steps 2 to 4), which exclusive
  holders wait for. L4's fixed number must bound that section, not only each
  hold in it: a resumable walk leaves the section between batches and looks
  the notification up again for the next. A queue's timer entry carries the
  queue's id and generation, as a thread's does today. Whatever form the
  entry takes in the tree, the expiry reads that id under the timer lock and
  reaches the queue only by looking it up inside a section; it never follows
  the node to the queue after the timer lock is let go.
- A budget has a list of half-made allocations and a list of those
  destroying it, through the same records, in place of the scans of every
  thread's `making` and `work`.
- "Before a thread is freed it is unlinked from every queue" holds for a
  queue's records and its timer entry too, before the queue is freed.
- The rows above that say "a bounded number a hold" count records as
  entries. By the queue's rules a thread brings at most one record of its
  live queue beside itself to any one object; dead queues' records are held
  to a fixed number an object by a count (the queue's rule P9, 64 today,
  open as its question 7). L4 names the number that replaces 64.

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
| L1 | Kernel memory grows from sandbox memory; one account (3) | **built** | budgets cover what they pay for |
| L2 | **built, all four steps; see 4.4.** List trees, stepped free and `MAP`, mapping records, page-table count, loader, heap and image limits (4) | L1; before locking stage 4, so that domain locks are written once, for the stepped form | **all of RAM usable** |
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
