# Restart stage R3: the root task supervises the file service

Status: **built** (2026-12-22). Stage R3 of `docs/design-restart.md` (which
lives on the branch `design-restart` and is not changed here). This note says
what was built, and where it differs from the design note.

## What it does

The second start of `files` in `virtio` (`user/src/bin/root.rs`,
`supervised_files`) is supervised: the file service on the data partition's
range, through the driver, never formatting. It is the start that matters to
a client after the first boot.

* The root task keeps the service's **budget** (with `DESTROY`), the
  **endpoint** (with `RECEIVE`, so it never closes while root holds it), the
  root grant, and one **instance node** per instance: a child of the endpoint
  from which the instance's own copy is derived.
* It learns of a death by `DOMAIN_NOTIFY` (R4), one notification for the
  service's end, its "serving" signal, the client's end and the test's kill
  request.
* A restart is: the domain is `ENDED`; `DESTROY` its budget; `REVOKE` its node
  (session and grant capabilities it derived die with it; the root grant is a
  sibling and survives); ask `nacre_supervise` (R2) what to do; wait out the
  backoff; split a fresh budget; give a fresh node, the driver capability with
  `nacre_blk::client_badge(instance)`, the range and the readiness signal;
  start with `wiring::argument(ROLE_DISK_RANGE, instance)`.
* Instance numbers: the first start is 0 and this start is 1 (as before), so
  the policy is `Supervisor::new_at([spec], 1)` (new in R2's crate). A restart
  is 2, 3, and so on, never reused.
* Crash loops: backoff 0, 100 ms, ... as the crate says; 5 restarts in 10
  minutes and it gives up, prints `root: files given up after N restarts`,
  deletes its endpoint (the last `RECEIVE`), so every client's call is `GONE`.
  Seen working in a run where a bug made every new instance exit.
* The client library (`user/src/files.rs`): `Error::Restarted` (a request whose
  session capability answered `GONE`/`NO_CAPABILITY`: outcome unknown, session
  closed, **never retried**), `Error::session_lost()`, `Session::endpoint()`,
  and `Session::reopen(grant, previous_generation)`, which opens again through
  the root grant (the call waits for the next instance, since root holds the
  endpoint) and sets `restarted` when the generation differs. A given-up
  service gives `Call(Gone)`.
* The driver binds a session to the badge that opened it
  (`nacre_blk::session_allows`, `blockserve.rs`): `READ`, `WRITE`, `FLUSH`,
  `DISCARD` and `DERIVE` from another badge are refused; a new `OPEN`
  replaces the session. `INFO` from a caller that is not the session's owner
  gets the four words and does not copy into the old session's buffer (that
  copy, into memory a dead client's budget had taken, used to retire the
  device).

## The kill harness

* Kernel feature `restart-test` (= `block`, x86-64): the boot options file's
  text becomes a seventh image, `options`. The root task reads
  `kill-seed=N`, `service-kills=N` (default 3, at most 5; the seed at most 32 bits, root says what is wrong with an option it cannot read: each kill is an own restart, and the policy gives up on a sixth in ten minutes) and
  `restart-test=stale` (`nacre_supervise::kills::parse_options`, host-tested).
* With it, the second start's client is `ROLE_RESTART` (or `ROLE_STALE`)
  instead of the second reader. The client draws its own schedule from the
  seed (`kills::gap`, `kills::skew_us`: pure, host-tested), commits durably,
  and signals the root task, which ends the service with `DOMAIN_END` and
  restarts it. The client signals again only after it has seen the previous
  restart. After each restart the client checks that every commit it was
  answered for is in `/churn`, that nothing newer than it asked for is, and
  that `SYNC` of a commit of the old generation answers `LOST`.
* `scripts/test-matrix.py`: `--service-kills N` (default 3) beside `--kills`,
  `--seed` for both. Lines `x86-files-restart` and `x86-files-restart-stale`
  build the stick per run, with the options file. Both also check the pool
  on the host (`nacre-fs check`, and the churn counter is at least the last
  answered commit).

## A dead instance's request in the driver

The driver serves one request at a time, and a dead instance may have one in
flight, into a buffer its budget pays for. Destroying the budget under it
would fault the transfer and, as the driver was, retire the device for every
later instance. Two defences, both built:

