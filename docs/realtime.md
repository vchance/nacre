# Real-time scheduling

Status: decided by the owner, 2026-12-13. Stages 1 and 2 (section 5) are built;
the rest is not. This refines decision 3
in ARCHITECTURE.md (seL4 MCS-style scheduling) into a real-time goal.

## 1. Decisions

1. **Thread attributes, domain ceiling.** Each thread runs on a scheduling
   context: a priority, a budget and a period ("2 ms every 10 ms"). Each
   domain has a ceiling, set by whoever created it: the highest priority its
   threads may use and the total CPU share they may hold between them, plus
   default attributes for threads that set none. A domain cannot give its
   threads more than its ceiling, so a sandbox cannot exceed what it was
   granted.
2. **Admission control.** The kernel refuses a budget that would overload a
   core at that priority and above. Every admitted thread is guaranteed its
   budget within each period, provided kernel paths are bounded (section 3).
3. **Fixed priority.** The highest-priority ready thread on a core runs;
   budgets cap each thread; equal priorities take turns. Admission is a
   per-core response-time test (rate-monotonic analysis).

## 2. Model

- A scheduling context is a kernel object paid for by a budget, named by a
  capability, bound to one thread and one core. CPU time is handed down the
  way memory is: a parent splits its ceiling among its children.
- A thread without a context of its own runs at its domain's default
  attributes in a best-effort band below every admitted priority.
- Running out of budget stops the thread until its next period, whatever its
  priority.
- On `CALL`, the caller's context is donated to a passive server and returned
  on `REPLY` (IPC step 10), so a server runs at its client's priority and on
  its client's time; this prevents priority inversion through IPC.
- No automatic migration between cores (no work stealing for admitted
  threads); moving a thread is an explicit call, re-admitted on its new core.
- Interrupts are delivered to threads as notifications, so a driver's thread
  gets the priority and budget of its context.

## 3. What the guarantee depends on

Admission is only sound if the kernel's own delays are bounded:

1. Every system call finishes within a known bound or is preemptible at
   known points: revocation through the linked derivation tree, budget
   teardown in resumable steps, `ALLOCATE` clearing pages in bounded chunks.
2. Fair locks (ticket or queue) and a short global-lock path.
3. Bounded interrupt latency, measured on hardware, with a latency test in
   the matrix.
4. A tickless timer, programmed for the next budget or period event.

The frame allocator takes no lock (2026-12-14, `core/src/frames.rs`). One pass
of a search reads at most 64 words at each of its levels, 160 for 32 GiB and
512 for any size of memory. It is lock-free rather than wait-free: a pass is
repeated only when other cores' allocations and frees moved frames under it, so
a core's worst case under that contention is not bounded. Admission analysis
(stage 3) has to allow for it, or allocation has to stay out of the paths it
guarantees.

## Decisions on the details (owner, 2026-12-14)

1. **256 priority levels**, with the best-effort band below all of them.
2. **A thread that uses up its budget waits for its next period.** A
   supervisor may ask for a notification of the overrun.
3. **5% of each core is reserved** from real-time threads: admission grants at
   most 95%, so best-effort programs, the shell among them, still run. The
   share is a boot setting.
4. **Admission is by response-time analysis**, per core, over at most the 64
   threads the kernel has, whenever a scheduling context is made or changed.

## 4. Order

Thread support (docs/threads.md) first, then scheduling contexts with
priorities and admission, before IPC step 10 (donation), which builds on
them. The bounded-path work in section 3 goes alongside the linked
derivation tree and budget teardown already planned.

## 5. Stages

Each stage ends with the matrix passing and leaves programs that set nothing
behaving as before.

1. **Fixed priority (built).** Scheduling contexts that carry a priority and a
   core, the domain ceiling, preemption on wake with the cross-core interrupt.
2. **Bounded paths (built, section 7).** `ALLOCATE` clearing pages in bounded steps (today up to
   512 pages, 2 MiB, under the global lock with interrupts masked, for one
   call); the other long holds of the global lock (ending a domain with a
   large address space, `MAP` of a large object, `WRITE` to a slow serial
   port); fair locks; a latency test in the matrix.
