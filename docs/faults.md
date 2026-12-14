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
answer (histogram).

## 7. Tests

Host tests for delivery, each answer, forged messages, handler death and
revoke; loom for a handler answering while the domain ends; the fuzzers learn
the call; a matrix program that handles its child's fault by mapping the page
and resuming, and another that ends the child. The shell reports a crashed
program.
