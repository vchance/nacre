# A compute program and the calls that are not on the fast path

Status: proposal, for the owner. No code. Written 2026-12-31 from the
measurements of `docs/plan-mapped-files-1.md` section 12 (runs 52966938820 and
52972465456). It is to be decided together with the lent-time work, which
touches the same path.

## 1. What happens today

A CALL takes the direct switch (`Scheduler::handoff`, `core/src/scheduler.rs`
about line 2414) only with no deadline, no capabilities, and a receiver parked on
this core. A REPLY_RECEIVE takes it only when its receive has no deadline. Every
other call goes through `wake`, `run_again` and `enqueue`: the woken thread goes
to the back of its core's queue.

The file service always receives with a deadline (its periodic work: retention,
transaction age, checkpoint gap; the deadline is never nearer than 10 ms, but it is finite). So each call to
it is one general-path wake of the client. If another thread of the same
priority is runnable on that core, the client waits for it until the end of its
time slice, 10 ms (`TIME_SLICE_US`).

Measured on one core, KVM: with root spinning, each call to the file service or to
an echo thread with a deadline took 10.0 ms; with root waiting, 23 us (echo) and
82 to 86 us (file service).

Root is only the case we saw. **Any program that is CPU-bound does the same**:

| On one core | Each file call costs about |
|---|---|
| a file program alone | 85 us |
| one compute program beside it | 10 ms (the compute program's slice) |
| k compute programs beside it | up to k x 10 ms, they go round first |
| as many compute programs as cores | the same on every core: no core is free to answer |

The last row means that a machine whose cores are all busy with compute jobs
answers a file call in a time slice or more, however little the call does. A
person reading a file while a build runs would feel it as 100 calls per second.

## 2. The two changes

**Option 3: finite deadlines on the fast path.** CALL and REPLY_RECEIVE with a deadline
arm the caller's (or the receive's) timer entry, then switch directly.
- Gain: the file service's replies and every client call with a timeout (all of
  them in the libraries) go direct: about 20 to 25 us instead of 10 ms beside a
  spinner. It needs no change to any program.
- Cost, in the kernel: the fast path today writes no timer; this one does, so it
  takes the timer queue's lock or its per-core structure, and the cancel on the
  wake. About 60 to 100 lines in `handoff`, and a test for each of the ways the
  wait ends (reply, timeout, destroy) with the direct switch.
- Risk: fairness. A direct switch gives the receiver the caller's slice; a
  program that calls in a loop with a timeout can run its partner for ever
  without the queue seeing it. The slice is not reset by the switch today (the
  same bound as the fast path now), so the bound holds, but it has to be
  tested. Deadlines: a timer that fires during a direct switch must preempt as it
  does now. Lent time: a donating endpoint is already excluded from the fast
  path; this change does not touch it, but both change the order of events at a
  CALL, so they should be reviewed together.

**Option 4: run the woken thread first.** When a thread blocks right after waking
another on the same core by the general path, the woken one runs next (a bonus
that lasts one slice at most).
- Gain: the same as 3 for the replies; also covers a wake by a notification.
  It does not need the timer queue.
- Cost: a rule in the run queue and a flag that is cleared at the next slice. About
  40 lines; the effect on every scheduling test is wide.
- Risk: a program that wakes and blocks in a loop (a ping-pong pair) takes the
  core from a compute program for as long as it likes, up to the bound. It needs
  the bound, and the real-time classes must not be passed by it.

## 3. What other kernels do

(From the published designs; to be checked by whoever builds it.) seL4 switches
directly on a call and takes the caller's scheduling context along (with the
MCS kernel the server may run on the caller's budget). QNX switches directly on
a message send and the server inherits the client's priority. Linux has no direct
switch, but a woken task that has used less than the running one preempts it.
So in each of them the reply does not wait a slice behind a compute program.

## 4. Recommendation

Option 3, after the lent-time fault is explained, and with option 4's bound
(at most one slice taken from the queue by direct switches in a row) added to it.
Reason: 3 changes no program, keeps the direct switch the only way to run the
callee, and the cost of a bad case is bounded by the slice that exists today.
Tests: the echo bench of `mapped-files-measure` (callbench), with a compute
program beside it, before and after; the existing direct-switch tests; one test
for a timeout during a direct switch.

Until then: root waits (PR #238), and the libraries' file calls stay as they are.
