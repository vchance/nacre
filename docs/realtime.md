# Real-time scheduling

Status: decided by the owner, 2026-12-13. Stage 1 (section 5) is built; the rest
is not. This refines decision 3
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
2. **Bounded paths.** `ALLOCATE` clearing pages in bounded steps (today up to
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
