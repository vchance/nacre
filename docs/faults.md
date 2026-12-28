# Fault endpoints

Status: accepted by the owner, 2026-12-14. Implements the owner's decision of 2026-12-13
(ARCHITECTURE.md section 7): faults are delivered to a per-thread fault
endpoint, set by whoever created the thread; the thread stops and the
supervisor may resume it, change it or destroy it. Comes before budget
teardown (docs/teardown.md, decision 4).

## 1. Today

A fault (bad address, illegal instruction, forbidden operation) ends the whole
domain. Nobody is told but the kernel's log, and whoever asks `DOMAIN_INFO`
later.

## 2. Delivery

`FAULT_HANDLER (thread, endpoint, badge)` sets where a thread's faults go; it
needs `CONTROL` on the thread and `SEND` on the endpoint. The capability is
held by the thread, not placed in its domain's table, so a program cannot
redirect its own faults.

When a thread faults, the kernel stops it and queues a message on the
endpoint as if the thread had called: the handler's `RECEIVE` returns the
badge and the words

| Word | Contents |
|---|---|
| 0 | kind: memory, illegal instruction, breakpoint, other |
| 1 | the address, for a memory fault |
| 2 | the instruction pointer |
| 3 | read, write or execute; and the thread's stack pointer's page |

and binds the handler's reply object to the stopped thread. A fault is marked
in the message so a program cannot forge one with an ordinary `CALL`.

## 3. The answer

The reply says what to do:

- **Resume:** run again from the faulting instruction, or from a new one the
  reply names. A handler that maps the missing page first (`MAP_INTO`) and
  resumes gets the access retried.
- **End:** end the thread or its domain.

A handler may also just keep the thread stopped, and end it later with
`THREAD_STOP` or `DOMAIN_END`. If the reply object is deleted unanswered, the
thread ends.

**A recovered fault never reaches a handler (ABI 3.6).** A domain may name
one range of its code (`RECOVER`, `docs/ipc.md` 4.15 and decisions 49 to
51). A fault reading or writing memory, taken at an instruction in that
range, is not delivered: the thread runs on at the address the domain gave,
with the address it could not reach. The test is made before the thread's
handler or its domain's is looked for, so a supervisor that set a handler
to see a child's faults, or to map its pages lazily, is not asked about
these. The child gains no authority by it. What the supervisor can see is
the count: recovered faults are counted for the domain, apart from the
four below, and printed in its exit line. A fault fetching an instruction,
an illegal instruction and a breakpoint in the range are delivered as ever.

## 4. Failures

- The handler's endpoint closes (its receiver dies) or is revoked: treated as
  no handler.
- A fault in a handler goes to the handler's own handler; a thread cannot be
  its own, so a chain ends.
- A thread stopped on a fault is ended like any other by `DOMAIN_END`, `EXIT`
  or, later, teardown.

## 5. Decisions (owner, 2026-12-14)

1. **With no handler, a fault ends the whole domain**, as today, since a
   crashed thread may leave shared data half-written and locks held. This
   replaces the earlier wording that only the thread is killed.
2. **A domain has a default handler** as well. `FAULT_HANDLER` also takes a
   domain capability with `CONTROL`; every thread of the domain uses the
   default, including threads it creates itself, unless one is set on the
   thread.
3. **Registers later.** A handler learns the fault and can resume, optionally
   at a new address, or end. Reading and writing all registers comes with a
   debugger.

## 6. Metrics

Faults delivered, resumed, ended and unhandled, per domain; time from fault to
answer (histogram). Since ABI 3.6 also faults recovered, per domain: those a
recovery range took, which are none of the four.

## 7. Tests

Host tests for delivery, each answer, forged messages, handler death and
revoke; loom for a handler answering while the domain ends; the fuzzers learn
the call; a matrix program that handles its child's fault by mapping the page
and resuming, and another that ends the child. The shell reports a crashed
program.

## 8. As built (ABI 1.4)

`feature::FAULTS` (8). Code: `core/src/scheduler/faults.rs`; the message, the
answers and the call are written down in `abi/src/lib.rs` (`fault`,
`info::FAULT`, `call::FAULT_HANDLER`).

**The call.** `FAULT_HANDLER(target, endpoint, badge)`, call 34. `target` is a
thread or domain capability with `CONTROL`; `endpoint` an endpoint capability
with `SEND`, or `NO_SLOT` to remove what was set. The kernel keeps a capability
derived from the one given, in the thread's or domain's record and in no table.
It is a child of the one given, so `REVOKE` of that one or of an ancestor
removes it; deleting the one given leaves it.

