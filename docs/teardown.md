# Budget teardown

Status: accepted by the owner, 2026-12-14. Implements the owner's decision of 2026-12-13
(ARCHITECTURE.md section 6): destroying a budget destroys everything it paid
for, in resumable steps with TLB shootdown; remaining capabilities to those
objects return `GONE`; killing a domain means destroying its budget, which
only the budget's holder may do.

## 1. Today

Objects live by reference count. A budget goes only when everything charged to
it has gone by itself. Nothing can be taken away from a program that will not
let go: `DOMAIN_END` ends its threads and clears its table, but what it paid
for survives while anyone else holds a capability to it.

## 2. What is destroyed

`DESTROY (budget)` takes, for the budget and every budget split from it:

| Object | What happens |
|---|---|
| Domain | ended: threads stopped on every core, table cleared, space freed |
| Thread paid for by it, in a domain paid for by another | stopped |
| Endpoint | every queued or later caller and sender gets `GONE` |
| Notification | waiters wake with `GONE` |
| Reply object | a caller bound to it wakes with `GONE` |
| Memory | unmapped from every space (shootdown), then freed |
| Device, interrupt, port | unmapped, masked, taken out of the bitmap |

Then its pages go back to the budget it was split from.

Capabilities elsewhere that name a destroyed object stay in their slots and
answer `GONE`; `DELETE` frees the slot. Capabilities in transit in a queued
message arrive dead in the same way. A thread named by no surviving object
cannot be reached again, so object slots may then be reused.

## 3. Bounded steps

A budget can pay for a lot, so teardown is a sequence of steps, each bounded
(one object, or a fixed number of pages or table entries), with interrupts and
other cores let in between. First the budget is marked dying: nothing more can
be charged to it, and `DESTROY` of it again continues the same work. A
destroyed domain stops running in the first steps, so it cannot create more
while the rest is reclaimed.

Each object has a list of the capabilities in tables that name it, through
their nodes of the derivation tree (`Tree::join`), so that destroying it reads
those and no table. At most 64 of them are made dead in a hold (`DEAD_BATCH`).
Between two such holds the others still work: their holders may use, copy, move
or delete them. The object goes when the list is empty, and every step first
does again what it does for the object's kind (who began to wait meanwhile is
told). No holder can draw that out by adding to the object
again in each gap: a mapping, a DMA window, an attachment or a region of it is
refused with `GONE` once its budget is being destroyed (`refuse_doomed`; for a
device, the budget of the domain that claimed it). A `DESTROY` is answered when
its budget's own list is empty too.

## 4. Rules

- A budget cannot be destroyed by destroying its own parent's child out of
  order: the whole subtree goes, deepest first.
- Destroying the budget that pays for the caller ends the caller; the work is
  still finished.
- The root budget cannot be destroyed.

## 5. Decisions (owner, 2026-12-14)

1. **A new `DESTROY` right** on a budget capability, separate from `SPEND`. A
   parent keeps it and gives a child only `SPEND`, unless it means the child
   to be able to end itself.
2. **The caller does the work**, in bounded, preemptible steps on its own CPU
   time. If it is ended half way, any holder of `DESTROY` continues. No kernel
   background task.
3. **`DOMAIN_END` stays**, and only stops a domain's threads; destroying the
   budget is how it is removed for good.
4. **Fault endpoints first.** A server touching pages that teardown removed
   faults, and a supervisor hears of it, so fault endpoints are built before
   teardown. The unmap notice and guarded copy routines follow later.

## 6. Metrics

Budgets destroyed, objects reclaimed by kind, steps per teardown, time from
`DESTROY` to the last page returned (histogram).

## 7. Tests

Host tests for every row of the table, including waiters and running threads;
loom for teardown racing a call, a map and a thread start; the fuzzers learn
`DESTROY`; a matrix program destroys a child that will not exit, and checks
the free-page count returns. The budget's `left == total` after teardown is
asserted in the kernel.

## 8. Order

1. Fault endpoints (their own design note).
2. The `DESTROY` right, dying budgets and dead capabilities.
3. Teardown of each object kind, then the shell's `end` using it.

## 9. As built (ABI 1.5)

`DESTROY` is call 35: `(budget)`, needing the `DESTROY` right (1024). The
feature bit is `TEARDOWN` (16). `SPLIT` gives the new capability the source's
rights and `DESTROY`; a child is usually given `SPEND` alone. `GONE` for a
budget already destroyed, `NOT_PERMITTED` for the root budget (any budget
split from none). The code is `core/src/scheduler/teardown.rs`.

