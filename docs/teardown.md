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

## 8. Order

1. Fault endpoints (their own design note).
2. The `DESTROY` right, dying budgets and dead capabilities.
3. Teardown of each object kind, then the shell's `end` using it.

## 6. Metrics

Budgets destroyed, objects reclaimed by kind, steps per teardown, time from
`DESTROY` to the last page returned (histogram).

## 7. Tests

Host tests for every row of the table, including waiters and running threads;
loom for teardown racing a call, a map and a thread start; the fuzzers learn
`DESTROY`; a matrix program destroys a child that will not exit, and checks
the free-page count returns. The budget's `left == total` after teardown is
asserted in the kernel.
