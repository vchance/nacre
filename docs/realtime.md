# Real-time scheduling

Status: decided by the owner, 2026-12-13. Not built. This refines decision 3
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