* Root makes one round trip to the driver (`INFO`) after `ENDED` and before
  `DESTROY`: the driver answers it only after it has finished the request.
* A copy into a client's buffer that went ends that client's session, not the
  device (`nacre_blk::Fault`, `retires_device`; host-tested). Only a device
  fault retires the device.

## R5 preconditions

* The driver's `OPEN` replaces the session for **any** badge. That is safe
  only because the supervisor has ended and destroyed the old instance of a
  client before it starts the next. It must not be widened to two live
  clients, and a supervisor of drivers (R5) must keep the order.
* Each instance's driver capability hangs from a node of its own (badged
  `client_badge(instance)`), revoked with the instance.

## What the harness shows

The client's round is a durable commit of `/churn` and a non-durable one of
`/atomic`. Root delays the end by a seeded 0 to 11 ms while commits go on,
and the client logs the step it lost the session in. After each restart it
checks: every durable commit answered is there; `/atomic` holds a commit
that a durable one covered, whole (its hash holds), and at most one more; a
non-durable commit that was answered and not covered may be gone; `SYNC` of
any commit of the old generation answers `LOST`. `x86-files-restart` boots
three seeds in a row and fails unless at least one kill of the sweep landed
among a request (lost in a write or commit, or a commit that landed and was
not answered).

## The storage bench

The `storage-bench` kernel's second start (the bench's reopen client,
`ROLE_BENCH_REOPEN`) is **not** supervised: it measures, and a restart would
measure something else. `restart-test` and `storage-bench` exclude each
other. The restart roles are `ROLE_RESTART` 10 and `ROLE_STALE` 11 (the bench
has 8 and 9). The `INFO` round trip root makes before `DESTROY` waits
`nacre_blk::DRIVER_CALL_WAIT_NS`, as every client of the driver does.

## Where it differs from the design note

1. **Only the second start is supervised.** The first start (through `store`,
  may format a blank partition) runs as before. The note's "never-format role"
  for restarts is `ROLE_DISK_RANGE`, which the supervised start already is.
  Supervising the first start needs the cascade to `store` (R5).
2. **The seed comes through the boot options file as an image**, read by the
  root task, as the note says, but the kernel hands the file's text over as
  an image named `options` rather than a new parsing step in the kernel; the
  kernel does not parse `kill-seed`.
3. **The kill is requested by the client** (a signal the root task waits on),
  not drawn by root from the count of commits it is told of: root is told of
  none. The schedule is a pure function of the seed that both could compute.
4. **The driver answers `INVALID`** to a call whose badge is not the session's,
  not `NO_SESSION`: the block protocol has no such answer, and `INVALID` is
  what it answers when there is no session.
5. **The per-client driver badge is `client_badge(instance)`**, `CLIENT_BADGE`
  for instance 0 and the instance number above bit 31 otherwise.
6. **Readiness is only the "serving" signal** (`wiring::SERVING`), used for
  the policy's healthy reset. A start that never signals is not yet treated as
  a crash by patience (note section 7, "Readiness"); the client's own deadline
  catches a service that never comes back.
7. **No DMA-space check** (step 5 of 6.1): the file service owns none. It is
  for the drivers, R5.
8. **`-stale`:** after a restart, every session of the old instance is gone, so
  the note's "a second client's session is untouched" cannot mean a session
  of the old instance. The line checks what can be checked: a call through
  the kept old capability answers `GONE` (or `NO_SESSION`), is never answered
  `OK`, also with a new session open; the new session has its own generation
  and its own data.
9. **`Error::Gone`** (a buffer that went) is kept as it was; `Restarted` is
  what a request answers when the capability itself did. `session_lost()`
  says "either".
10. **`files` itself** has no readiness patience and no watchdog (R8).

## Not done here

The drivers' restart and the cascade (R5), the network (R6, R7), the
watchdog (R8), rewire (R9). `x86-virtio-blk-restart`, `x86-nvme-restart`.
Attribution of a poison request (open question 3 of the note) is untouched.

## Tests

Host: `nacre-supervise` (`new_at`, the schedule, the options text),
`nacre-blk` (`client_badge`, `session_allows`). Guest: `x86-files-restart`,
`x86-files-restart-stale`; `x86-virtio-blk-persist`, `x86-virtio-blk-crash`
and the NVMe lines run the supervised start without a death.
