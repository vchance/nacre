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

- `THREAD_CREATE (budget, domain, destination)`: a new, stopped thread in the
  caller's domain, its capability in slot `destination` (ABI 2.0; it was
  `(budget) -> slot` when built). Costs its share of an object chunk.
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

Per-core queues; a woken thread goes back to the core it last ran on. As
first built, idle cores stole work and a new thread started on the creating
core's queue. Since `docs/realtime.md` 7a no core steals, and `THREAD_START`
puts a thread that has no scheduling context on the next core in turn. The same-core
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
   domain end when its last thread ends (done).
5. Tests (done): host tests for every call and race the design names; loom for
   stop-while-running and two threads of one domain on two cores; a `threads`
   program in the matrix (several threads of one domain calling the echo
   server and incrementing a shared counter), and the fuzzers learning the
   new calls.

## 9. As built (steps 4 and 5)

Where the build differs from, or settles, what sections 2 and 3 say.

**Calls.** `THREAD_CREATE (budget, domain, destination)` (20; `(budget) -> slot` as built), `THREAD_START (thread, entry,
stack, argument)` (21), `THREAD_EXIT ()` (22), `THREAD_STOP (thread)` (23);
`rights::CONTROL` (a new right, 256, which is all a thread capability has and
needs); `feature::THREADS`; `VERSION` 1.1. There is no `kind::THREAD`: a
thread is not made by `CREATE`, since it needs a free slot of the fixed table
of threads and belongs to the caller's domain. `THREAD_START` also refuses (as
`INVALID`) an `entry` or a `stack` that is not an address of program memory
(`stack` may be the end of the space, being a top). `GONE` says the thread
ended; `INVALID` says it is not stopped, or is another domain's.

**A thread that was made and not started** is in the state `Stopped`: its slot
is taken (`alive`), its generation is counted, it has no context and is on no
queue. It is a thread of its domain but not a live one: the domain ends when
the last *started* thread ends (`THREAD_EXIT`), as nothing could start the
rest. `THREAD_STOP` of it frees the slot at once, and so does the end of its
domain. **`DELETE` of the capability to it does not**: the slot stays taken,
though nothing can start the thread any more, until one of those two. What a
program that makes threads and drops them unstarted can take is bounded by its
budget's share of the thread table (`LIMITS`: `NO_MEMORY` past it), and the
table of 64 is shared by every program, so that share is what keeps one from
taking the rest. A program that means to give such a slot back stops the
thread before it deletes the capability.

**Two flags on a thread's record**, both under its lock: `running` (a core
holds it, from `admit` or the start of `finish` to the `park` or `let_go`
that lets it go) and `dying` (marked to end, never un-marked). Whoever marks a
thread reads `running` in the same step, so it is told whether a core holds it.

- A thread no core holds is ended on the spot (`retire_thread`): it leaves its
  wait, its queued entry is taken back (`Host::dequeue`; a core that took it a
  moment before is refused by `admit`, which also refuses a thread of an
  earlier use of the slot), its slot is emptied and the generation stays.
- A thread a core holds is marked and its core kicked (`Host::kick`). The core
  ends it at its next entry: `finish` does not make the call of a thread that is
  marked; `park`, `let_go` and `interrupted`, which a core calls only after it
  has left the thread's page tables, end it. Run queues are sized for a thread each
  and one entry more per core, since an entry of a thread that ended while a
  core was about to queue it is left, and refused at `admit`.

**A run queue holds names, not registers.** An entry is a `ThreadId`. The
thread's context is one value, in its record or with the core that runs it:
`admit` moves it to the core under the record's lock, and `let_go` or `finish`
give it back only after the core has left the program. So no core can run or
overwrite a context another still uses, and the queues cost a few bytes an
entry.

**`THREAD_STOP`** takes the global lock as every such call does. For a thread a
core holds, the caller blocks (`State::Stopping`) and is woken, with success,
by `retire_thread` when the target's core has ended it; several stoppers of one
target are kept as a mask. It does not spin: the target's core needs the global
lock, which the caller holds, to end the thread, and a blocked caller costs
its core nothing. Two threads that stop each other cannot wait for ever: each
that is marked is ended by its own core without making its call, and
a stopper that is itself ended is skipped when its target stops. A thread that
stops itself does what `THREAD_EXIT` does.

**Domain end** (`Locked::end_domain`). Every thread is marked; those no core
holds are ended; capabilities are deleted; the other threads' cores are kicked.
If a core other than the caller's holds a thread, the domain stays in its
`ending` state, with its address space, until the last of those threads has been
ended by its core (`retire`), which frees it. The argument is in the comment on
`end_domain`: a thread is ended only after its core has switched to the kernel's
tables, and the space is freed only when no thread is left, so no core can be
in it. The caller's own thread, if it is the only one held, is ended at once and
the tables it has active are dropped first, as before. `end_all`, for when
nothing can run, frees every domain at once.

The capabilities of a dying domain go at the start, so a call another thread
had begun finds an empty table, and one it makes later is never made.

**Not done.** Per-budget limits on thread slots. A thread that runs on and
on in a domain that has ended is ended only when its core next enters the
kernel (the kick, or its timer): a core is not preempted in the kernel.

**Tests.** `core/src/tests/threads.rs` (every call, stop of a blocked, queued
and running thread, `EXIT` with threads on several "cores", the last
`THREAD_EXIT`, faults, shared capabilities, IPC by two threads, mutual stop,
the slot table), two loom models (a stop racing the target's own call; a domain
end racing a thread finishing on another core), the two fuzzers, and the
`threads` program in the matrix.
