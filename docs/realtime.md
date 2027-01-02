# Real-time scheduling

Status: stages 1 to 5 (section 5) are built: fixed priorities, bounded
paths, budgets and periods on scheduling contexts (7a, ABI 3.4), admission
with a split share (7b, ABI 3.5), and the deadline class with the driver band
(7c, ABI 5.0, approved by the owner 2026-12-30). Stages 5 and 6 follow the
owner's decision of 2026-12-15 (docs/review-2026-12-15.md 12a, decision 6;
12b, decisions 4 and 5; 12h): **deadline-scheduled reservations with a
utilisation test, plus a band of 16 fixed priorities for drivers**, in place
of fixed priority with budgets and response-time analysis. Each stage's
section (7a onwards) is written before its code; sections 8 to 10 are the
plan they follow, and say where a stage changed it.

## 1. Decisions

In force, with their dates:

1. **Thread attributes, domain ceiling** (2026-12-13, changed 2026-12-30).
   Each real-time thread runs on a scheduling context, named by a capability.
   Each domain has a ceiling, set by whoever created it: the highest level the
   domain can give its own threads. A thread serving a donating endpoint runs
   at its caller's level while it serves, above that ceiling if the caller is
   (section 9). A ceiling limits what a domain can set up itself, not what it
   can be lent.
   *Until 2026-12-30 it read:* "what its threads may use at most. A domain
   cannot give its threads more than its ceiling, so a sandbox cannot exceed
   what it was granted."
2. **Admission control** (2026-12-13). The kernel refuses a context that would
   overload a core. Every admitted thread is guaranteed its budget within each
   period, provided kernel paths are bounded (section 3).
3. **Reservations by deadline, and a driver band** (2026-12-15). A reservation
   is a budget every period. Among ready reservations the one with the
   earliest deadline runs. Admission is a utilisation test per core. Above the
   reservations is a small band of fixed priorities for drivers.
4. **A thread that uses up its budget waits for its next period** (2026-12-14).
   A supervisor may ask for a notification of the overrun.
5. **5% of each core is reserved** from real-time threads (2026-12-14):
   admission grants at most 95%, so best-effort programs, the shell among
   them, still run. The share is a boot setting.
6. **Budgets and donation come before any shared server takes untrusted
   callers** (2026-12-15).
7. Kept from the model of 2026-12-13: a context is bound to one thread and one
   core; no automatic migration of admitted threads; interrupts reach drivers
   as notifications; on `CALL` the caller's context is donated to a passive
   server and returned on `REPLY` (docs/ipc.md 4.6, with its home context and
   withdrawal rule).

Superseded on 2026-12-15:

| Earlier decision | Now |
|---|---|
| Fixed priority: the highest-priority ready thread runs, budgets cap each thread (2026-12-13, decision 3) | Holds only inside the driver band |
| Admission is a per-core response-time test, rate-monotonic analysis (2026-12-13; detail 4 of 2026-12-14, "over at most the 64 threads the kernel has") | A utilisation test, constant time at any number of threads |
| 256 priority levels (2026-12-14, detail 1) | A small band; how small is question 4. Stage 1's 256 levels stay in the code until stage 3 |
| "seL4 MCS-style scheduling" as the name of the model (ARCHITECTURE.md section 8, 2026-12-13) | Contexts as capabilities and donation are kept; fixed priority as the general policy is not |
| docs/limits.md section 7 and its question 3, which recommended a bound of N admitted contexts a core so that response-time analysis stays bounded | The test no longer iterates. Whether a count bound is still wanted for the queue is a detail of stage 3 |

## 2. Model

A core runs, in this order:

1. **The driver band.** Priorities 1 to N, higher first, first in first out
   within one. For threads that must run within microseconds of an interrupt.
   Each band context also has a budget and a period, so a driver that spins is
   stopped like anything else.
2. **Reservations.** Each is (budget Q, period T, core): the thread may run
   for Q in every T, and its deadline is the end of its current period. The
   ready reservation with the earliest deadline runs.
3. **Best effort.** Threads with no context, taking turns at a 10 ms slice in
   whatever the first two leave, which admission keeps at 5% or more.

A scheduling context is a kernel object paid for by a budget, named by a
capability, bound to one thread and one core, as stage 1 built it. It gains a
budget and a period, and its priority is either a band level or "none",
meaning a reservation.

CPU time is handed down the way memory is. A domain's ceiling is two numbers:
the highest band level its threads may use (0 for none, as today), and a
**share**, the sum of Q/T its contexts may hold, in parts per million of one
core. A parent gives a child domain a ceiling out of its own; the child's
share is taken from the parent's and comes back when the child ends. The root
task starts with every core's 95%.

Time is in nanoseconds of the kernel's clock on the context's core. On a
machine with unlike cores that is not one unit (ARCHITECTURE.md section 11);
the `user` library is the stable interface, so the unit can change with it.

## 3. What the guarantee depends on

Admission is only sound if the kernel's own delays are bounded:

1. Every system call finishes within a known bound or is preemptible at
   known points: revocation through the linked derivation tree, budget
   teardown in resumable steps, `ALLOCATE` clearing pages in bounded chunks.
2. Fair locks (ticket or queue) and a short global-lock path.
3. Bounded interrupt latency, measured on hardware, with a latency test in
   the matrix.
   The measurement is `docs/realtime-measurement.md`.
4. A tickless timer, programmed for the next budget or period event.

The frame allocator takes no lock (2026-12-14, `core/src/frames.rs`). One pass
of a search reads at most 64 words at each of its levels, 160 for 32 GiB and
512 for any size of memory. It is lock-free rather than wait-free: a pass is
repeated only when other cores' allocations and frees moved frames under it, so
a core's worst case under that contention is not bounded. Admission analysis
(stage 3) has to allow for it, or allocation has to stay out of the paths it
guarantees.

## Decisions on the details (owner, 2026-12-14)

Details 2 and 3 are decisions 4 and 5 of section 1. Details 1 and 4 are
superseded (section 1).

## 4. Order

Scheduling contexts with budgets and admission (stages 3 and 4) come before
IPC step 10 (donation, stage 5), and all three before any shared server takes
untrusted callers. The bounded-path work of section 3 continues beside them:
the admission test carries the longest kernel hold as a term (section 8), so
every hold still marked "remains" in section 7 costs admitted utilisation.

## 5. Stages

Each stage ends with the matrix passing and leaves programs that set nothing
behaving as before.

1. **Fixed priority (built).** Scheduling contexts that carry a priority and a
   core, the domain ceiling, preemption on wake with the cross-core interrupt.
2. **Bounded paths (built, section 7).** `ALLOCATE` in bounded steps, the
   other long holds listed, fair locks, a latency test in the matrix.
3. **Budgets and periods (section 7a).** A context carries Q and T. Time is
   charged to it at every switch. A thread out of budget waits for its next
   period, with an optional notification of the overrun; missed deadlines are
   counted. The timer is programmed for the next event and for nothing else.
   No stealing. The priorities are still stage 1's 256, and a context with no
   budget is still allowed, so this stage is still trust, but a thread that
   was given a budget no longer owns its core.
4. **Admission (section 7b).** The utilisation test of section 8 per core
   at `CONTEXT_SET`, refused with `NOT_ADMITTED`; a domain's share of CPU,
   split among its children by `DOMAIN_CEILING` and charged at
   `CONTEXT_BIND`.
5. **The deadline class and the driver band (section 7c).** Reservations
   queued by deadline; the band cut to 16 levels, every band context with a
   budget.
6. **Donation** (IPC step 10; designed in section 9, not built): a passive
   server runs on its caller's context, at its caller's deadline or level and
   on its caller's budget. Until then a server runs on its own context and a
   caller waits for it.

The order was 3 (budgets, deadlines and the band together), 4, 5 in the plan
of 2026-12-15; it is built in four steps so that each is small enough to
check, and the numbers above are the build order.

## 6. Stage 1 as built

**Priorities.** 0 is the best-effort band (`sched::BEST_EFFORT`); 1 to 256 are
the 256 real-time levels, higher running first. A thread with no context is
best-effort.

**Objects and calls** (version 1.6, `feature::PRIORITY`):

- `CREATE (budget, kind::CONTEXT)`: a scheduling context, with
  `rights::CONTROL`.
- `CONTEXT_SET (context, priority, core)` (36): priority 1 to 256, at most the
  caller's domain's ceiling; a core number, or `NONE` for the caller's core.
  Takes effect at once if the context is bound.
- `CONTEXT_BIND (context, thread)` (37), or `(context, NONE)` to unbind. One
  context to a thread and one thread to a context (`FULL` otherwise). Refused
  (`NOT_PERMITTED`) above the ceiling of the thread's domain.
- `DOMAIN_CEILING (domain, priority)` (38): at most the caller's own ceiling. A
  new domain's ceiling is 0, so a sandbox has no real-time priority until it is
  given one; the root task's is 256. Lowering it lowers the domain's threads at
  once.

A context's priority lasts as long as the context: when its last capability
goes, or its budget is destroyed, its thread is best-effort again. The thread
holds no reference to it, so whoever can delete the capabilities can take the
priority back.

**Scheduling.** A thread with a priority runs only on its context's core and is
never stolen. A core's queue is ordered by priority, first in first out within
one; best-effort entries are at the back, and only they are stolen. Equal
priorities take turns at the time slice. Each core records the priority it is
running, under its queue's lock; a push above it interrupts that core, itself
included, so a lower thread is preempted before it runs another instruction of
its program. The same-core fast path still hands over directly; if the partner
is lower than something queued, the core preempts it at once.

**Not yet.** No budgets: a real-time thread that does not block has its core to
itself, and there is no 5% reserve, so a ceiling above 0 is trust. The 256
levels become a band of N at stage 3 (section 10). A ceiling
lowered on a parent does not lower ceilings already given to its children. No
inheritance: kernel locks are held with interrupts masked, so no thread is
preempted holding one, but IPC to a lower-priority server can be delayed by
threads in between. A thread preempted by a higher one goes to the back of its
level.

## 7. Stage 2 as built

No call or ABI version changed.

**`ALLOCATE` in chunks** (`core/src/scheduler/allocate.rs`). The pages are taken
and zeroed 16 at a time (64 KiB; one under loom) with no lock held
(`docs/locking.md` 3.8); the global lock is taken to record each chunk, and
between chunks the core takes its interrupts (`After::Work`, as `DESTROY` and
`REVOKE` do). The whole cost is charged at the start, so a budget that cannot
pay is refused at once. No object or capability exists until the last page is
zeroed. A `DESTROY` of the budget waits for a core that is zeroing, at most one
chunk.
The allocation is dropped, its frames freed and its charge refunded, if:

| What happens half way | The call |
|---|---|
| the thread is stopped, or its domain ends | is never answered |
| the budget is being destroyed (a step of the `DESTROY` takes it) | `GONE` |
| the capability that named the budget leaves its slot (`REVOKE`, `DELETE`, a move) | `GONE` |
| memory runs out | `NO_MEMORY` |
| the table has filled by the end | `FULL` |

**Other changes.** Unmapping a range, and mapping one, has one memory barrier for
the range and not one a page. A hold of a `REVOKE` ends once it has unmapped 512
pages (before: 16 mappings of 512). `WRITE` copies its text under the global lock
and writes it out under a console lock of its own, which the kernel's log lines
also take. The locks were already fair (ticket locks, `core/src/sync.rs`).

### Every long hold

Interrupts are masked in all kernel code; "global" means the global lock is held,
which also stops every call that is not plain IPC on every core. Bounds are
counts from the fixed tables; no worst-case time has been measured on hardware.

Since stage 2 of docs/locking.md (section 4) "global" means the world lock held
exclusively; the holds below are unchanged. An exclusive entry waits for the
holds queued before it, as before, and for at most one shared section on each
core; a shared entry waits for at most one exclusive hold. No call enters shared
yet, so today the second wait is nothing and the first is what it was.