### Capabilities to destroyed objects

Before an object is destroyed, every capability to it in every table is
rewritten in place to a dead one (`cap::Kind::Dead`, object `cap::DEAD`,
which is no object), keeping its place in the derivation tree. Mappings,
bindings, fault handlers and waits that named the object are removed, and the
kernel asserts that the object went with the last reference. So nothing that
remains refers to its number, which may be used again at once: a stale
capability cannot name the newcomer, because it names nothing. There are no
generation counts and nothing to compare. A dead capability answers `GONE` to
every call but `DELETE` and `REVOKE`; sent in a message, or queued in one, it
arrives dead. The price is a sweep of at most 16 tables of 64 slots for each
object destroyed.

### Dying budgets

The budget named is marked dying; those below it are dying by descent (budgets
are at most 16 deep, `abi::budget::MAX_DEPTH`, and `SPLIT` answers `FULL`
past that). Nothing is charged to a dying budget, and nothing is added to what
it pays for: making objects, `SPLIT`, `ALLOCATE`, mapping its memory or into
its domains, giving capabilities to its domains, making and starting its
threads, and setting fault handlers on them answer `GONE`. Looking
(`DOMAIN_INFO`), `DOMAIN_NOTIFY` (the end it tells is the freeing the steps below finish), `DOMAIN_END`, `THREAD_STOP` and `DELETE` still work.

### Who pays for what

A thread is paid for by the budget given to `THREAD_CREATE` (a spawned
program's first, by the program's budget). A device object, which sits in the
kernel's own chunks, goes with the budget of the domain that made it.

### Steps

The calling thread does the work without returning to its program. Each step
runs under the global lock with every table, and does one of: end one domain
(at most 64 threads and 64 capabilities, as `DOMAIN_END`) or take one step of
freeing a domain that has ended (see below); stop one thread; destroy one
device; unmap at most 512 pages of one mapping (the first on the object's
ring of mapping records, in whatever domain: nothing is searched; a larger
mapping is the first again for the next step); drop an `ALLOCATE` half made
from a budget that goes (docs/realtime.md); destroy one object (a sweep of
512 slots, at most 64 wake-ups, at most 513 frames); or free at most 512
pages of memory that a budget of the subtree has **being freed**. A memory
object of more than 512 pages is not freed by the step that destroys it, nor
is a half-made allocation of that size: its tree of pages is left on its
budget's list of memory being freed (docs/limits.md 4.4 step 3), and the
budget, which the tree refers to and which is not whole while it is charged
for it, goes only after later steps have freed the list. Finding the object
descends at most 16 budgets.

What runs on the budget is found by **one pass** over the domains, then the
threads, then what each thread allocates: at most 16 domains, 64 threads and
what 64 threads allocate in a hold (the last hold of a pass goes on to the
devices and one object), and the thread that does the `DESTROY` remembers how
far it is (`SWEEP_STEP`; less in tests, so that they split a pass). One pass
is enough, as nothing a dying budget would pay for is made any more. If another
core has to let one of them go first, the pass is made again after that, and
the objects wait for it. Only then do the objects go, and of what is left only
the calling thread and its domain can still need a budget. Nothing else is
remembered: a `DESTROY` of the same budget, by anyone with the right, carries
on from where one stopped, with a pass of its own, and two may work at once;
all are answered when the budget goes.

Between steps `finish` answers `After::Work`: the core takes its pending
interrupts, preempts the thread if its timer is due, and calls `finish` with
`Event::Work`. The system call is not run again from the program; the thread
stays in the kernel with its registers saved. A step that only finds a thread
still running on another core says so, and the core runs others first. While
it waits, the caller polls: it does not block.

A caller paid for by the budget, or in a domain that is, does everything that
it can do without first, then finishes what is left in one go, without
preemption: its own domain or thread and the budgets above it, at most about
17 objects and one domain end.

**A domain's end is itself stepped** (docs/limits.md 4.3, L2 step 1). Ending
a domain stops its threads and deletes its capabilities in one hold, as
before, except that a capability with something mapped through it is only
marked being deleted (docs/limits.md 4.4, step 2) and goes in the steps;
freeing its mappings and page tables is `free_domain_step`, bounded
(docs/realtime.md section 7), and a `DESTROY` step on a domain that is
ending is one such step. A domain that ends by itself (`EXIT`, a fault,
`DOMAIN_END`) and is not freed in the first step gets a thread of its own
from the kernel to take the rest, paid by its budget and preemptible like a
`DESTROY`; the two may run at once, and the slot is freed only when no core
holds a thread that names it. When the caller of a `DESTROY` is in a domain
the budget pays for, and that domain's end takes steps, the budget is noted
in the domain and the `DESTROY` is finished by whoever takes the domain's
last step: "in one go" above then covers the about 17 objects, not the
tables.