3. **Budgets and periods.** Time charged to a context, throttling until the
   next period, the overrun notification, a tickless timer programmed for the
   next budget event, the 5% reserve as a boot setting.
4. **Admission.** Response-time analysis per core, the domain's total share,
   default attributes, splitting a ceiling among children.
5. **Donation and inheritance** (IPC step 10): a server runs on its caller's
   context. Until then a high-priority caller of a low-priority server waits at
   the server's priority.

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
itself, and there is no 5% reserve, so a ceiling above 0 is trust. A ceiling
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
| `ALLOCATE` | global | a record: no zeroing; the last makes the object. 16 pages are zeroed with no lock (before: 16 under it, and 512 before that) | fixed |
| `REVOKE`, one hold | global | 16 capabilities deleted or mappings removed, ending once 512 pages are unmapped (under 1 024 pages in all), or one device mapping of 16 384; a shootdown a mapping | fixed (pages) |
| `MAP`, `MAP_INTO` | global | 512 pages of memory, or 16 384 of device memory; executable memory adds cache maintenance a page (2 MiB) | barrier fixed; rest remains |
| `DELETE` of one capability | global | the mappings made through it (16 in its domain) and, for the last capability to device memory, every mapping of it (256); 591 children relinked | remains |
| A domain's end (`EXIT`, `DOMAIN_END`, a fault, a `DESTROY` step) | global | 64 threads, 32 capability deletions as above, 16 mappings; an address space has at most 128 frames, so about 64 000 mapped pages; 16 shootdowns; one log line | remains |
| A `DESTROY` step | global | one of: a domain's end; a thread stopped; an allocation dropped (512 frames); a device or object destroyed (512 table slots, 64 wake-ups, 512 frames); one mapping removed (512 or 16 384 pages) | as its rows |
| `DESTROY` of what pays for the caller | global | the last of it in one go: about 17 objects and a domain's end | remains |
| Releasing a memory object | global | 512 frames marked free, no zeroing | small |
| Closing an endpoint, a notification or reply object going | global | 64 wake-ups | small |
| `SPLIT`, `CREATE`, `THREAD_CREATE`, `DOMAIN_CREATE` | global | a few pages zeroed; tables of 64 and less searched | small |
| `DEVICE_MEMORY`, `PORTS_CREATE`, port capabilities | global | 32 claims; on a PC the screen's hand-over fills and redraws the kernel's strip; a port bitmap and a shootdown | remains (screen) |
| Looking for faults nothing can answer (`settle`) | global | nothing unless a thread waits for a fault handler; then at most 64 passes over 64 faulted threads, each over 16 tables of 32 slots and the domain's threads | remains |
| Shootdown wait (pages or ports) | global | the other cores that are in a program leave it: one interrupt each. A core in the kernel is not waited for | small |
| Kernel log lines (a domain's end, an interrupt line freed) | global, console | a line, about 100 bytes: 9 ms at 115 200 baud; may first wait for each other core's `WRITE` | remains |
| `WRITE` | console only (global for the copy) | 256 bytes: 22 ms at 115 200 baud, and on a PC the drawing of them. The writing core takes no interrupt meanwhile; an AArch64 port that never drains hangs it, and on a PC each byte gives up after 100 000 reads | global fixed; the core remains |
| Screen text (PC) | console | a new line scrolls 5 lines of 256 cells and draws those that changed; boot and a crash clear the screen | remains |
| The IPC path | the objects' | one message; 64 waiters woken by a signal or a close | small |
| A device interrupt's delivery | a line, a notification | 64 waiters | small |
| Deadlines falling due | one at a time | 64 entries, one after another before the core goes on | small |
| Idle core finding nothing can run (`end_if_stuck`) | global | 64 threads, 32 lines; if stuck, every domain ended, which is the end of the run | small |
| Boot and the end of the run (`clear`, memory checks) | global | everything; no program runs | not a concern |

What remains large needs more than a small change: a domain's end and large
mappings need steps with a domain half gone or half mapped, and the console needs
a transmit interrupt and a buffer.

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