| Path | Lock | Bound of one hold | State |
|---|---|---|---|
| `ALLOCATE` | global | a record: no zeroing; the last makes the object. 16 pages are zeroed with no lock (before: 16 under it, and 512 before that), and at most 3 frames of the tree that lists them are taken with them, at any size (L2 step 3: up to 509 GiB an object). One that is refused half way has what it took left *being freed* (a constant, next rows) and frees it before it answers | fixed. Tests: `tests/large.rs` `an_allocation_dropped_half_way_is_freed_in_steps` |
| `REVOKE`, one hold | global | 16 capabilities deleted or mappings touched, and at most 512 pages unmapped in all: a mapping larger than what the hold has left, of memory or of a device, is unmapped in part from its end and found again by the next hold (before L2 step 3: under 1 024 pages, or one device mapping of 16 384); a shootdown a mapping. A mapping is found by a ring's head, not a search (L2 step 2). Since ABI 3.6 each mapping that is removed and has an unmap notice also signals its notification: one lock, and a wake-up for each thread that waits on it for those bits (at most 64, each found by a pass over the 64 thread slots), so at worst 16 such signals a hold | fixed (pages). Tests: `tests/large.rs` `a_map_into_answers_gone_whatever_goes_half_way` |
| `MAP`, `MAP_INTO`, one hold | global | at most 512 pages mapped, of memory or of a device, whatever the object's size, and the page tables they need (at most 3 new for 512 pages, 4 in the first hold); executable memory adds cache maintenance for those pages (2 MiB); the first hold writes one mapping record and links it into three rings, with at most one page taken from the budget for it. The caller is preemptible between holds, with the record saying how far it got. A mapping that cannot be finished is unmapped again by the caller, 512 pages a hold, before it answers | fixed (L2 step 3). Tests: `tests/large.rs` `a_large_object_is_mapped_in_bounded_steps`, `executable_memory_is_synchronised_as_it_is_mapped_in_steps`, `a_map_refused_half_way_unmaps_what_it_mapped`, `mapping_progress_agrees_with_a_model` |
| `DELETE` of one capability, one hold | global | at most 16 mappings touched (those made through it; for the last capability to device memory, those of the device anywhere), a shootdown each, and at most 512 pages unmapped or freed in all: a mapping larger than what is left is unmapped in part and found again by the next hold; once the capability is gone, the pages of a memory object of more than 512 pages that it was the last reference to are freed 512 a hold, by the same call (next row but one). Each mapping removed that has an unmap notice signals it, as in a `REVOKE` hold (ABI 3.6): at most 16 signals, each at most 64 wake-ups. Then what was derived from it is handed to its parent, at most 128 a hold (`DROP_STEP`), while it stays, being deleted; the last of these holds removes it. Whoever waits for what only it let the domain do is woken in the first hold, at most 64 threads, and if children are left the capability lets go of its object there and is dead in its slot (`make_dead_in_place`). That hold hands what `MAP_INTO` derived from it to its parent by a splice of two records. The caller is preemptible between holds | fixed (L2 steps 2 and 3; the children since K2 of docs/plan-more-programs.md). Tests: `tests/revoke.rs` `a_delete_hands_up_what_was_derived_in_steps`; `tests/mapping.rs` `deleting_a_capability_with_many_mappings_takes_bounded_steps`, `a_hold_ends_once_it_has_unmapped_its_pages`, `what_was_mapped_into_another_domain_is_handed_up_in_one_hold`; `tests/devices.rs` `the_last_capability_to_device_memory_with_many_mappings_goes_in_steps`; `tests/large.rs` `a_large_object_is_mapped_in_bounded_steps`, `deleting_the_last_capability_to_a_large_object_frees_it_in_bounded_steps` |
| A capability moved by a message (`MOVE`) | global | what its sender mapped through it is left to the capability by a splice of two records, whatever the number (before: every mapping unmapped in the delivery); at most 4 capabilities a message | fixed (L2 step 2). Test: `tests/mapping.rs` `what_was_mapped_through_a_moved_capability_goes_with_it` |
| A domain's end (`EXIT`, `DOMAIN_END`, a fault, a `DESTROY` step) | global | 64 threads; 64 capabilities marked being deleted; the endpoints only it receives from closed and the reply objects nobody else can use dropped, at most 64 of the two together and 64 threads woken by them (an endpoint that pagers name is among them, however many mappings the domain has and however many the pagers: it closes here, and the pagers are closed by the step below and later ones, at most 16 a hold, counted as its mappings); of the capabilities with nothing mapped through them at most 16 removed (`DROP_STEP`, which this hold shares with the step of freeing it that it ends with), freeing at most 512 pages of memory objects by that, and at most 128 capabilities derived from them handed to their parents (one with more keeps its place until a later step has handed up the rest), except capabilities to memory of more than 512 pages, which are left to the steps below so that this hold frees none of it; one log line; before any of that, for each DMA space and PCI function it is the last to hold (holders that are ending or doomed by a `DESTROY` that a live thread is doing do not count: one pass over the 64 threads for the roots, at most 16 ancestors looked up among them for each of 16 domains, then one pass over the 64 slots of each doomed domain, 960 reads in all, matched against the at most 64 objects the ending domain holds), a detach: at most `dma::SPACES` (8) of them, each a global context invalidation and a domain IOTLB invalidation with drain, each waited for by at most `POLLS` = 65 536 status reads inside the hold (for a trusted function, one command-register write); the lock order is unchanged (the IOMMU's own lock is taken inside the global one, as in the DMA row below); and one step of freeing it (next row) | mappings fixed (L2 step 2), large memory fixed (L2 step 3), the capabilities and their children fixed (in steps, docs/revocation.md). Tests: `tests/batches.rs` |
| A step of freeing an ended domain (the first in the hold that ends it; the rest by a thread of the domain the kernel makes, or by a `DESTROY` of its budget; docs/limits.md 4.3) | global | at most 16 mappings touched, along the domain's own ring, a shootdown each (and, ABI 3.6, the unmap notice of each that has one: a signal and at most 64 wake-ups), and at most 512 pages unmapped or freed in all (a mapping, or an object the domain held the last reference to, larger than what is left of that is taken up again by the next step); once no mapping is left, the capabilities that are left removed, at most 16, at most 128 of their children handed up and at most 512 pages of memory objects freed by that (with no steps before them, a hold could before remove every one of the table's and relink every child); then what the domain's budget has being freed, as far as the newest of that moment, 512 pages a step; then 2 048 page-table entries read and at most 131 tables freed; 64 threads looked at | fixed (L2 steps 1 to 3). Tests: `tests/ending.rs` `a_domain_with_many_tables_is_freed_in_steps_by_a_thread_of_its_own`, `tests/mapping.rs` `a_domain_with_many_mappings_ends_in_bounded_steps`, `tests/large.rs` `a_domain_holding_large_memory_ends_in_bounded_steps` |
| `DMA_MAP`, `DMA_UNMAP`, `DMA_ATTACH`, a PCI function, a window's memory or a DMA space going (ABI 3.3) | global, and inside it the IOMMU's own | docs/iommu.md 11.7: one window of at most 512 pages, 64 windows swept, at most 4 tables, and one or two invalidations, each waited for by at most 65 536 reads of a status word inside the hold. A space goes in steps of 512 pages, then 2 048 entries read and 128 tables freed | pages fixed; **the wait is a poll inside the hold**, instant under QEMU and not measured on hardware (docs/iommu.md 12.4). Tests: `tests/dma.rs` |
| A `DESTROY` step | global | one of: a domain's end; a thread stopped; an allocation dropped (513 frames, or a tree left being freed); a device or object destroyed (64 of the capabilities to it made dead, found by its own list; for I/O ports at most 16 domains' tables read and as many shootdowns; 64 wake-ups, 513 frames; a memory object of more than 512 pages is left being freed); 512 pages of one mapping unmapped, found by the object's ring, and if that was its last page and it has an unmap notice, one signal and at most 64 wake-ups (ABI 3.6); 512 pages of memory being freed, and at most 3 frames of its tree. Tests: `tests/mapping.rs` `destroying_a_budget_removes_every_mapping_of_its_memory_wherever_it_is`, `tests/large.rs` `destroying_a_budget_frees_its_large_memory_in_steps` | as its rows |
| `DESTROY` of what pays for the caller | global | the last of it in one go: about 17 objects, every capability to each (64 a step since K1, all the steps in this hold, each with its look at the threads and domains; together at most what the tables hold), and a domain's end, whose freeing is stepped as above (the last step finishes the `DESTROY`: the domain's own thread takes it, or a `DESTROY` by somebody else of a smaller budget that pays for the domain, which then has this hold) | remains |
| Releasing a memory object of at most 512 pages | global | 513 frames marked free, no zeroing. A hold that removes 16 mappings may release 16 such objects | small |
| Releasing a larger memory object (L2 step 3) | global or shared, and its budget's lock | its tree linked last on its budget's list of memory being freed: 4 words written, nothing allocated, nothing freed | constant |
| A step of freeing memory that is being freed (`Objects::free_step`; by the call that dropped it before it answers, a `DESTROY`, the steps of a domain's end, or an `ALLOCATE` its budget cannot pay otherwise, docs/limits.md 4.4 step 3) | global | at most 512 pages marked free, no zeroing, and the frames of the tree that listed them (at most 3, and the root with the last page); two holds of the budget's lock, a constant each, and one refund. The caller is preemptible between steps | fixed (L2 step 3). Tests: `tests/large.rs` `deleting_the_last_capability_to_a_large_object_frees_it_in_bounded_steps`, `memory_left_being_freed_by_a_stopped_thread_is_freed_by_the_next_allocate`; `tests/frames.rs` `a_large_tree_is_freed_in_steps_of_as_many_pages_as_asked` |
| Closing an endpoint, a notification or reply object going | global | 64 wake-ups. For an endpoint, also the fault handlers and pagers that name it, from its own two rings, at most 16 a hold (`HANDLER_BATCH`): a `DESTROY` closes the endpoint in the first and comes back for the rest; a `DELETE`, a `REVOKE` or a domain's end that is deleting the last capability that receives closes the pagers, counted as the mappings of that hold, before the capability goes (a domain's end closes the endpoint and wakes who is queued there first, whatever is left of the hold). Each handler looks at the faulted threads (64), each pager at its region's faults in flight. Tests: `tests/regions.rs` `pager_deleting_the_last_receive_closes_the_pagers_a_batch_a_hold`, `pager_destroying_an_endpoint_takes_a_step_for_each_batch_of_pagers` | small |
| `SPLIT`, `CREATE`, `THREAD_CREATE`, `DOMAIN_CREATE` | global | a few pages zeroed; tables of 64 and less searched | small |
| A domain's end that leaves contexts it set, held by others (ABI 5.0, `priority::return_share`) | global | every slot of every capability table looked at once, 1 024 places, and for each that names a context its object read, one of at most 4 kept records looked for, and written if the ended domain paid; before that, the records in the ended domain's 4 places are counted whole | small: 25 us to move 896 contexts to their new payer (measured on a host, release build, not on a machine) |
| `DEVICE_MEMORY`, `PORTS_CREATE`, port capabilities | global | 32 claims; on a PC the screen's hand-over fills and redraws the kernel's strip; a port bitmap and a shootdown | remains (screen) |
| Looking for faults nothing can answer (`settle`) | global | nothing unless a thread waits for a fault handler; then one search: one sweep of the 16 tables (1 024 places) and one of the 64 thread records, at most 65 536 matches of a capability against a waiting thread (each may compare two slots: a thread whose fault is to be delivered again counts at both its handlers, which the search reads, up to two for each such thread), and at most 17 passes over 64 faulted threads of 16 masks each, which read no table (estimates, from the code; not timed). `settle` searches again for each thread it finds lost, searches for another before each fault it delivers again, and delivering one searches at most once for each of its two handlers: no bound is proved on how often one thread is lost, so none on the sweeps of a hold; with 64 threads each lost once it is up to 256 sweeps (64 that find one, 64 that find no more, 128 for delivering), 262 144 places (estimate). A fault being taken that finds no handler is tried once more after what is lost has been moved, and one that finds no pager takes back those that have only to move and tries once more; they are of those 64, so this adds up to 5 sweeps (261, 267 264 places), and nothing to a fault that is delivered at the first try. A new pager (`redeliver_pager_waits`) does the latter for each waiter it cannot take, up to 2 sweeps more for each of them (128, if all 64 wait and none can be delivered). Before the tables were read once, one search alone could read about 1.1 M places at this size (estimate) | remains, smaller |
| Shootdown wait (pages or ports) | global | the other cores that are in a program leave it: one interrupt each. A core in the kernel is not waited for | small |
| Kernel log lines (a domain's end, an interrupt line freed) | global, console | a line, about 100 bytes: 9 ms at 115 200 baud; may first wait for each other core's `PRINT` and `CONSOLE_WRITE`. Since ABI 4.4 up to 8 bytes go first, that end the console program's line | remains |
| `PRINT` (was `WRITE` before 6.0) | console only (global for the copy) | 256 bytes: 22 ms at 115 200 baud (with a badge, up to about 270 bytes with the tag and the end of another program's open line: 23 to 24 ms), and on a PC the drawing of them. The writing core takes no interrupt meanwhile; an AArch64 port that never drains hangs it, and on a PC each byte gives up after 100 000 reads. Since ABI 4.4 up to 8 bytes go first, that end the console program's line | global fixed; the core remains |
| `CONSOLE_WRITE` (ABI 4.4) | the caller's table, then console if it is free | at most 16 bytes into the FIFO. No wait for the port or for the console lock: a call that finds it held takes nothing, so the table is held no longer than the writing of 16 bytes to the FIFO, and the console program is signalled once the lock is free (docs/locking.md) | small |
| The signal for it, and for a line the log cut | an interrupt line's, then its notification's | as a device's interrupt: the bits set and at most 64 wake-ups. Taken up by a core with nothing held, one load a turn when nothing is owed | small |
| Screen text (PC) | console | once for each program's `WRITE` and each line of the kernel's log, 5 lines of up to 256 cells are compared and those that changed are drawn, a scan line at a time, write-combining; a new line draws nothing by itself. One such picture took 13 to 27 ms on a runner (debug kernel, TCG, which does not show a real screen's cost); not yet measured on a machine. Boot and a crash clear the screen | remains |
| `ENTROPY_READ` when a reseed is due (the first read after an interval of 5 to 60 s; `docs/entropy-and-time.md` section 5) | none while the CPU is asked; then the entropy lock | with interrupts masked, in the reader's call: at most 64 `RDSEED` and 80 `RDRAND` attempts (on Arm 32 `RNDRRS` and 64 `RNDR`), then a few blocks hashed under the lock and 3 KiB of stack overwritten. Another program draining `RDSEED` forces the worst case, once an interval | small |
| The IPC path | the objects' | one message; 64 waiters woken by a signal or a close | small |
| A device interrupt's delivery | a line, a notification | 64 waiters | small |
| Deadlines falling due | one at a time | 64 entries, one after another before the core goes on; each one for a region fault also runs a `settle` (its row above) | small |
| Idle core finding nothing can run (`end_if_stuck`) | global | 64 threads, 32 lines; if stuck, every domain ended, which is the end of the run | small |
| Boot and the end of the run (`clear`, memory checks) | global | everything; no program runs | not a concern |

### Work of a hold, counted

The table above is read from the code. This one is counted by it: in the host tests the capability tables, the
threads' records, the derivation tree, the lists and queues, the objects and the locks count what is looked at
(`core/src/tally.rs`; in a kernel the counting functions are empty), and `core/src/tests/holds.rs` makes a bad state for each
row, takes one hold, and fails above the number here. Worse states that are known are named under the table. D and T are the sizes of the tables of domains and threads (16 and
64), S the slots of a capability table (64), L the 16 domains that a step of a `DESTROY` looks at, or D if that is less.
The tests run with 16 domains, with 64 (`--features domains-64`), and under Miri with 8 and 16 threads, and the formulas
fit all three. A hold that has D or T in its row grows with the tables: docs/plan-more-programs.md takes them
out one by one, before the tables grow. These are counts of steps, not times.

| Hold | Counted | At most | Now |
|---|---|---|---|
| The smallest: any call that is not plain IPC | locks taken after the world lock | D + 4 | 20 |
| | turns over threads (what is pending of faults, four times) | 4T + 6 | 260 |
| | turns over domains (before the mark of those that owe a shootdown: D, 16) | 0 | 0 |
| Destroying one object with one holder (before K1: D x S + 8, 1 025) | places read | 8 | 2 |
| Destroying an object that every table is full of capabilities to | places read | 68, whatever D | 65 |
| `DELETE` of a capability, whatever is derived from it | links | 2 × 128 + 24 | 260 |
| `REVOKE`, a hold that only closes what is to go (docs/revocation.md section 9), 6 cores | links, and marks made | 160c + 336 for c cores, whatever D | 1 202 |
| `REVOKE`, a hold that takes, C in one branch | links | C + 160c + 520 (C + 200 before it closed anything) | 1 104 for 960 |
| The end of a domain that paid for a context others hold | places | D x S + 6S + 8 | 1 415 |
| The end of a domain while a `DESTROY` ends others | places | (D - 3) x S + 7S + 8 | 1 288 |
| A step of a `DESTROY` that ends a domain, the others paid for 16 budgets down (before its pass: 7D, 112; before the mark: 4D + 16, 80) | turns over domains | 2D + L | 48 |
| | objects looked up (before: 34D, 516) | 17(L + 1), 289 | 275 |
| The same where nothing runs on the budget (before: 5D, 80; before the mark: 2D + 16, 48) | turns over domains | L, 16 | 16 |
| | objects looked up (before: 34D, 550) | 17(L + 1) + 9, 298 | 284 |
| A step of a `DESTROY` that finishes a larger one, whose caller ended, 16 budgets in all | turns over threads | 14T + 24, however many budgets | 913 |
| | turns over domains (before the mark, one more for each budget that goes: 18D + 1, 289) | D + 1 | 17 |
| | objects looked up | 740, whatever D | 729 |
| Every thread's own fault handler goes at once; the domain's does not receive | places | 2T x D x S | 129 025 |
| Any such call while a fault waits at a handler that does not receive, every table full of capabilities to receive | places | D x S + 8 | 1 025 |
| | turns over threads | (D - 2) x S x T + 24T | 57 928 |
| The end of a domain with every thread, all waiting | threads | 3T x T + 33T | 14 388 |
| The same, all runnable | threads | 3T x T + 27T | 14 011 |
| | run queue entries | T(T - 1) / 2 | 2 016 |
| Destroying a notification or an endpoint every thread waits at | threads woken | T - 1 | 63 |
| | run queue entries | (T - 1)(T - 2) / 2 + 8 | 1 955, 1 959 |
| New numbers for a context (`CONTEXT_SET`; before, every domain's places: 4D, 64) | links, the records of waiting numbers looked at to forget the old one | 4, whatever D | 4 |
| A new ceiling for a domain with every thread, each on a context and runnable, no loans | threads | 10T + 8 | 641 |
| | run queue entries | 3(T - 1)(T - 1) | 11 781 |
| A message that moves four notifications away, nobody waiting on them | threads | 4T + 8 | 264 |
| The same, every other thread of the domain waiting on one of them (before 2027-01-02 they were not looked at) | threads | 27T | 1 710 |
| A server on a donating endpoint receives again (the path of a message, no world lock) | threads | T + 14 | 78 |
| A signal for W waiters behind I others (no world lock) | threads | 2IW + 9W + 6 | 2 278 |
| Every thread due back from its period at once, interrupts off | threads | 4T | 253 |
| | run queue entries | (T - 1)(T - 2) | 3 906 |
| Into a full run queue, or timer queue | entries | 2T | 125, 127 |

**Known and not in the table:**

- *More searches in one hold.* The row of lost handlers makes two searches a thread, 126 in all. The table of long holds above gives
  a worse case by reading the code, up to 261 searches and 267 264 places with 16 domains, and no bound on them is proved. No
  test makes that state. Step K3 of the plan is for it.
- *Shootdowns.* The rows of turns over domains hold for the states of their tests, in which almost nothing is mapped. A hold takes
  one turn more for each domain it unmapped something from, at most one for each mapping it removes, and makes a shootdown there.
- *Run queues.* The tests put every runnable thread in one queue. In a kernel a thread that ends, or is placed anew, is looked
  for in the queue of every core; the entries are the same, and each queue that is not empty is one more lock.
  The row of a signal counts its waiters and not the run queue.
- *A new ceiling with chains of loans*: up to 64 x 64 by the code, not made.

The end of a domain with many threads was not known to be quadratic: each thread that goes looks at every other, for
the calls it took, for who owes its account time, and for who waits for it to stop.

What remains large needs more than a small change: the console needs a
transmit interrupt and a buffer. A domain's end, large mappings and the children
of a deleted capability were on this list: they are in steps now, with a domain
half gone, a mapping half made and a capability that is being deleted
(docs/limits.md 4.4 steps 1 to 3).

Since L2 step 3 no hold's bound depends on the size of a memory object or of
a mapping: every path that maps, unmaps, synchronises or frees pages does at
most 512 of them in a hold, and the caller, or a thread of an ending domain,
comes back for the rest. What a size still costs is the number of holds,
which the caller pays in its own time and can be preempted in.

### Latency

The `threads` program (`user/src/latency.rs`) puts a thread at priority 5 and one
at priority 1 on the first core. The higher sleeps about 2 ms, 50 times, and
measures how long after its time it ran; the lower meanwhile allocates 512
pages, maps and deletes them, derives and revokes copies, and now and then
destroys a budget with a domain in it. The matrix requires 40 of the 50 within
100 ms. Measured under HVF on an Apple core, three runs of the same program on
the kernel before and after, late by (lowest to highest of the three) in
microseconds:

| Machine | median before / after | 90th percentile before / after | worst before / after |
|---|---|---|---|
| 1 core | 50-135 / 12-40 | 191-309 / 39-146 | 261-557 / 79-254 |
| 4 cores | 73-100 / 30-221 | 282-416 / 102-2956 | 441-586 / 424-6644 |
| 8 cores | 61-123 / 36-112 | 312-539 / 125-2165 | 879-2643 / 440-36256 |
| 4 cores, release | 103-135 / 7-14 | 239-342 / 22-135 | 304-512 / 179-406 |

The third run after had slow cases on 4 and 8 cores; five more runs on 8 cores,
alternating with the kernel before, gave medians of 35-38 (before: 59-97) and
worst cases of 385-3 908 (before: 439-1 692), so they look like the host and not
the kernel, which is not proved. Zeroing 2 MiB takes about 0.3 ms on this
hardware, so the old hold was short here too; what changed is its bound, from
2 MiB to 64 KiB, which matters on slower memory. Under TCG a debug kernel is late
by milliseconds, and sometimes tens, both before and after. In a debug kernel the
steps cost something: under HVF an `ALLOCATE` of 512 pages took about 1.1 ms
against 0.3 ms before; in a release kernel, about 0.3 ms both.

## 7a. Stage 3: budgets and periods (as built)

ABI 3.4, `feature::BUDGETS` (3.3 is the DMA calls, added at the same time). Nothing an earlier program does changes meaning.

**The calls.**

- `CONTEXT_SET (context, priority, core, budget, period)`: the two new words
  are nanoseconds. Both 0 is "no budget", stage 1's context, which stays
  until stage 5 requires one (7c does). Otherwise the period is 1 ms to 1 s and the
  budget 10 us to the period (`sched::PERIOD_MIN_NS`, `PERIOD_MAX_NS`,
  `BUDGET_MIN_NS`), else `INVALID`.
- `CONTEXT_NOTIFY (context, notification, bits)` (43): each overrun of the
  context signals `bits`; `NONE` as the notification takes the binding away.
  `CONTROL` on the context, `SIGNAL` on the notification, a badge limits the
  bits, as `INTERRUPT_BIND`. The context must be bound (`INVALID` if not) and
  the binding ends when it is unbound; while it lasts it holds a reference to
  the notification, and destroying the notification ends it.
- `CONTEXT_INFO (context)` (44) answers `(overruns, misses, used ns, periods,
  budget, period, left)`. `CONTROL` is not needed: any capability to it
  reads. The four totals count from the binding and read 0 while the context
  is unbound.

**The account.** A context with a budget has an account (`core/src/reserve.rs`,
no lock or machine in it): Q, T, what is left of this period (q), when the
period ends (d), and four totals. Its rule is the band's of section 8, a
fixed grid:

- The grid starts when the context is first given a budget: d = now + T,
  q = Q.
- Running costs q the time run, measured by the clock at every switch and
  trap (the same reads `docs/metrics.md` already makes), kernel time on the
  thread's behalf included.
- At d a new period begins: d = d + T, q = Q; what was left is lost. This is
  done when the account is next looked at (a charge, a wake, the
  replenishment), for as many periods as have gone by.
- At q = 0 before d the thread is **throttled**: taken off its core, on no
  queue, until d, even if the core idles. That is one **overrun**: counted,
  and signalled if a notification is bound.
- A **miss** is a period that ends with q left although the thread wanted
  the CPU for all of it (it was queued or running from the period's start to
  its end). Without admission (stage 4) a miss says only that the core was
  given more than it has; after it, that the kernel broke a promise.
- A change of Q or T takes effect at the next period, except that what is
  left is cut to the new Q at once. Unbinding a context gives up what is
  left of a period it used any of: the object remembers only when that
  period ends, and bound again before then it starts spent and is put back
  at that time, the grid going on from there. Bound after it, or never used,
  it starts a new grid with a full budget. So no sequence of `CONTEXT_SET`
  and `CONTEXT_BIND` gives a thread more than Q in a period of a context.
  (Two contexts bound in turn give the sum of both; admission counts every
  context that has a budget, bound or not, for that reason.) Taking the
  budget away (both words 0) and giving one again starts a new grid at once:
  that is a new reservation, which stage 4 will have to admit again.
- A thread cannot always be stopped the moment its budget ends (it was in
  the kernel, or the interrupt was late). What it runs beyond its budget is
  **owed** and taken from the periods that follow, whether it ran on inside
  the period or past its end (owner, 2026-12-16, review 12h decision 1;
  as first built only time past the period's end was). So over any stretch
  a context gets Q a period and at most one lateness more, and its long-run
  rate is exactly Q/T. A period that begins with nothing left, because all
  of its budget went to the debt, leaves the thread set aside for another.
  Unbinding keeps the debt as whole periods the context stays spent for,
  rounded up. (A thread that ran through whole periods without a charge,
  which takes a core that could not be interrupted for longer than a
  period, loses those periods' budgets and owes all of it: never the better
  for it.)

**Where it is kept.** The account is the context's, but it is charged by a
core that holds no world lock, so while the context is bound it lives in a
table of the scheduler's, one entry a thread slot under a lock of its own
(`rank::ACCOUNT`, between a thread's and the timer queue's). The context
object holds Q, T and the end of the period it was unbound in, nothing more:
an object is 48 bytes at most, which is why the totals do not outlive the
binding. One word of the scheduler has a bit a thread slot, "has a budget",
so a thread without one costs the charging path one load. The overrun
notification's slot is under a second lock a thread slot (`rank::OVERRUN`,
beside an interrupt line's, below every IPC object), so that signalling it
takes the locks the delivery of an interrupt takes. A wake-up that finds its
thread out of budget holds locks above those; it only marks the overrun, and
the next core through `replenish` or `yielded`, which hold nothing, signals
it.

**What the core does** (`kernel/src/process.rs`; the decisions are
`Scheduler::charge`, `yielded`, `replenish`, which the host tests drive):

- Wherever CPU time is counted for a thread it is charged to its account:
  `charge(thread, now, ns)` answers when the thread's next budget event is,
  the earlier of now + q and d.
- The timer is set for the earliest of: that event; the first wait deadline
  on the core; the first replenishment on the core; and the end of the 10 ms
  slice **only if something else is queued on the core**. A thread alone on
  its core, with no budget, runs with no timer set. A core that pushes work
  onto a busy core whose queue was empty interrupts it, so that it starts a
  slice; the same core pushing to itself sees its queue when it next runs a
  program.
- A thread whose event has come is interrupted by that timer like any
  preempted thread. A core that gives a thread up asks `yielded`: on its own
  queue, on another core's, or throttled. Throttled threads are a bit each
  in one word and a time in their account; each core has the time of its
  first replenishment in an atomic, and `replenish` puts back those whose
  time has come. A wake of a thread whose account is spent throttles it
  there, and interrupts the context's core if that brings its first
  replenishment forward. The core that sets a thread aside writes its bit
  and then the time; the core that replenishes clears the time and then
  reads the bits. All four are sequentially consistent, so one of the two
  always sees the other (with weaker orderings the model checker found the
  thread set aside for good).
- An account says "set aside" until the thread is queued again, by a
  replenishment, an unbind or a new budget, and not merely until its next
  period has begun. As first built, anything that brought the account up
  to date ended it, and `CONTEXT_INFO` does that: read after the period's
  end and before the thread's core had replenished, it left a thread that
  no path would queue again. The hosted matrix found it as a hang (four
  machines of sixty, 2026-12-16), where before stage 3 an idle core would
  have had nothing to steal either: the thread was on no queue. Tests:
  `looking_at_an_account_after_its_period_ended_does_not_lose_the_thread_set_aside`
  and the two beside it.
- A direct switch (the IPC fast path) charges the caller and asks for the
  partner's event; the timer is written only if the earliest time changed,
  so two best-effort partners, or two threads on one account, still write no
  timer. A partner with a budget of its own costs one timer write.

**No stealing.** A core takes work from its own queue only (owner,
2026-12-13: threads move between cores only on request). What moves a
thread: binding a context, which names a core, and a thread unbound stays
where its context had it. What places one: a new domain's first thread goes
to core `domain mod cores`, as before, and `THREAD_START` puts a thread
with no context on the next core in turn (a count in the kernel), where it
went to the caller's core and was stolen from there. That is placement once,
not balancing: an idle core beside a busy one stays idle.

**Bounds** (section 7's table gains these; none takes the world lock):

| Path | Lock | Bound of one hold |
|---|---|---|
| A charge | one account | constant (periods gone by unseen are counted by a division, not a loop) |
| A replenishment event | one thread and its account at a time | constant a hold; `MAX_THREADS` (64) threads looked at, one after another, interrupts off |
| An overrun's signal | the context's notification lock, a notification | 64 waiters, as an interrupt's delivery |


**What a budget does not yet give.** No admission: budgets on one core may
add up to more than the core, and then periods are missed. A context with a
priority and no budget is still stage 1's: its thread can keep its core.
Best-effort threads get what is left, which may be nothing. `user`'s lock
(section 9) is unchanged: a thread waiting for a lock a throttled thread
holds waits out the holder's period.

**Tests.** `tests/reserve.rs`: the account against a model that steps a
clock one tick at a time (proptest: every field and total after every
operation, and that no period sees more than Q run), late charges, the miss
rule, the unbind rule. `tests/budget_time.rs`: the scheduler's side
(throttle and replenish, a miss, a wake while spent and its signal, what
ends a budget while its thread is set aside, a stop while set aside, unbind
and bind again within a period, a new budget, a move to another core while
set aside, what the calls refuse, a destroyed notification, `end_if_stuck`
not ending a machine that only waits for a period, `THREAD_START` taking the
cores in turn). `tests/queue.rs`: the queues without stealing, against a
model. Loom: a replenishment against a wake out of budget, and against an
unbind; a push against a busy core's look at its empty queue; each core
taking only its own work. Matrix (`user/src/reserve.rs`, run by `threads`):
a spinning thread with a budget of 2 ms in 20 ms, above a second thread on
its core, which runs only if the first is set aside; three overruns waited
for one after another on the context's notification; the counters agree.
Counters and order only, no times.

**Not measured.** The cost of a charge on the IPC paths in the real kernel,
and the timer writes a second with and without the slice.

## 7b. Stage 4: admission (as built)

ABI 3.5, `feature::ADMISSION`, a new status `NOT_ADMITTED` (12).

**What is admitted, and when.** Every context that has a budget is counted
on the core it names, bound or not, from the `CONTEXT_SET` that gave it the
budget until the budget is taken away or the context goes (its last
capability, or the budget that paid for it). So binding, unbinding and
moving threads between admitted contexts never changes what a core has
promised, and two contexts bound in turn cannot take more than was
admitted. `CONTEXT_SET` that changes the budget, the period or the core
takes the old numbers out and tests the new; refused, it answers
`NOT_ADMITTED` and the context is as it was. The test is section 8's, with
the corrected arithmetic of `core/src/admit.rs`. Until stage 5 every
context has one of stage 1's priorities, so every one is counted as a band
context: the rates must fit in the core less the reserve, and two of every
budget and a hold a context and one more must fit in the shortest period on
the core. A core's sums are under one lock of its own, taken alone under
the world lock (`rank::LOAD`); nothing reads them on a fast path.

**L** is `Limits::hold`, set once at boot (`Scheduler::set_hold`; the kernel
passes `process::HOLD_NS`, 100 us: there is no boot command line yet, so
"boot setting" is that constant). It does not cover the holds section 7
marks "remains": the console's 22 ms for a `PRINT` (23 to 24 ms with a badge) and 9 ms for a kernel log
line, `settle`, a `DESTROY` of what pays for the caller. A core that runs one of those while it holds admitted
contexts breaks their promise. **Console writes are not kept off such
cores by the kernel.** Refusing `WRITE` there would take the diagnostics of
every program that shares the core, and moving the writer is the migration
the owner ruled out. What is done instead: each `WRITE` and each kernel log
line on a core that holds an admitted context is counted
(`console_on_reserved`, a core's count in the metrics pages, printed at the
end of the run when not zero), and the rule is stated here: until the
console has a buffer and a transmit interrupt, put reservations on cores
whose threads do not write, and read that count as "promises that may have
been broken".

**The share** (owner, 2026-12-16, review 12h decision 3). A domain has a
share of CPU in parts per million of one core (`sched::SHARE_WHOLE` is one
core; a domain the kernel starts has one a core of the machine). It is
spent two ways, and both are refused with `NOT_ADMITTED` beyond what is
left:

- `CONTEXT_SET` takes what the context counts for from the share of the
  caller's domain, until the context goes (7c, since ABI 5.0; as built in stage 4
  it was `CONTEXT_BIND` that took Q/T from the bound thread's domain, for as
  long as the binding lasted).
- `DOMAIN_CEILING (domain, level, share)` gives the child that much of the
  caller's own share: a split, taken from the giver while the child lives
  and returned when the child's domain ends, or when the giver lowers it
  (which is refused below what the child has spent). Only the domain that
  gave a child its share may change it; another holder of the capability
  may change the level and must pass the share as it is.

A new domain's share is 0: it can set no context until it is given one. If
the giver ends first the child keeps what it has, and the giver's own giver
is the child's from then on: it may change the child's share, if it holds a
capability to the domain with `CONTROL`, and has it back when the child ends (ABI 5.0; before, that part was lost). The share limits
what a domain's threads may be promised in total, over all cores; the
per-core test limits what a core promises. Both must hold.

**Bounds.** `CONTEXT_SET`, `CONTEXT_BIND` and `DOMAIN_CEILING` hold the
world lock as before; admission adds a constant (ten buckets summed). A
domain's end adds one pass over the 64 domain slots, to forget it as a
giver.

**What stage 4 does not give.** The test promises deadlines to the classes
of section 8, and the kernel still runs stage 1's priorities: a context
with a budget is throttled and counted, but which of two ready contexts
runs is by priority, not by deadline, and a context with a priority and no
budget is still admitted to anything, counted nowhere, and can keep its
core. Stage 5 (7c) closes both.

**Tests.** `tests/admit.rs`: the arithmetic against the one-core simulator
(section 8). `tests/admission.rs`: what `CONTEXT_SET` admits and refuses on
a core and that a refusal changes nothing; what goes with a context, a
budget taken away, a move to another core; the share: given, split, spent
at bind, refused, returned at a child's end and at an unbind, a giver that
ends first; and a proptest of random calls against a model that adds every
core's contexts and every domain's share up from nothing. No new loom
model: every path here holds the world lock exclusively and nothing reads
the sums without it. Matrix (`user/src/reserve.rs`): a second budget the
core cannot keep is refused with `NOT_ADMITTED` and the first goes on.

## 7c. Stage 5: the deadline class and the band (as built)

ABI 5.0 (**approved by the owner 2026-12-30**; `abi/CHANGELOG.md`),
`feature::DEADLINE`.

**No machine with more than 4 cores has run this stage.** The 8-core `scale`
boots run on Ubicloud, which is switched off, and the owner allowed the merge
without them (2026-12-30).

**Two kinds of context, one call.** `CONTEXT_SET (context, level, core,
budget, period)`. Every context that is set has a budget and a period;
without them it is refused (`INVALID`). Level 1 to 16
(`sched::LEVELS`) makes a **band context**; level 0 makes a
**reservation**. Levels above 16 are refused (`INVALID`), by
`CONTEXT_SET` and by `DOMAIN_CEILING`. A domain the kernel starts has
ceiling 16.

**Who pays (decided 2026-12-30: it changes owner decision 12h.3, which
charged the share at `CONTEXT_BIND`).** `CONTEXT_SET` takes from the
share of the *caller's* domain what the context's core counts for it (Q/T
for a band context, (Q + L)/T for a reservation, so that the share bounds
what it can take of the cores),
and it stays taken until the context goes, bound or not. `CONTEXT_BIND`
takes nothing. Without this a domain with a tenth of a core could set
several contexts of a tenth, bind them in turn and run them all, and fill
the cores' admission with contexts it never bound.

- *A second holder sets it:* the caller pays the new numbers, and whoever
  paid before is free of it (at the zero-lag time, below). The same numbers
  set by another domain change the payer too, so a domain with no share
  cannot set a context it was given; it can bind it.
- *A context passed to another domain* stays paid by the domain that set it:
  a giver goes on paying for a context it passed on until its last holder
  deletes it, or the budget that paid for the object is destroyed.
- *The paying domain ends:* what it was given goes back to its giver, as
  before, and the contexts it set that others still hold are the giver's to
  pay, out of what came back. What it gave to domains that outlive it
  stays given, now by its giver. With no giver, nobody's share is taken or
  returned. (The kernel finds them by one pass over the capability
  tables as the domain ends.)
- *A share is lowered:* never below what is taken (what is set, what is
  still leaving and what was given on): `NOT_ADMITTED`.

So a sandbox, whose share is 0, can set nothing. A share is guaranteed CPU
with any ceiling, 0 included. A reservation is above no ceiling. A band
context whose level a lowered ceiling cuts to 0 runs as best effort, still
with its budget; it does not become a reservation.

**The zero-lag time.** A context that has had more of its period than its
rate gives by now is ahead: it has had what a supply at Q/T would have given
it by d - left*T/Q (d if the budget is used up). Until then its rate is not
free:

- *Deleted* (or its budget destroyed): its core and its payer's share count
  it until then. An unbound context has no account, so the end of the period
  it used any budget in stands for the time. A debt carried past the period
  is not added: it is time already had.
- *Given new numbers, a new core or the other class:* the old rate is
  counted until then on the old core, beside the new, and the new period
  starts then: at once for a context that is not ahead. Until then the
  thread waits. On the same core the core and the share count the larger of
  the old and the new, term by term, since the context never has both: a
  running context can lower its rate at the same period (a shorter period,
  or one the core counts in another bucket, can be refused). Numbers that are replaced
  before their first period began have had nothing: they go at once, and
  only what ran stays, once, however often a context is changed (but see the
  places below). A core's and
  a domain's sum hold what is leaving in two parts, one with a fixed time and one gathering behind it, so nothing is
  counted longer than two periods of the longest, and the bound does not
  grow with the number of changes.
- *Unbound from a running thread:* the time its core has not charged is not
  known, so the budget of the period is taken as used up.
- *Changed while its thread runs on another core:* the same, until that core
  charges it, which it does at once, being told to look again; then the
  zero-lag time is exact. The counted old rate keeps the period's end.

The counting errs towards refusing: a change can be refused `NOT_ADMITTED`
only because an old rate still counts (a move needs both rates, each on its
core, and a payer that changes pays beside the old one), and be admitted
later.

To take the old numbers out of the larger-of count again, the kernel keeps
what ran in a record. Each domain has 4 places for these (64 in all,
`priority::KEPT`), and a record takes one of the domain that pays for the
context. A domain that has used its own has the whole old rate counted
beside the new until its time, which refuses more, never less, and there a
change can be refused, a lowering too. A context that is deleted frees its
place. When a paying domain ends, its records move with their contexts to
free places of its giver; where the giver has none, what a record held is
counted whole until its time, and then the core and the giver's share can
refuse for that time what they would else admit, to other domains on that
core too. Apart from that, a domain that has used its places costs only
itself.

**Order on a core.** The band by level, then reservations by deadline
(earliest first), then best effort; first in first out among equals,
which take turns at the 10 ms slice. A push of something greater than what
a core runs interrupts it, as in stage 1: an earlier deadline preempts a
later one. A queue entry carries one number (`queue::Rank`) that says all
of this; a core's queue is one ring sorted by it, and the core records the
rank it runs.

**Nothing is stolen.** Stage 3 removed stealing altogether, so there is no
stealing to keep to best effort.

**The wake rule** (`core/src/reserve.rs`, section 8's constant bandwidth
server) applies to a reservation when its thread becomes ready after
waiting, whether it is queued or handed a core directly by its caller.
First the periods that ended are rolled over (on 7a's grid, which pays
debts). Then, if what is left is more than the rate allows
(`left * T > (d - now) * Q`), a new period starts: d = now + T, left = Q.
Else it goes on with what is left and d. A thread that slept past its
deadline is therefore due a period from its wake. The one difference from
section 8's wording: if the period it wakes in is paying for an overrun,
and what that leaves is within the rate, it keeps the grid's deadline, which
is the earlier one, and does not get the debt back.

`CONTEXT_SET` does not use it: a change starts a period at the zero-lag
time, above, for both classes. A band context otherwise keeps 7a's fixed
grid. Throttling, payback, the unbind rule and the counting of misses are
7a's.

**The key follows the account.** The scheduler keeps each thread's current
deadline in one word, written under the account's lock whenever the
account changes. A core ranks what it holds by it before each run, so a
thread whose period rolled over while it ran gives way to an earlier
deadline. A queued entry keeps the deadline it was pushed with; if that
period ends while it still waits (which admission is there to prevent), it
runs early once and is ranked anew.

**Admission** is 7b's with the two classes told apart: a reservation is
counted as `Class::Reservation`, a band context as `Class::Band`
(`core/src/admit.rs`, unchanged).

**Bounds.** A core's queue holds at most `MAX_THREADS` (64) entries, one a
thread slot. A push looks at no more than 64 entries to drop a stale one of
the same slot and moves no more than 64 to put the new one in its place;
taking the next entry is constant; taking a named thread out looks at each
core's queue, at most 64 entries each. Nothing is added to what is done
under the world lock. The ring is bounded by a constant, so section 10's
N lists and bitmap were not needed.

**Not covered**, beside what section 8 lists:

- The counter of missed periods omits every period in which the thread
  waited at any moment, however briefly, and the one in which it was bound;
  periods while unbound are not counted at all. A thread that waits once a
  period and then gets too little is not seen by it. The simulator checks
  each job's own deadline instead.
- A thread blocked and woken before its core parked it counts as never
  having waited.
- `user`'s lock (section 9) is unchanged, and no server inherits a
  deadline until donation (stage 6).

**For stage 6.** The account and the published deadline are indexed by the
slot of the thread that runs on the context. Donation moves a context to
another thread, so it needs one indirection (which account a thread runs
on) rather than a move of the account. The queue needs nothing: a server
running on a donated context is ranked by that account.

**Tests.** `tests/queue.rs`: the ranks, against a model. `tests/reserve.rs`:
the wake rule against the tick model. `tests/deadline.rs`: the calls; and a
simulator of one core that drives the real scheduler and queues, in which no
admitted set of band contexts and reservations, sleeping and waking at
random, misses a period by the counter or a job's own deadline; directed
cases that fail if the order or the wake rule is wrong, or if a context
that ran ahead is replaced, moved or given new numbers too soon.
`tests/review.rs` and `tests/admission.rs`: unbinding a running thread, who
pays, and the words that must be 0. Loom: a replenishment of a reservation against a wake and
against an unbind. Matrix (`user/src/deadline.rs`, run by `threads`): two
reservations and a band thread that spins, on one core; no period is missed.

## 8. Reservations in detail (proposal)

**State.** A reservation has a remaining budget q and a deadline d.

**Waking.** When its thread becomes ready: if d has passed, or what is left
is more than its rate allows (q / (d - now) > Q / T), it starts a new period:
d = now + T, q = Q. Otherwise it goes on with the q and d it has. This is the
rule of the constant bandwidth server, as Linux's deadline scheduler states
it [1]. It stops a thread that sleeps most of its period from waking late
and running its whole budget against a deadline that is nearly due.

**Running.** The running thread's q falls by the time it runs, measured by
the cycle counter at every switch, which the counters of docs/metrics.md
already do for each thread. Time in the kernel on a thread's behalf is its
own. A reservation is preempted by a band thread, or by a reservation that
becomes ready with an earlier deadline, through stage 1's push-and-interrupt.

**Replenishment and overrun.** At q = 0 the thread is throttled: it does not
run, even on an idle core, until d. Then d = d + T and q = Q (decision 4).
The overrun is counted for the context and, if a supervisor bound a
notification to it, signalled. Unused budget is lost at the end of the
period; idle time goes to best effort. No reclaiming of unused budget in the
first version (Linux has it as an option, GRUB [1]).

**A missed deadline** is a different event: a reservation that has been ready
since its period began reaches d with q left. That means the kernel broke its
promise (a hold longer
than the test assumed, or a wrong test). It is counted per core and logged,
and the matrix fails on it.

**The band.** A band context's budget is set back to Q every T, on a fixed
grid from when it was admitted; that is the simplest rule. Its cost is that a
thread can spend one budget at the end of a period and the next at once, so
in a short stretch the band can take twice its budgets, and the test below
counts 2B. Out of budget, a band thread waits like a reservation.

**Limits on the numbers.** Every period is at least 1 ms and at most 1 s; Q
is at least 10 µs and at most T (`abi::sched`, as built in 7a).

**Admission, per core** (corrected 2026-12-15 after the check the first
version asked for, and again on 2026-12-16 for the owner's decision that an
overrun is paid back; the arithmetic is `core/src/admit.rs`, used by
`CONTEXT_SET` since stage 4, section 7b). L is the longest time a core runs
without being able to switch threads: a kernel hold, and the wait for a lock
another core holds, since interrupts are off for both (a boot setting,
100 us unless set; see 7b for what it does not cover). With

- U the sum of (Q + L)/T over the core's reservations and of Q/T over its
  band contexts,
- B the sum of Q over its band contexts, and n how many there are,
- F the shortest period of a reservation on the core,

a new or changed context is admitted if afterwards

    U + (2B + (n + 1)·L) / F  <=  1 - reserve          (reserve = 0.05)
    2B + (n + 1)·L            <=  the shortest period of a band context

(the second term of the first line only if the core has a reservation), else
refused; a context that goes gives its share back. The kernel keeps U in
parts per million, rounded up a context, and B in nanoseconds; the shortest
periods are counts in ten buckets of a factor of two from 1 ms, the floor of
the lowest bucket in use standing for the shortest period. So the test is a
few additions whatever the number of contexts, and errs towards refusing.

Why this form. Deadline scheduling of threads whose deadline is their period
meets every deadline on one core exactly when utilisation is at most 1 [1].
Here three things take time first.

- *The band.* In any stretch of length t a band context on a fixed grid
  overlaps at most t/T + 2 of its periods, so the band takes at most
  U_b·t + 2B.
- *Overrun.* A thread whose budget ends while the kernel cannot be
  interrupted runs on to the end of the hold, and pays it back from its
  next period (7a). Over any stretch a context therefore takes its budgets
  and at most one L more. For a band context that L is counted whole
  (n·L). For a reservation with a deadline in the stretch, the stretch is at
  least its period long, so its L is at most L·t/T: it is counted in the
  rate, as (Q + L)/T, which is the smaller way to count it.
- *Blocking.* When a stretch begins, the core may be in a hold made for a
  thread that should not run in it (best effort, or a later deadline): L,
  once.

So in a stretch of length t that ends at a missed deadline, reservations
with a deadline in it demand at most U_r·t and are left at least
(1 - U_b)·t - 2B - (n + 1)·L. A reservation that was ready for its whole
period can only miss at the end of such a stretch at least as long as its
period, so at least F; the first line is that inequality at t = F with the
reserve, and it then holds for every longer t. The second line is the
band's own: a band context waits at most 2B + (n + 1)·L for the others and
the kernel, which must fit in its period.

What paying back changed in the test: nothing for a reservation (the
shortest stretch it can miss in still holds one budget and one overrun), and
the band's burst falls from 2·sum(Q + L) to 2B + n·L. What it changed
outside the test: the long-run rate of every context is exactly Q/T, so
the reserve is what best effort really gets, and a thread cannot take
Q + L in every period.

**What the check found.** The first version of this section had
U + U_b + (2B + L)/F with budgets counted as Q: the hold once for the core.
That is wrong by the overrun: five reservations of 300 us in 2 ms with
L = 300 us pass it (0.75 + 0.15 <= 0.95) and do 2.5 ms of work in 2 ms if
each ends its budget in a hold. `tests/admit.rs` has a simulator of one core
(band by level on fixed grids, reservations by deadline, holds of up to L
begun at random or at the worst moment by whatever runs) and shows that set
missing, and that nothing the corrected test admits misses, at reserve 0, in
6 000 random sets of up to 8 contexts, with the simulator paying overruns
back as the kernel does. Weakened on purpose: a band burst counted as B
instead of 2B is caught by the random sets; a reservation counted without
its L is caught by the set above, not by the random ones; the band's n·L
and the core's own L left out are not caught at all. Those two terms rest
on the argument above alone. First it used the
kernel's floor F for every core; the shortest period on the core is as safe
and refuses far less (with a 1 ms floor one band context of 2 ms was more
than a core).

Still not covered by the test, and so by no promise:

- Time the kernel spends on a core for others while a reservation runs
  there (a device interrupt's delivery, another thread's replenishment, the
  timer's own interrupts) is charged to the thread that was running. "Gets
  Q" below means Q of charged time. A reservation needs a margin for it,
  not measured.
- L is one number for the machine. The holds marked "remains" in section 7
  (the console's 22 ms, `settle`, a `DESTROY` of what pays for the caller) are longer than any useful L; a core
  that must keep promises cannot have them run on it. Nothing enforces
  that; console writes on such a core are counted (7b). An L that covers lock waits grows with the number of cores that
  can queue for the world lock.

It is safe and not tight: it refuses loads that would have fitted, and it
charges every reservation for the worst band burst.

What it costs: a band holding 100 us of budgets in two contexts and a kernel
hold of 100 us take (2·100 + 3·100) us from the shortest reservation period
on the core: 50% of a 1 ms period, 5% of a 10 ms one. So the band must stay
small, short periods and band contexts do not go on one core, and the long
holds of section 7 must go. The lock-free frame allocator's unbounded retry
(section 3) is not covered by L; allocation stays out of guaranteed paths
until it is.

**What the guarantee is.** An admitted reservation that is ready from the
start of a period gets Q by its end. One that sleeps and wakes inside a
period gets its rate from then on, late by at most 2B + L. An admitted band
thread with budget left starts within 2B + L of becoming ready. None of this
says anything about a thread's own
blocking on other threads (section 9).

## 9. Donation and inheritance (stage 6; approved 2026-12-30)

**Approved by the owner on 2026-12-30** with ABI 5.1; the answers are in 9.13.
Stage 6a is built; 6b to 6d are not. It refines docs/ipc.md 4.6 and owner decision 12b.5,
and says where it differs.

### 9.1 What donation is for

A service (files, the console, a driver) is a program that others call. Today
it runs on its own context, so its urgency has nothing to do with its
caller's. A caller of high urgency waits for a server of low urgency, and any
thread between the two can run for as long as it likes while the caller
waits: priority inversion. Giving every server a high level instead lets one
client's work delay everybody at that level.

With donation a server works **on its caller's context**: the caller's level
or deadline, and the caller's budget. The client pays for what is done for it,
and the service needs no priority of its own to be chosen right.

**This ends the inversion for a caller whose request is being served**, not for
every caller. One that queues behind another on the same server thread can
still be held up by threads in between; callers that must not be get their own
endpoint and thread (9.4, 9.7).

### 9.2 How it works

Words used here. The **home context** is the server thread's own, bound to it
as any context is (`CONTEXT_BIND`). The **lent context** is the caller's,
while the server runs on it. A context is never copied or moved between
tables; only which thread runs on its account changes.

- An endpoint is made **donating** or not (9.6). Only calls through a donating
  endpoint lend anything, so a service chooses.
- A thread may `RECEIVE` on a donating endpoint only if it has a home context.
  While it waits it is **passive**: it uses nothing.
- `CALL` from a caller with a budget: the server runs on the caller's context,
  with what is left of its budget, and with its deadline as the wake rule
  leaves it (below). Admission is not consulted: no utilisation was added.
- `CALL` from a caller with no context: the server runs as the caller does, as
  best effort. (Running it on home would limit best-effort service to the home
  budget; most programs today have no context.) **When a caller with a budget
  queues while the server runs so, the server goes home** and finishes there:
  best effort has no time that anybody promised. The promise is **only for a
  server that is not itself in a call through a donating endpoint**, and on one
  core (9.4).
- `SEND`, fault messages and a bound notification lend nothing: the server
  runs on its home context. A driver handles its interrupts on its own time.
- **A context belongs to a core**, so the server moves to the lent context's
  core for the request, and back.
- **The reply returns it.** A loan belongs to the call, that is, to the reply
  object. If the server waits for a new message without having answered (it
  keeps the reply for later), it goes back to its home context and the loan
  ends; that answer is made on the server's own time. A reply moved to
  another thread takes no loan with it.
- While a server on a lent context is blocked on something else (an interrupt,
  a call to a plain endpoint, its pager), it keeps the loan and uses nothing.

**Reservations and the wake rule.** A reservation's account counts as
**blocked whenever nobody runs or is ready on it**, and the wake rule (7c)
applies whenever somebody becomes ready on it: the caller, a server, later a
helper (9.12). A direct handoff from a running caller is not such a moment: the
account was never without a thread, so deadline and budget go over as they
are. Two cases are, and each is a test by name:

- *A queued call taken later.* One core. A has 5 ms every 10 ms; its period
  ends at 10 ms, it has all 5 ms left, and its call stays queued until 9 ms.
  Z, 0.2 ms every 1 ms, is released at 9.05 ms and due at 10.05 ms. If the
  server ran on A's old deadline it would hold the core from 9 ms on and Z
  would miss, on a core that is 70% taken. With the wake rule, A's deadline is
  19 ms when the server takes the call, and Z runs first.
- *A server that slept on the loan* (waiting for an interrupt, say) and wakes
  late in the caller's period: the same numbers, the same rule.

**Band contexts.** The server has the caller's level and grid; the wake rule is
not theirs. Whether a level above the server's own ceiling may be lent is 9.8.

**Chains.** A server that calls a donating endpoint passes the loan on: A
calls B, B calls C, and C runs on A's context. Each reply returns it one step.
A cycle (A calls B, B calls A) deadlocks as it does today, and only a
deadline ends it.

### 9.3 When the loan cannot go on

The kernel never aborts the server: a server stopped half way through a
change could leave its files or its device wrong for everyone. It takes the
context back and the server **finishes on its home context**. T1 below is the
thread that received the call and runs on the loan. "Caller" is T1's own
caller, and "lender" the thread whose context is lent: the same thread unless
there is a chain.

| What happens | The caller | T1's `REPLY` | T1 |
|---|---|---|---|
| The lender's budget runs out | goes on waiting | delivers the answer | goes home now, and stays there for this request |
| The caller's deadline passes | `TIMED_OUT` | `GONE` | goes home |
| The caller's thread or domain ends, or its budget is destroyed | (gone) | `GONE` | goes home |
| The lent context is unbound, deleted, or given another core or class | goes on waiting | delivers the answer | goes home |
| The lender's domain ceiling is lowered | goes on waiting | delivers the answer | keeps the loan, at the lowered level |
| Another thread of the server's domain answers with the reply object | has its answer | `GONE` | goes home: the lender runs again, and two threads must not use one account |
| The reply object is deleted | `GONE` | `NO_CAPABILITY` | goes home |
| T1 dies | `GONE`, its context back, even if the reply object lives on in T1's domain | — | — |

And for a server thread that lends nothing yet:

| What happens | The server thread |
|---|---|
| Its home context is unbound or deleted while it waits in `RECEIVE` on a donating endpoint | woken with `INVALID`, as a `RECEIVE` made then would be |
| Its home context is unbound or deleted while it runs on a loan | nothing now; if the loan is taken back it finishes as best effort. Its `REPLY_RECEIVE` on the donating endpoint is `INVALID` and **has answered nobody**, as for any bad argument: it uses `REPLY` (`REPLY_INFO` still shows `BOUND`) |

- **A difference from docs/ipc.md 4.6, to confirm.** There, withdrawal
  "unbinds the reply". For a caller that is only out of budget, or whose
  context changed, that would throw away an answer somebody is waiting for.
  So the reply stays bound in those two cases. docs/ipc.md 4.6 and 4.16
  are corrected with stage 6a: there, a late reply is delivered.
- **The server is not stuck, on one condition.** A home context is periodic:
  it always has a next period. If it serves nothing else in the meantime, a
  request is finished after at most (work left) divided by (home budget)
  periods of it. The same thread's messages, faults, notifications and
  answers made later are also served on home and come on top. A server whose
  home context has been destroyed finishes as best effort, with no bound.
- **A server that sleeps is not sent home.** One that blocks just before the
  budget ends keeps the loan, since nothing runs the budget out. This hurts
  only a caller that set no deadline on its call, which can wait as long as on
  a plain endpoint.
- **The server learns of a withdrawal** from `REPLY_INFO` (9.6), when it cares
  to ask: a long request can be dropped early if nobody waits.
- **In a chain** (A calls B, B calls C; C runs on A's context). A is the
  lender; B is C's caller.
  - A's budget runs out: C goes home; B and C both finish this request on
    their homes; both answers are delivered.
  - A dies or its deadline passes: C goes home. **B, C's caller, is still
    there, so C's answer is delivered to B.** B's own `REPLY` to A is `GONE`.
  - B dies: A has `GONE` and its context back; C goes home and its `REPLY` is
    `GONE`.
  - B's deadline on its call to C passes: C goes home and its `REPLY` is
    `GONE`; B goes on, on A's context if A still waits.
- What was run before the withdrawal is charged to the lent context first. Its
  zero-lag time and the record of what ran (7c) are as for any context.
- A server on another core than the event (an answer, a deletion or a
  `THREAD_STOP` from another core, a deadline) is interrupted, as for a lowered
  ceiling. **What its core has not charged yet is split when it does, at the
  moment of the event**: what ran before is charged to the lent context, what
  ran after to the server's home, or to nobody if it serves as best effort.
  The lender is charged what was run and no more. What ran past a period's end
  is the next period's, as in any charge. If the lender's account has begun a
  later period by the time the charge comes (an answer also wakes the caller,
  which can begin one), what ran before that period is counted as used and is
  taken from no budget: the one it ran in is gone.
- **What a late charge relies on.** It does not change whether the account is
  blocked, so an account must not stay blocked while a core still owes it more
  than a moment: the end of a `CALL`, or, for a loan taken back from another
  core, what ran there until that core takes the interrupt. `recall` does block
  such an account, and that interrupt is the bound. Otherwise the wake rule
  would give the time out again.
- **What this can lose.** Between the kernel noting that the time so far is the
  lender's and the server having its home budget again, a charge finds the
  server with none: at most that stretch, once for each time a loan is taken
  back, is charged to nobody.
- **A new exception to 7c's rule is not needed for the context's own changes.**
  Unbinding it or deleting it takes the account away, so there is nothing to
  charge the time to later: **its budget of that period counts as used up**, as
  when a running thread's context is unbound. The same is done for another
  core or class, and for new numbers given while some core still has time of
  it to charge: nothing of the new budget comes before the old period's end.
  Only whoever holds the context, or ends its domain, can do that.
- **A hostile server cannot take more from a caller than it runs.** It can have
  another of its threads answer, delete the reply object or stop the serving
  thread from another core as often as it likes; each costs the caller the time
  run on its context up to then. What it can do is what donation allows any
  server: run the caller's budget out, each period, for as long as the call
  lasts. The caller's deadline ends that.
- A server that ends answers `GONE` to every call it took through a donating
  endpoint and had not answered when it last received: on a loan, on a loan
  taken back, or as best effort.

**What a program can rely on.** A caller cannot tell a donating endpoint from
another, and one that does not trust the server sets a deadline on its call. A
call received without `info::LENT` may leave the server at best effort.
`REPLY_INFO` is a snapshot: another core may have changed what it says by the
time it is read.

### 9.4 A server with several callers waiting

**Donation alone does not protect one caller from another that uses the same
server thread.**

- A serves a low caller on that caller's context; a high caller queues; a
  thread between the two preempts the server. The high caller waits for the
  middle thread, for as long as that runs.
- A weak caller holds the thread. A best-effort caller under reservations of
  95% with long periods (1 s is allowed) makes a 5 ms request wait most of a
  second to run at all, and longer with each other best-effort thread: the
  service's owner can state no limit.
- A small budget does it at will. A caller with 10 us every 1 ms asks for 5 ms
  of work: after 10 us the server goes home with 4.99 ms left, and on a home
  of 1 ms every 10 ms that takes about 50 ms. It can ask again and again.

So: **callers that do not trust each other, or run on different cores, get
their own endpoint and their own server thread** (with its own home context).
Then one caller's shortfall delays only itself. This costs a thread of the 64
and a home context's share for each, so it is for a few services and their
important clients, not for every program. It does not cover what those
threads share: a lock in the server's memory carries no context (9.7), so
the shared part must be short, and nothing here bounds it.

What the kernel does for callers who share a thread is one thing: **the next
caller is chosen by urgency** (band level, then the deadline the wake rule
would give it at that moment, then best effort; first come among equals), not
by arrival. Plain endpoints are unchanged. It decides who is next, not how
fast the request in hand goes. Several passive threads on one endpoint (a
pool) let a second caller in without waiting, and are for callers that trust
each other.

**A best-effort server that waits for another.** Best-effort A calls B, B
calls C through a donating endpoint, and H, with a budget, queues on B's
endpoint. B goes home but waits for C, which still runs as best effort: H
waits without a limit. The rule is **not** carried on to C. To do it, H's call
would have to find which thread holds B's call, and so on down the chain,
without the global lock: reply objects have one lock rank, only one thread's
lock is held at a time, and every step can change under the walk. So the
promise stops at B. B finishes on its home context once C has answered, and
what B calls from then on is lent that context. A service that calls donating
services and has urgent callers gives them their own endpoint and thread.

**Across cores.** A caller on another core than the server's waits; the server
is not pulled over before its turn. (A call moves the server to the caller's
core when it is delivered.) The rule that a budgeted caller sends a
best-effort server home is plain on one core. Across cores it is **not shown
to hold**: the call would have to re-rank, or move, a server that is running
or blocked elsewhere without the global lock, which no IPC path does today,
and the endpoint would have to know which threads serve it (one 64-bit mask).
6a shows it with a loom model or does not offer it across cores; callers on
different cores have their own endpoint and thread in either case.

### 9.5 What it costs on the IPC path

None of these is measured. The plan is the `scale` program's call-and-reply
case, before and after, on the same machine.

As built in 6a, more than the table's first line is added to a plain call:
`CALL`'s fast path reads the endpoint's donating bit; `REPLY_RECEIVE`'s also
reads one word, the threads that are on either side of a loan; the general
`REPLY` and `RECEIVE` read two such words; and each system call that returns
to its caller reads one, to learn whether its account changed. **A plain
`REPLY_RECEIVE` leaves the fast path if either side is part of a loan**, or if
the server has taken a call through a donating endpoint since it last received.
A charge reads more too: whether another core moved the thread under the core
that charges (one word, again under the account's lock); for a thread without a
budget, whether it has lent one; and for a thread with one, who is on the
account, to publish that thread's deadline (three words).

| Case | Added to today's path |
|---|---|
| A plain endpoint | one test of the endpoint's donating bit |
| Donating, caller with no context | that test, and whether the caller has a budget (one atomic load) |
| Donating, caller with a context, same core (fast path) | charge the account up to now; note which account the server runs on and who runs on it (two words); publish the server's rank. The timer is left armed: the account is the same |
| Reply of such a call | the same in reverse |
| Server parked on another core | the general path, an interrupt and an address space there, as a cross-core call has today, and the server's caches |
| A call taken from the queue, or a server waking on a loan | the wake rule: one comparison on the account |
| Caller queues on a busy donating endpoint | if the server runs as best effort: find it and send it home |
| Server takes the next caller | chosen then, at most 64 queued callers and their accounts looked at |
| Withdrawal | constant: the account says who runs on it |

Kernel state: fixed, per thread slot: the account it runs on, the thread that
runs on its own account, the call it was lent by. The account stays in the
slot of the thread the context is bound to, as 7c foresaw. No allocation.

### 9.6 The ABI: version 5.1

A minor version: a program built for 5.0 runs as before. A program built for
5.1 refuses a 5.0 kernel at its start, as for any minor version.

- `abi::feature::DONATION` (bit 17, value 131072).
- **What a 5.0 program can notice**, all only once somebody uses a donating
  endpoint: the ceiling of a domain no longer bounds the level its code can
  run at (9.8, if the answer is (a)); and a client with a budget **pays for a
  service's work once that service moves to a donating endpoint**, and can run
  out where it did not before. A running program cannot ask which kind an
  endpoint is, so each service's move is made visible to its clients: one
  service at a time, stated in its documentation and in the change that makes
  it, with its clients that have budgets checked.
- **`CREATE` (budget, kind, destination, flags).** For `kind::ENDPOINT` the
  fourth word may be `abi::endpoint::DONATING` (1). Every other bit, and any
  bit for another kind, is `INVALID`; 5.0 refuses the word unless it is 0, so
  nothing that runs today changes. The property is the endpoint's and cannot
  be changed.
- **`RECEIVE`, `REPLY_RECEIVE`** on a donating endpoint by a thread with no
  home context: `INVALID`, checked before anything is done, so a
  `REPLY_RECEIVE` refused for it has not answered and the server uses `REPLY`.
  `user`'s serving loop will do that (stage 6d; no program serves a donating
  endpoint yet).
- **`abi::info::LENT`** (bit 36), received with `CALLED`: the call came with
  the caller's context. Only the kernel sets it; a message sent with it has
  the bit dropped silently, as every flag but `FAULT` is today, so no 5.0
  program's send starts to fail.
- **`REPLY_INFO` (reply)**, call 67: (state). `abi::reply::BOUND` (a caller
  waits), `LENT` (the calling thread runs on that caller's context now),
  `WITHDRAWN` (it did, and the loan was taken back). Needs the reply
  capability: any thread of the domain that holds it may ask, since a
  capability belongs to a domain, not to a thread.
- `CONTEXT_SET`, `CONTEXT_BIND`, `CONTEXT_INFO`: unchanged in form. On a lent
  context `CONTEXT_INFO` shows the account as it is used by the server. A
  change of core or class, or unbinding, withdraws the loan (9.3); a change of
  budget or period applies to what the server runs on.
- No new status and no new right.
- `user`: `endpoint_donating()`, `reply_info()`, and the home context set by
  whoever starts the service, who pays for it from its share.

### 9.7 What inheritance there is

- The kernel's locks need none: they are held with interrupts masked, and what
  they cost is the L of section 8.
- Between programs, a lock is a server: a call to a donating endpoint. The
  holder runs on the context of the caller it serves. **It is not raised by
  those who queue behind that caller**: that is inheritance in the full sense,
  and it is helping (9.12), which stage 6 does not have.
- Inside one program, `user`'s lock sleeps on a notification, which carries no
  context. A thread waiting for a lock that a throttled thread holds waits out
  that thread's period. Stated, not solved.
- A server's own locks, its pager and its disk are not covered either: the
  loan bounds who runs, not what the server waits for.

### 9.8 Question 6: the level lent (decided 2026-12-30: (a))

**May a server run at its client's band level above its own domain's
ceiling?** A yes **changes decision 1 of section 1** ("what its threads may use
at most... a sandbox cannot exceed what it was granted") and the promise of
`DOMAIN_CEILING`, which `CONTEXT_BIND` enforces today with `NOT_PERMITTED`. Who
is affected, exactly:

- **Other threads lose no CPU**: the time is the client's, already admitted.
- **Whoever gave the server's domain its ceiling loses the limit it set.** A
  driver with ceiling 8 calls a sandbox with ceiling 0: the sandbox's code
  runs at level 8, ahead of lower levels and of every reservation, for up to
  the driver's budget in each period.
- **The client risks its own budget**, on code it chose to call.

It needs both sides: an endpoint made donating and a server thread with a home
context. The same holds for a reservation lent to a domain with no share.

- **(a) Yes: the level lent is the client's.** `DOMAIN_CEILING`'s text becomes:
  the highest level a domain can give its own threads; a thread serving a
  donating endpoint runs at its caller's level while it serves. A ceiling then
  limits **what a domain can set up itself, not what it can be lent**.
- **(b) No: capped at the server's ceiling.** Nothing runs above what its
  domain was granted. But a capped server is preempted by threads between its
  ceiling and its client, which is the inversion donation is for. To avoid it
  every service needs a ceiling as high as its highest client, so ceilings
  stop meaning much.
- **(c) The server's own level, always, with the client's budget** (seL4 MCS:
  a passive server runs at its own priority, set to the ceiling of its
  clients). Simple and analysable, with no inversion and no need for helping
  among band clients, if that level is right. But somebody has to know all
  clients' levels in advance, a low client's time is used at a high level, and
  it says nothing about deadlines of reservations.
- **(d) A limit per endpoint**, set by its maker within the maker's ceiling: a
  service states how high it may be lent. (a) with a knob, and one more thing
  to set right.

**The owner chose (a)** on 2026-12-30; decision 1 of section 1 is rewritten. It needs no
number anyone can get wrong, gives a service no time of its own, and works the
same for reservations, which no ceiling limits. Whoever must keep a domain's
code below a level does not give it a home context, or does not call it
through a donating endpoint. (d) can be added later as a further word without
changing callers.

With (a), a client lends to whoever answers its call. A program that does not
trust a service sets a deadline on the call. A per-call "do not lend" is not
proposed; Fiasco lets the sender decide, and so did the seL4 MCS design of
2016.

### 9.9 What other systems do

- **seL4 MCS**: a passive server runs on the caller's scheduling context,
  returned with the reply; reply objects track the chain. The server's
  priority is its own (the priority ceiling protocol). A budget that runs out
  raises a timeout exception for a handler to decide; with no handler the
  thread is only rate limited.
  <https://docs.sel4.systems/Tutorials/mcs.html>, and Lyons and Heiser,
  "It's Time" (2016 preprint) <https://arxiv.org/pdf/1606.00111>.
- **Fiasco.OC**: scheduling contexts pass over IPC and the sender may forbid
  it; it has bandwidth inheritance, which the same paper criticises for
  letting one client spend another's budget. (From that paper; I read no
  Fiasco or L4Re documentation.)
- **NOVA**: donation gives the server the client's priority and budget;
  "helping" adds that of a higher caller that waits, and finishes the request
  of a caller that ran out, aborted or died. Priorities are worked out from
  the chain when the scheduler runs, not stored. No cross-processor helping.
  Steinberg, Böttcher, Kauer, "Timeslice donation in component-based systems"
  <https://hypervisor.org/ospert2010.pdf>.
- **QNX Neutrino**: the receiving thread inherits the sender's priority, from
  the moment of sending; a server without the ability is raised only to the
  highest unprivileged priority. It is priority that is inherited, and it
  stays after the reply.
  <https://www.qnx.com/developers/docs/8.0/com.qnx.doc.neutrino.sys_arch/topic/ipc_Priority_inheritance_messages.html>.
- **Fuchsia**: a futex has an owner, which inherits from those that wait.
  <https://fuchsia.dev/fuchsia-src/reference/kernel_objects/futex>. I found
  nothing that says a call over a channel lends anything.

Where this differs: a home context finishes the request (seL4 asks a handler,
NOVA waits for a helper). Helping is left for later (9.12).

### 9.10 Tests

- Host: lend and return, chains of three, each row of the tables in 9.3 at
  each place in a chain, a server that keeps a reply, the words refused, a
  message sent with bit 36.
- **A queued call taken late** and **a server waking on a loan**, with the
  numbers of 9.2: Z misses nothing.
- A budgeted caller queueing sends a best-effort server home.
- The chain of 9.4 (best-effort A, B, C, then H on B): B is marked to go home
  at once, finishes on its home context when C has answered, and C is left as
  it was.
- `REPLY_RECEIVE` after the home context went: `INVALID`, the caller still
  waits, and `REPLY` delivers.
- The random test of 7c extended with calls, replies and ends: the time run
  equals the time charged, each nanosecond to one context, and what is counted
  never falls below what is owed.
- The deadline simulator with a server: no admitted job misses when its
  blocking by one request is allowed for.
- Loom: handoff against `CONTEXT_SET` and unbind; handoff against the caller's
  timeout on another core; a charge against withdrawal; withdrawal against
  reply and against the end of either thread.
- Matrix, both architectures: a low and a high client, each with its own
  endpoint and thread, and a spinning thread between: the high client's worst
  time is bounded. The same work through one plain endpoint fails.
- The fuzzer, with the new call and flags.

### 9.11 Stages

1. **6a, lending.** The flag, home contexts, lend and return on the general
   path, the wake rule of 9.2, chains, every row of 9.3, the best-effort
   server sent home, `REPLY_INFO`, ABI 5.1, and the corrections to
   docs/ipc.md 4.6 and 4.16.
2. **6b, the fast path**, with the measurement of 9.5.
3. **6c, the next caller by urgency.**
4. **6d, the services.** Files, console and a driver get donating endpoints
   and home contexts, one at a time, each with its matrix line.
5. **Later, each its own question:** helping (9.12), then helping across cores.

Notes for the build:

- **Taking a loan back** is done under the account's lock: read who runs on the
  account, lock that thread, then the account, and check again. Two reply
  objects have one lock rank, so no path can rely on holding both.
  `CONTEXT_SET`, unbinding and deletion take every table and an IPC path holds
  its caller's, so none of them runs while a loan is being made. What can race
  with one holds no table: a deadline, a charge, a budget running out.
- `runs_elsewhere` (`core/src/scheduler/priority.rs`) must look at the thread
  that runs on the account, not at the thread the context is bound to.
- A charge that arrives late must not land on a new thread in the same slot.

Not verified: everything about cost; that the rules of 9.2 and 9.3 keep the
analysis of section 8 (argued, not proved or simulated); that withdrawal can
be made constant time against a running server on another core within the
lock order; sending a best-effort server home across cores.

### 9.12 A possible later step: helping

Not asked now. 6a and 6b stand without it. It would be asked separately, with
measurements.

While a more urgent caller waits on the same core and no thread of the
endpoint is idle, the server would run on **that caller's** context until it
has answered the request in hand, then receive the waiter. Each budget is used
at its own level on its own core, and nobody is raised above what some
admitted context holds. It would end the first inversion of 9.4 for one shared
thread.

- **Its cost falls on the helper.** H has 2 ms every 10 ms and needs 0.2 ms
  from the server and 1 ms of its own. It first pays 1.5 ms for the rest of
  somebody else's request, and is stopped until its next period.
- **Not designed yet:** what happens when the helper's budget runs out. By 9.3
  the server would go home for the request, while the first lender may still
  have budget; this and helping's own rule disagree.
- It goes beyond decision 12b.5: it is option (c) of question 5, not taken
  then, proposed against inversion rather than overruns.
- Not across cores: as NOVA found, two cores' priorities cannot be compared
  stably, time cannot move between cores without overloading one, and moving a
  server costs its caches.

### 9.13 The owner's answers (2026-12-30)

1. **A server may run at its caller's level above its own domain's ceiling.**
   Example: a driver at level 8 calls a sandbox limited to 0, and the
   sandbox's code runs at level 8 for that call. This changes decision 1 of
   2026-12-13 (section 1; 9.8).
2. **When the loan ends because the budget ran out** (or the context changed),
   the server finishes on its home context and the caller still gets its
   answer. docs/ipc.md 4.6 had thrown it away.
3. **A caller without a budget is served as best effort**, and the server goes
   home when a caller with a budget is waiting. Promised on one core only, and
   not while the server is itself waiting in a donating call: then the urgent
   caller waits without a limit.
4. **Version 5.1, with services moved to donating endpoints one at a time,
   each move announced to its clients.** A client with a budget then pays for
   the work, and a program may run out of budget where it did not before.
5. **Helping is left for later**, to be asked again with measurements (9.12).

On a shared server thread, urgent callers wait behind whoever is being served,
also a trusted one, and a weak or hostile caller can delay them without a limit
worth the name (9.4). A caller for which that matters gets its own endpoint
and server thread.

## 10. Stage 1's priorities, and what changes in code

**Mapping.** Stage 1 has levels 1 to 256 and 0 for best effort. Under this
plan levels 1 to N are the driver band, with the same meaning as today
(higher first, first in first out, preempt on wake, one core, never stolen).
Levels above N go: `CONTEXT_SET` and `DOMAIN_CEILING` refuse them. The root
task's ceiling becomes N. A context with no band level and a budget is a
reservation, which stage 1 has no word for. The programs in the repository
use levels 1 and 5, which stay valid for any N of 8 or more. Until stage 3
is built nothing changes.

**The list** (as planned; stage 5's part is done, section 7c says where it
differs; donation is section 9):

| Where | Change |
|---|---|
| `abi/src/lib.rs` | `CONTEXT_SET` takes a budget and a period; level 0 with a budget means a reservation. `DOMAIN_CEILING` takes a share. A call to bind an overrun notification. A feature bit. New statuses are not needed: `NOT_PERMITTED` above the ceiling, `FULL` for a failed admission, `INVALID` for numbers out of range |
| `core/src/object.rs` | `Object::Context` gains Q, T, q, d (or the replenishment time), the overrun count and notification |
| `core/src/scheduler/priority.rs` | `Placement` carries the class and the deadline; ceilings carry a share, charged up the chain of domains and returned on a domain's end |
| new `core/src/scheduler/admit.rs` | The per-core sums and the test; nothing else may change them |
| `core/src/queue.rs` | A core's queue becomes three: N band lists with a bitmap, reservations ordered by deadline, best effort as now. The record of what a core runs becomes (class, level or deadline). Stealing keeps to best effort |
| `core/src/timer.rs` | Replenishment times join the per-core deadline queue |
| `core/src/scheduler.rs` | Charging at every switch from the counters that exist; the wake rule; throttling; the miss check; unbinding returns utilisation |
| `core/src/scheduler/teardown.rs` | A destroyed context or budget returns its share and its place in the sums |
| `core/src/ipc.rs`, the fast path | Stage 5: the context moves with the call. The fast path keeps its rule that the armed timer is unchanged, because the context is |
| `kernel/src/process.rs` | The timer is armed for the running context's budget end, the next replenishment or deadline on the core, and the 10 ms slice only when two best-effort threads are ready. That also makes "tickless" true (ARCHITECTURE.md section 8) |
| `core/src/metrics.rs` | Overruns, misses, admissions refused, throttled time |
| `user/src/lib.rs`, `priority.rs`, `latency.rs` | Wrappers; the latency test gains a spinning reservation and a spinning band thread beside it, and asserts no miss |
| Tests | The queue against a simple simulator under random loads; admission against the same simulator (no admitted set misses); loom for replenishment against wake and against unbind; the fuzzer with the new arguments |

## 11. Questions for the owner

Numbered across the documents: 1 is in ARCHITECTURE.md section 17, 2 and 3
in docs/speculation.md section 10, 6 is in section 9.8, with the rest of
stage 6's in 9.13 (open). 4 and 5 were decided on 2026-12-15
(docs/review-2026-12-15.md 12b).

4. **How small is the driver band, and must a band context have a budget?**
   (a) 16 levels, and a budget is required: no thread on the machine can
   take a whole core. A driver with a wrong budget stalls its device until
   its next period.
   (b) 16 levels, and a context without a budget is allowed to holders of a
   right only the root task starts with: an escape for a driver that cannot
   state a budget, and a hole in admission wherever it is used.
   (c) Keep stage 1's 256 levels as the band, budgets required: no change
   for existing callers, and "small" in name only.
   **Recommend (a).** Sixteen is more than the drivers of one machine need
   on one core, it keeps the band's bitmap in one word, and a required
   budget is what turns a ceiling above 0 from trust into a grant. The
   admission test of section 8 depends on every band context having one.

5. **What happens to a shared server when a donated budget runs out in the
   middle of a call?**
   (a) As docs/ipc.md 4.6 has it: the server waits for the caller's next
   period. Simple; one slow caller stalls every other caller of that thread.
   (b) The kernel withdraws the context, as it already does when a caller's
   deadline passes: the server goes on at once on its home context, on its
   own time, and is told, so it can finish or drop the request. Bounded by
   the home context's budget, which the server's owner chose.
   (c) The server goes on with the context of the next caller waiting on the
   endpoint (bandwidth inheritance). Fairest, and the most machinery: the
   kernel must track which caller is paying for which request.
   **Recommend (b).** It reuses a mechanism already fixed in docs/ipc.md,
   needs no new state, and puts the cost on a budget somebody chose for that
   purpose. (a) is acceptable only for servers whose callers trust each
   other, which is what decision 6 says cannot be assumed.

### 11.1 Open, not decided: the heap's lock is a bare spin lock

`rt/src/heap.rs` (`Heap::with`) guards a program's heap with a flag that a
thread takes by spinning. Two threads of one program that allocate at once
make the second spin until the first lets go, and a thread of a higher level
that spins on a lock held by a thread of a lower one waits for as long as the
lower one is kept off the core: nothing lends it the level (section 9 lends it
across a call, not across a lock). So a real-time thread must not allocate
while another thread of its program can, and no program is stopped from doing
so today. It is left as it is on purpose; what would fix it is one of: no
allocation after start-up in a real-time thread (a rule for the program), a
heap for each thread, or a lock that blocks and lends its level. The owner has
not chosen, and none of them is built.

## 12. Sources

1. Linux, Deadline Task Scheduling, read 2026-12-15 through a tool that
   returns a summary: <https://docs.kernel.org/scheduler/sched-deadline.html>.
   Used for the wake and replenishment rules, the utilisation bound of 1 on
   one core when deadlines equal periods, Linux's default limit of 95%, and
   the existence of GRUB reclaiming.

Not checked against any source: the admission inequality of section 8 and
the bound of twice the band's budgets in a short stretch (both my
derivation).
