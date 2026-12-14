# Threads

Status: accepted by the owner, 2026-12-13 (threads before removing the kernel's
map of all RAM; `EXIT` ends the domain; 16 domains, 64 threads). Implements the first part of the owner's
decision 2 (ARCHITECTURE.md section 6 and docs/ipc.md section 5: thread,
domain and address-space objects before IPC steps 9 and 10). Domain and
address-space *objects* (capabilities to them, spawning from user space)
are the next step; this one gives a domain more than one thread.

## 1. What changes

Today one index, `i`, names a process, its only thread, its capability
table, its address space, its wait links, its timer entries, its run-queue
entries and its TLB tag. After this change there are two:

- a **domain** index `d` (`MAX_DOMAINS`, 16): capability table, address
  space, mappings, budget, TLB tag (ASID/PCID), and the cores it runs on;
- a **thread** index `t` (`MAX_THREADS`, 64): registers, state, wait links,
  epoch, timer entries, run-queue entries, reply-object binding, and the
  domain it belongs to.

`Run` carries both. Every IPC operation acts on threads; every capability
lookup goes through the thread's domain.

## 2. Thread objects

A thread is a kernel object, paid for by a budget like an endpoint, named by
a capability of kind `Thread`.

- `THREAD_CREATE (budget) -> slot`: a new, stopped thread in the caller's
  domain. Costs its share of an object chunk.
- `THREAD_START (thread, entry, stack, argument)`: starts a stopped thread
  at `entry` with stack pointer `stack` and `argument` in the first
  argument register, on the caller's core's queue. `INVALID` if it is not
  stopped.
- `THREAD_EXIT ()`: ends the calling thread. Its slot is freed; the object
  remains until its last capability goes, and reads as dead.
- `THREAD_STOP (thread)`: ends another thread of the caller's domain. If it
  is running on another core, the call marks it and kicks that core, which
  ends it at its next entry to the kernel; the call returns when it has
  stopped.
- `EXIT` keeps its meaning: it ends the whole domain, every thread in it.

All four are new call numbers (20 to 23); `VERSION` goes to 1.1, and a
`feature::THREADS` bit is set.

### Generations

A thread slot is reused after its thread ends. Every thread record keeps the
slot's generation, which counts its uses: a new thread taking the slot counts
it up, and the end of a thread leaves it alone. A `ThreadId` is `(slot,
generation)`. This replaces the "process index plus epoch" identity the
review (C2) found unsafe once slots are reused at run time.

What carries the full id, and compares it:

- `Run` (`Run::id`), and so `Scheduler::finish` and `park`, which a core calls
  after a stop for the exact thread that ran. A stale `finish` does nothing
  and answers `Stop` (the core then parks, which does nothing either); a
  stale `park` answers `None`. This is the C2 case: a late `park` must not
  mark a new, running thread as parked.
- `Host::deadline`, the timer entries and `Scheduler::timeout`. The epoch
  already protects a wait, since epochs are never reset across reuse, so the
  generation here is a second, independent check: the entry names the thread
  it was made for and `timeout` does not rely on that property of epochs.
- Thread capabilities (step 4) compare the generation of the object's record
  with the slot's.

What does not: wake-ups and the fast path's partner lookups (`wake`,
`wake_directly`, `stopped_on`) name a thread through a link (a queue of
waiters, a reply object's caller) read under the lock of the object the call
is on, and `end` removes a thread from every such link under the same lock
before it frees the slot, so a link never names a thread that has ended. They
stamp the generation they find on the `Run` they make. The fast path is
protected through `parked`, which only a `park` carrying the slot's current
generation sets. (An earlier draft of this note had these compare the
generation too; there is nothing to compare it with, as a link holds a slot.)

## 3. Domains

A domain ends when `EXIT` is called, when any of its threads faults (until
fault endpoints exist), or when its last thread ends. Ending it:

1. marks every thread dying and kicks the cores running any of them;
2. each such core, at the thread's next kernel entry, ends the thread
   instead of resuming it;
3. when no thread of the domain runs anywhere, the domain's capabilities are
   deleted and its address space freed, as `end` does today.

Until step 3, the address space stays: another core may still be running in
it.

## 4. TLB shootdown

`Shootdown` today records the one core a process runs on. With threads, a
domain may run on several cores at once, so `running_on` becomes a core
mask per domain, set by `enter` and cleared by `stopped`; `shootdown` waits
for every core in the mask. The loom models of the protocol are extended to
two threads of one domain on two cores.

## 5. Scheduling

Unchanged in policy: per-core queues, a woken thread goes back to the core
it last ran on, stealing as today (the scheduling-context redesign replaces
this later). A new thread starts on the creating core's queue. The same-core
fast path is unchanged: it hands off between threads, whichever domains
they are in.

## 6. Faults

A fault in any thread ends its whole domain, as a fault ends a process
today, until fault endpoints (decided, not yet built) let a supervisor
handle it.

## 7. What is not in this step

- Domain and address-space capabilities, and spawning from user space.
- Fault endpoints.
- Scheduling contexts, priorities, CPU affinity.
- Per-budget limits on thread slots (they come with budget teardown, as for
  the other object pools).

## 8. Steps

1. Split the index: `Thread` gains `domain`; tables, spaces and TLB tags are
   indexed by domain, waits, timers and queues by thread. One thread per
   domain, no behaviour change; every test and the matrix pass unchanged.
2. Generations on thread slots, checked by `finish`, `park` and `timeout`
   (done).
3. `Shootdown` with a core mask per domain; loom models for two threads.
4. Thread objects and the four calls; dying threads and cross-core stop;
   domain end when its last thread ends.
5. Tests: host tests for every call and race the design names; loom for
   stop-while-running and two threads of one domain on two cores; a `threads`
   program in the matrix (several threads of one domain calling the echo
   server and incrementing a shared counter), and the fuzzers learning the
   new calls.
