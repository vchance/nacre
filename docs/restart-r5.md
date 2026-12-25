# Restart stage R5: the storage drivers are supervised

Status: **built** (2026-12-22). Stage R5 of `docs/design-restart.md`, on top of
R3 (`docs/restart-r3.md`). This note says what was built, what the kernel code
says of the note's unverified items, and where it differs.

## What it does

In the supervised second start (not the first, which may format) the root task
supervises two services with `nacre_supervise` (`Supervisor::<2>`, new
`new_firsts`): the driver (`block` or `nvme`, instance 0 is the first start) and
`files` (depends on the driver). Code: `user/src/bin/root/supervise_storage.rs`
(its own module, so that N6's network supervision in `root.rs` does not meet it).

* **The root task claims the function** before the first driver starts
  (`claim_function`), keeps it, and gives the driver a copy in slot 2
  (`nacre_blk::driver::FUNCTION_GIVEN`). The driver does not `PCI_CLAIM`, so its
  end does not spend the function. The driver keeps `CONTROL` for `PCI_INFO` and
  `DEVICE_MEMORY` (the BAR is made by, and goes with, the driver's budget). Taking
  `CONTROL` away is for the separate supervisor.
* **A driver's death:** end `files` (the cascade; no `RELEASE`, the driver is
  gone), `DESTROY` the driver's budget, look at the function with `DMA_INFO`
  (not `ATTACHED`, no windows; else the pair is given up and the function never
  attached again), policy, backoff, start the next instance with a fresh budget,
  wait for its `serving` signal (slot 3), `INFO` (feeds the latch), ask it for a
  fresh range of the same extent (`RANGE`; the old range died with the old
  budget), start `files` at its next instance (uncounted). The driver endpoint is
  kept with `RECEIVE`, so callers queue during the gap.
* **Prints** (the matrix reads them): `root: ended the storage driver, as the
  test asked`, `root: driver instance N reaped: the function is detached, 0
  windows, F IOMMU faults on it`, `root: driver restarted (instance N)`, `root:
  files restarted (instance K, after the storage driver's end)`, `root: stale
  driver capability of the dead file service: refused (...)`.
* **Sessions at the driver** (precondition from R3): `OPEN` of another badge while
  a session is open is answered `FULL`; only the session's own badge replaces it.
  New op `RELEASE` (11, words[0] = badge), accepted only on the supervisor's badge
  (`SHUTDOWN_BADGE`): it ends the session if that badge opened it. Root sends it
  after a files instance ended and before its budget is destroyed (replaces R3's
  `INFO` round trip: same ordering, the driver is serial), and for `CLIENT_BADGE`
  (the first start's storage manager and range client) before instance 1. This is
  the note's "root revokes, driver treats it as dead", made explicit. Host tests in
  `nacre-blk` (`open_allowed`, `release_ends`).
* **Per-instance nodes:** files keeps R3's nodes. The driver's endpoint copy is
  given directly (it derives nothing from it); the driver capabilities clients
  hold are the files instance's `client_badge(instance)` node, revoked with the
  instance. The stale-capability check: before the old files instance is ended,
  root derives a probe from its driver node, and after the new driver serves, a
  call through it must fail (`NoCapability`: seen).
* **Driver argument** (`nacre_blk::driver`): mode (low byte: 0 serve, 2 report, 3
  zero as before, 4 shutdown-only), `READ_ONLY` (bit 8), `FUNCTION_GIVEN` (bit 9),
  instance (bits 16..).

## NVMe safety, per instance

* The GPT guard, the serial pin, the window and the gate run in every instance
  (`bring_up`/`run` are unchanged); the matrix counts the guard line once per
  instance (`kills + 1`) and the host compares every byte outside the gate.
* **Sticky read-only:** root keeps a `Latch` (`nacre_supervise::Latch`): after each
  instance's `INFO`, `WRITES_REFUSED` sets it and it never clears. Later instances
  get `READ_ONLY`: they withdraw the gate after their own guard ("an argument
  lowers authority, never raises it"), and root asks for a read-only range if a
  writable one is refused. The latch also treats a read-only build as "refused",
  which changes nothing. **Not exercised in the guest** (it needs a table that
  changes between starts); host-tested latch, code read.
* **The zero stick** is a kernel of its own and is never supervised.
* **`files` never formats on a restart** (`ROLE_DISK_RANGE`), and from instance 2
  sends `FLUSH` before it opens the pool (skipped on a read-only device); the
  matrix requires the line `files: instance K flushed the device before it opened
  the pool`. After a crash, anything not covered by a completed `FLUSH` is unknown.
* **`RANGE` (W0)** is answered only to `SHUTDOWN_BADGE` (root, in `fresh_range`
  too: it uses `RANGE_BADGE`) and `RANGE_BADGE`, which root gives `store` for
  `RANGE` alone: every other call on it is `NOT_PERMITTED`. Any other badge asking
  `RANGE` gets `NOT_PERMITTED`.
* **`SHUTDOWN`** keeps its badge rules; root sends it to the unbadged endpoint it
  keeps, so it reaches whichever instance is current (matrix: exactly one `nvme:
  shut down: flushed`, after the last `nvme: serving`).
* **Give-up (decision 6), built:** the policy gives up (6th death in 10 minutes, or
  a function that did not detach): `files`' endpoint closes (clients get `GONE`);
  for NVMe with an intact function, the driver is started once with
  `SHUTDOWN_ONLY` and no clients: it brings the controller up (serial pin, window
  checks), flushes, shuts down and ends. Line `x86-nvme-restart-giveup`.

## The note's unverified items (section 14), by reading the kernel

1. *A held function can be re-attached and re-armed by another domain:* yes by the
   code. `dma_attach` refuses only if `held.space` is set; the end of a space's
   last capability runs `empty_step`, which unmaps windows, detaches (`held.space
   = None`) and frees tables. `MESSAGE` needs only `claimed`, which stays true
   while the object is held; the old `Interrupt` object frees with the budget and
   calls `pci_message_drop`. Seen: three to five restarts per run, both drivers.
2. *DESTROY order* (of a space or function that outlives no domain; a domain that ends is
   in "Ordering" below): windows first (each `drop_window` unmaps and waits for the
   IOTLB), then `dma_detach`, which clears bus mastering **first**, then clears the
   context entry and waits for the invalidation, then tables. Safe by
   `docs/iommu.md` 5: pages are not reused before the invalidation. An unconfirmed
   unit leaves the space broken with `held.space` still set, which root sees as
   `ATTACHED`.
3. *Device state across the restart:* virtio: `reset_first` (already in `block`,
   waits for status 0) runs before the attach; QEMU runs show 0 IOMMU faults and
   intact pools after 3 kills per run. NVMe: `disable` (`CC.EN`=0, wait `RDY`=0)
   runs before the attach and handles a controller left enabled. What a
   *real* controller does with its volatile cache on `CC.EN`=0 is **not checked**
   (QEMU only); the design stays "unknown", and files flushes first.
4. *Lookup of a commit by id:* not touched.

## Harness

`kill-target=driver` (and `giveup`) in the boot options (`kills::parse_options`);
`restart-test` kernel unchanged for virtio. NVMe: feature `nvme-restart-test` (=
`nvme-write` + `restart-test`); `restart-test` with `nvme-write` otherwise is a
`compile_error!`, and the kernel's `build.rs` refuses the feature unless the
gate's serial starts with `NACRE-QEMU-`. Lines: `x86-virtio-blk-restart` (3
seeds, then one run with the stale files-session client and a driver kill),
`x86-nvme-restart`, `x86-nvme-restart-giveup`. All check the pool on the host
(`nacre-fs check`, churn counter at least the last answered commit), reaped
function detached, 0 windows, 0 IOMMU faults, one flush line and one refused stale
capability per kill.

## Divergences and deferred

* **The first start is not supervised** (it may format; a driver death there is
  the old behaviour). So the **store hop** is not killed: `store` has ended before
  the supervised phase. A restart in the first start needs the cascade through
  `store` and a decision about a cut format.
* The driver's instance numbers are its own (boot instance 0); `new_firsts` was
  added to R2's crate for that.
* The driver still receives `CONTROL` (see above); the first instance gets no
  ready signal (the first start waits on `store`).
* The partition's extent is read from the range root holds (`RANGE_INFO`), not
  re-parsed from the GPT: the new instance re-applies its own window checks to
  the same blocks.
* `files` sessions are not kept across a driver restart with `files-rewire=off`; by default they are (rewire, `docs/restart-w2.md`).
* `bench` second start stays unsupervised, as in R3.
* Slots: the root task has 32; finished helper domains are now deleted at once.
* Not run: the sticky read-only path in the guest; a real controller's cache;
  the full matrix.

## After review

* **Order of a driver's death:** `files` is stopped (`DOMAIN_END`), the driver's
  budget is destroyed (windows gone, bus mastering off), and only then the files
  budget, whose session buffer was mapped in the driver's space. A driver run
  under the test kernels prints `drv: begin write|flush N` and `drv: done N`
  around each write and flush (`nacre_blk::driver::TRACE`); the matrix requires at
  least one end of the sweep to land with a `begin` and no `done`, with 0 IOMMU
  faults still. (Seed 5: 1 of 9 kills.)
* **`RELEASE` that fails** is kept (`nacre_supervise::Pending`, host-tested) and
  tried again before every files start; the list is cleared when the driver dies.
* **The latch fails closed:** an `INFO` that fails or times out, or an instance
  killed between serving and `INFO`, counts as `WRITES_REFUSED`
  (`Latch::observe_report`, host-tested), so later instances start read-only.
* A files start that fails after a cascade, or after its own death, goes through
  the same restart loop (backoff, give-up with the endpoint closed).
* `files_died` first looks at the driver: if it has ended, the driver's path is
  taken and nothing is sent to it.
* `shutdown_only` honours `READ_ONLY`. A function that is not held, or whose mark
  differs from what the driver's own scan saw, is refused loudly. Without a
  function of the supervisor's own the pair is given up at once.
* The stale-capability probe proves only that revoking the instance's node
  revoked what hung from it (the probe is derived from that node).
* A given-up pair tells `virtio_steps` that the driver endpoint is closed, so no
  `SHUTDOWN` is derived from a deleted slot.

### Ordering: the device is blocked before any client sees `GONE`

Found in review, now closed in the kernel. Before: `end_domain` deleted the
driver's endpoint and reply capabilities in its hold, which woke blocked clients
with `GONE`, while the DMA space and window capabilities stayed until
`free_domain_step` and the device kept mastering the bus until `empty_step`
reached it. A client could see `GONE` and reuse a session buffer the device
could still write.

Now `end_domain` calls `detach_ending(d)` first, before the threads are
cancelled and before any capability is deleted. It marks the domain's space and
function capabilities as deleting (so two of its own to one space do not look
held elsewhere), then, for each space it holds the last capability to and each
function it holds the last capability to, calls `detach_space` (the
`empty_step` detach, factored out): `Space::detach` turns bus mastering off,
clears the context entry and waits for the invalidation; `held.space` goes to
`None` and `counts.detached` is counted once. Bounded by `dma::SPACES`, one IOMMU
wait each, inside the hold.

Guaranteed: for every way a domain ends (exit, fault, `DESTROY` of its budget,
the same code), no thread is made runnable by the end of a DMA domain, by the
endpoint closing or a reply object going, before each device attached to a space
that only that domain could use is blocked and its in-flight DMA drained. Host
test `a_clients_gone_is_never_before_the_drivers_device_is_blocked` (an ordering
log in the fake IOMMU, `fake_dma::Step`) and two more.

Holders that are themselves ending or doomed (a `DESTROY` of a budget that a
thread is still doing ends one domain a step, letting go of the lock between;
a budget marked dying whose `DESTROY` was dropped has no such thread, and what
is in it is live) do not count as "still held": the
driver's end blocks the device without waiting for theirs (`survives`; tests
`a_co_doomed_holder_does_not_keep_the_device_open_past_the_clients_wake`, on the
driver's budget and on one below it). A trusted function, which no IOMMU stands
in front of, is told to stop mastering the bus (`DmaHost::pci_quiesce`, the
command register) in the same place; nothing it has already asked for is drained,
as nothing could be.

A domain that is ending, or whose budget is dying, can neither `DMA_ATTACH` nor
`DMA_MAP` (`GONE`), so a doomed holder cannot attach a blocked device again
before its own end (test `a_doomed_holder_cannot_attach_the_device_again`).

Not guaranteed, by design: a space or function a *live* domain still holds a
capability to keeps its device attached (that holder may use it), and the
windows made through the dead driver's own space capability stay mapped, so a
client told `GONE` may still see its buffer written by that device, until the
steps that free the domain unmap them (not done in the end hold: there is no
bound on how many windows there are, each a wait; the holder is the device's owner
now); the driver's
windows are otherwise unmapped later, in steps (each with the usual wait, as the
device is attached), and the memory is reused only after. The device's interrupt
line and MSI message are dropped when their objects go, after bus mastering is
off (a blocked device raises none). AArch64: no `DmaHost` is implemented
(`dma_attach` refuses), so there is no DMA space to detach there; an SMMU path
will need the same call first.

### Known limit: how long `driver_died` blocks

It runs inline in the supervision loop. Worst case: a backoff (up to 10 s), a
driver that never serves (`DRIVER_PATIENCE`, 120 s) and ends only on
`DOMAIN_END` (10 s), the calls to the new driver (`INFO`, `RANGE`: 45 s each),
and a `RELEASE` (45 s). While it runs nothing else in the loop is served. Once
net supervision (N6, `netsup.rs`) shares a loop with this, an event of the other
service waits that long; the two need either separate waiters or this to become
a state machine. Not done here.

## Kills aimed at a request in flight (flake fix)

The matrix line `x86-virtio-blk-restart` required that at least one end of the
driver in a sweep land between a `drv: begin` and its `drv: done`. The kill
time was a delay drawn from the seed, so whether it hit a request depended on
the speed of the host; on a slow CI runner it failed after the extra seeds too
(605 s).

Now the kill is aimed. A traced driver (boot options file present) is given a
second signal, slot 4, bit `DRIVER_INFLIGHT`. Every 8th traced write or flush
signals it, then holds for 40 ms: before it asks the device (even rounds) or
after the device answered and before `drv: done` (odd rounds). On a kill
request the root task (driver target only) waits for that bit and ends the
driver at once, so the end lands in the held request. The bit left from before
is not taken: the root's event wait has cleared it. If no request comes in 1 s
(the last kill of a run, when the client has nothing more to ask) the driver is
ended anyway and the root prints `(no request in flight)`. The matrix needs at
least one end in flight per boot, which no longer depends on timing; usually 2
of 3 kills are in flight, the last one is not. The extra-seed retries are gone,
so the line costs its four boots and no more. The file-service kill target is
unchanged (it keeps the seeded delay). `x86-nvme-restart` uses the same
driver code and the same check.

## A driver that ends itself

A driver whose device does not stop when told to (NVMe: `CC.EN` = 0 and
`CSTS.RDY` does not drop within `CAP.TO`, at most 3 s; virtio-blk: a reset
that does not read status 0 within 1 s) may still master memory the session's
DMA window maps. It does not answer: it **ends itself** (`nvme: the controller
did not stop when told to; ending so that bus mastering is turned off`,
`block: the device did not stop ...`), and root sees a driver end like any
other (`root: the storage driver (instance N) ended`): the pair is rewired
or restarted, the dead budget reaped with the function detached.

Ordering. `exit` ends the program's domain; the kernel deletes its endpoint and
reply capabilities at once (a waiting client's call fails then) but frees the
DMA space and its windows in a later step (`end_domain`, `free_domain_step`),
so a client could be told before bus mastering is off. The driver therefore
**deletes its DMA space capability first** (`user::delete`): the last
capability's end runs `empty_step`, which unmaps the windows and detaches the
function with bus mastering cleared first (item 2 above), and only then
`exit`. I did not change the kernel's order; if `delete` of the space
is not synchronous in that way on hardware, the kernel would have to
clear bus mastering before it deletes a dying domain's capabilities. Not
shown: the delay between the two on real hardware.

Test: the test kernels' options image takes `driver-stuck=N`
(`nacre_supervise::kills::parse_driver_stuck`); root gives the first driver the
request number in its argument (`nacre_blk::driver::with_stuck`) and the driver
reads it only if it is also traced (the options image), so no stick build
carries it. Root also gives the first driver a notification (slot 5) and
signals it when the client's churn first asks for a kill (`root: the driver's
end is armed`); the driver counts its writes and flushes from that signal, so
that N (40 in the matrix) lands inside the churn whatever the boot's timing.
At its Nth write or flush after it the driver ends itself as above, root
acts on no kill of the client's, and the matrix lines `x86-nvme-stuck` and
`x86-virtio-blk-stuck` require the line, root seeing the end, 0 IOMMU faults,
the file service rewired (not restarted) and the pool intact.

## Vectored calls (S3, `docs/design-storage-perf.md` section 9)

A `WRITEV` is several writes inside one call, and the driver may be ended at
any of them. What the rules above need of it:

* **The stuck count is per extent, the traces per batch.** Both drivers take a
  batch at once (S4b, S4c), and `drv: begin write N` / `drv: done N` surround the
  whole of it. `driver-stuck=N` counts extents (and flushes); those before the one named are written. A kill is aimed at every 7th
  traced request, which is held 40 ms: 7 so that each of the four requests of a
  checkpoint gets its turn. It is held before the device is asked, after it has
  answered or, for a batch, with half of it written (`drv: half N`), so a
  kill lands inside a batch: the first half is in the drive's cache, the second was
  not sent, and nothing has been answered. (An unaimed kill may find up to 16 in
  flight, each of them unknown.) The engine's rule
  is the one it already had: everything not covered by a completed `FLUSH` is
  unknown (`docs/design-restart.md` 5.4), and the pool is reopened in place on
  the new driver, flushed first, and a durable commit is answered by head versus
  `commit_target` (`docs/restart-w2.md`). An interrupted batch is never answered
  `OK` and is never sent again: the client's `write_many` returns the error, the
  checkpoint fails, and the queue of that checkpoint is discarded.
* **Reset before attach** is untouched: no batch is posted before the device is
  reset and the DMA space attached; a new instance answers an old client's
  `WRITEV` `INVALID` (no session), which the file service reads as the loss of the
  instance (`nacre_blk::instance_lost`).
* **A batch holds the buffer.** A batch is one call: the client's buffer is not
  reused until the answer or the driver's end, as for a `WRITE`. The batch's own
  budget (`VECTOR_BUDGET_NS`, `docs/storage-waits.md`) keeps the driver's time
  under the client's wait.
* **Sessions and `RELEASE`** are as before: the driver serves one call at a time,
  so a `RELEASE` never meets a batch in flight.