### Metrics

Budgets destroyed, objects reclaimed by kind, and steps. The time from
`DESTROY` to the last page is not measured: the metrics have no histograms
yet.

### Limits

- A step's cost is bounded by the fixed tables, but no time bound is measured.
- Unmap notices and guarded copy routines (decision 4) are not built: a server
  touching memory that teardown removed faults.
- `REVOKE` and `DELETE` take no objects away but by their last reference
  (`REVOKE` is now preemptible, docs/revocation.md).

### A capability that is being deleted (L2 step 2)

A `DELETE` takes steps when the capability has many mappings, and the
capability is marked being deleted meanwhile. A `DESTROY` that reaches the
object first removes the object's mappings itself, by the object's ring, and
makes the capability dead in its slot with the mark kept; the `DELETE` then
finds nothing mapped and frees the slot. A `DESTROY` that reaches the
deleting thread or its domain ends them as any other, and the domain's end
finishes the deletion. Model:
`loom_the_steps_of_a_delete_racing_a_destroy_of_the_memorys_budget`; test:
`tests/mapping.rs` `a_destroy_overtakes_a_delete_in_progress`.

If the deleting thread alone is stopped (`THREAD_STOP`, or a `DESTROY` of the
budget that pays for it while its domain stays), nobody carries on until the
next `DELETE` of the slot or the domain's end. So no hold may leave somebody
waiting for the next, or a right:

- *Mappings, windows or pagers are left* (more than 16, or 512 pages): a hold
  closes an endpoint that only this capability received from, and answers
  `GONE` to everybody queued there and to the domain's own receivers
  (`tell_deleted`, as `close_ending` does for a domain).
- *Only children are left to hand up*: the capability lets go of everything,
  the object too, and is dead in its slot, as after a `DESTROY`
  (`make_dead_in_place`). Later holds move children and free the slot.

When each right ends, if the capability has more children than one hold hands
up. "First" is the hold that marks it; no call can name it from then on.

| Kind | What it let the domain do | Ends in |
|---|---|---|
| Any | Be named in a call | the first |
| Memory, device memory | Mappings made through it, executable ones too | the first 16 or 512 pages in the first, the rest in the holds after it, before any child is handed up: as before K2 |
| Memory | DMA windows made through it | the same, a window counted as a mapping |
| DMA space, the last to it | The windows of the space | the same |
| Region, the last with `CONTROL` | Its mappings | the same |
| Endpoint, the last that receives | Receiving; its pagers | the first; the pagers 16 a hold, as before K2 |
| Notification | Waiting | the first |
| Interrupt | The binding made through it | the first |
| Ports | Using the ports | the first |
| PCI function | Keeping it claimed and attached | the first: it goes with the last of the others |
| Budget, reservation, thread, domain, service | Keeping the object | the first, likewise |
| Reply | Answering | the first: none is derived from it |

What `MAP_INTO` put in other domains from the capability does not end: it goes
to the capability it was derived from, or to nobody if there is none, in the
first hold that leaves no mapping in the way.

A hold that leaves children may drop the last reference to a large memory
object, if those children are all dead. Its pages are freed by the next holds,
before anything else, and the call answers when they are free
(`Deletion::owed`; `tests/regions.rs`
`a_delete_in_steps_answers_when_the_memory_it_let_go_of_is_free`). Only the
call that let go of it waits: another `DELETE` of the slot, after that thread
was stopped, may answer while the pages are still charged.

A call, or a fault that a fault handler has taken, waits for its reply object,
which the `DELETE` does not touch: it can still be answered
(`a_fault_already_taken_is_answered_after_the_endpoint_has_gone`). A region's
page fault, queued or taken, fails with `GONE` when its pager is closed. A
taken one whose pager is left for a later hold can be answered until then.

Tests: those named `…_is_never_finished` in `tests/regions.rs`,
`tests/devices.rs` and `tests/dma.rs`; model:
`loom_a_delete_of_the_last_receiver_in_steps_racing_a_send`.