**The message.** Info is `info::FAULT | info::CALLED` with label 0. Only the
kernel sets `FAULT`: `CALL`, `SEND`, `REPLY` and `REPLY_RECEIVE` answer
`INVALID` to it. Words: kind (0 memory, 1 illegal instruction, 2 breakpoint,
3 other); address (memory faults, else 0); instruction pointer; stack
pointer's page with the access (1 read, 2 write, 3 execute, 0 none) in its low
12 bits. On AArch64 a `brk` leaves the instruction pointer on the
instruction, so resuming there faults again; on x86-64 it is after the `int3`.

**The answer** is the reply's label: 1 resume (word 0 zero, or an address in
program memory to go to), 2 end the thread, 3 end the domain. Capabilities, a
nonzero unnamed word, another label or an address outside program memory make
it badly formed, which ends the domain. A resumed thread's registers are those
it faulted with. Ending the last started thread ends the domain, with
`how::FAULT`; an ended domain's `how` is `FAULT` in every case here.

**Losing the handler.** A thread's own handler is tried first, then its
domain's; a lost one (endpoint closed, capability revoked, removed or
replaced) counts as not there, and so does one that nothing could answer as
things are when the fault is delivered ("Chains end"). So an own handler whose
only receiver waits on a fault that has yet to move to another handler is
passed over if the domain's handler is good then, and the fault stays with the
domain's. This applies when the fault is raised and while
it is queued: a queued fault is delivered again, to what is there now, and ends
the domain if that is nothing. Once received, the fault is bound to the reply
object, and only that object's death (which ends the thread) affects it.

**Chains end.** A fault can be queued only if a thread could still receive it:
a domain holding `RECEIVE` on the endpoint has a thread that is not itself
waiting for a handler, or one whose own fault can still be answered, or no
thread yet. Otherwise the endpoint counts as no handler, so a program that is
its own handler with no other thread, or a ring of faulted handlers, is ended
rather than left waiting. This is found by looking through the capability
tables, when a fault is raised and after anything that takes away a thread or a
capability. It does not see a handler that is alive but never receives: that
thread stays stopped until ended.

When several faults can no longer be answered at once, or a fault being taken
finds no handler, no domain is ended until the rest has been moved. First,
every queued fault that only has to go to another handler is taken back, and
counts at both its handlers until it is delivered. Then the region faults
(`docs/pager.md`) that nothing can answer fail, one at a time, everything being
looked at again after each: one that its domain recovers runs on, and may be
able to answer the others. Which of them fails first is not promised. Those
whose pager is gone all fail. So, as the one exception to one at a time, do
the waiters of a region that is given a new pager and cannot be delivered to
it (`redeliver_pager_waits`): each is marked as failed before anything is
looked at again. A core takes its deadlines in order of time, as its queue is
sorted (`docs/ipc.md` 4.13). Equal deadlines, and those on different cores,
are taken one at a time, in no promised order, with all of this after each.
Only then are the faults delivered, the one being taken first, and a domain
whose fault finds no handler is ended.

**Known limit: the order can decide who is ended.** Where region faults are
stuck on each other's domains, which one fails first can decide whether a
domain is ended: one can be ended although another order would have kept it.
In a run of the model this was so in 15 of 17,975 worlds (smallest: seed 7971).

**A faulted thread** waits as a caller does, in the endpoint's queue or bound
to a reply object, without a deadline and on no run queue. `THREAD_STOP`,
`EXIT` and `DOMAIN_END` end it like any waiting thread.

**Locks.** The fault path, and a call that answers a fault, hold the global
lock and every table, then take endpoint, reply object, link and thread in the
ranks of `docs/ipc.md` section 4.13. An answer to a fault never takes the
same-core fast path. Ending a thread or domain takes other objects' locks, so
what an answer or a lost object asks for is noted and done once those are let
go, before the global lock is.

**The shell** is the default handler of every program it runs: a second thread
receives their faults, prints `shell: <n> <name> crashed: ...` and ends the
program. `run crash` shows it. `root` runs `lazy`, maps the page its first
write misses and resumes it, and ends it at its second fault.

**Metrics.** Per domain: faults delivered, resumed, ended (by an answer or a
deleted reply object) and unhandled (the domain ended for want of a handler);
`LAYOUT_VERSION` 4. A fault delivered again is not counted as delivered twice.
The time-to-answer histogram is not built: there are no histograms yet
(`docs/metrics.md` section 6).

**Not built.** Reading or writing registers beyond the instruction pointer.
