# Rewire stages W2 and W3: `files` survives a restart of the storage driver

Status: **built** (2026-12-22). Stages W2 (virtio-blk) and W3 (NVMe) of
`docs/design-rewire.md` (sections 4.2, 4.3, 5, 7 and 10), on R5
(`docs/restart-r5.md`) and W1 (`docs/restart-w1.md`). This replaces, for the
`files` <- driver edge only, R5's rule that the file service is ended and
restarted with its driver. `net`, `store` and the clients of a restart of `files`
itself are not touched (the design's "do not rewire" list stands).

## What it does

When the storage driver (`block` or `nvme`) ends, the root task no longer ends
`files`. It destroys the old driver's budget (windows unmapped, bus mastering
off, tables freed, the function checked detached with no windows, as in R5)
**while `files` runs**, starts the new instance, takes its `INFO` into the
write latch, asks it for a fresh range, and sends `files` `REWIRE` (op 33, only
on the badge `proto::REWIRE_BADGE`, which only root holds) with a copy of that
range. A volume of several partitions (`docs/design-strands.md`) has a session and a range for
each: the one `REWIRE` brings all the ranges, in the order of the first start, and `files` takes
all or none. Steps 1 to 4 are done for each, 5 once for the drive.
`files` keeps its process, its sessions, its handles, its derived
grants and its clients; it:

1. checks the range (`range_info`: the same block count as the pool's; no write
   right if the supervisor's latch says read-only; a pool that was read-only
   does not become writable: `attach::may_rewire`),
2. asks the new driver `INFO` (the logical block size must match; its
   `READ_ONLY`/`WRITES_REFUSED` flags fold into the read-only decision),
3. `OPEN`s it with the **same** session buffer (the new driver holds no session
   of anyone; the old one went with its budget),
4. proves the range's end (the first block past it is refused),
5. `FLUSH`es (unless read-only), as an instance that starts after a crash does,
6. opens the pool again **in place** (`Service::rewire`: F-20's reopen): the
   generation's reopen half goes up by one, open transactions and demand maps
   are gone, sessions and handles stay, and the pool is **not** marked
   `unproven` (design decision 6: two quick ends of the driver do not make the
   pool read-only for the rest of the boot),
7. answers `OK`; then answers the request the loss interrupted and the calls
   that waited, in order.

Root counts `files` ready/kept only on that `OK` (the answer is the end of the
gap, as in W1). Nothing is restarted, so `files` stays at its instance; the
policy's instance numbers do not move (`policy.rewired`, host test
`files_keeps_its_instance_across_driver_rewires_and_the_fallback_is_the_next_number`).

## Noticing, and Detached

`files` does not poll. A device call that says the driver **instance** is gone
puts it in **Detached**: the call died with the driver, or a queued call was
received by a new driver that has no session and no range of ours, and was
answered `INVALID` (`nacre_blk::instance_lost`, host-tested: a medium error, a
read-only or retired device (`GONE`, `TIMEOUT`) and a call that merely ran out
of time are the device's own and take R5's old path: the pool fails and is
opened again, or is read-only). Only the supervised partition's device
(`ROLE_DISK_RANGE`) is rewirable; the storage manager's and the in-memory pool
are not.

Detached is also entered when the periodic work (a checkpoint) meets the loss.
While Detached **nothing touches the device or the pool**: no tick, no
checkpoint, no retention pass, no `OPEN` (answered `FULL`, nothing done), no
request. The pool's `Fs` stays failed in memory (`Service::detached`, the
device's new `BlockDevice::lost`); it is not reopened on the dead device, which
would only fail and discard it. A host test counts the calls a lost device
receives after the loss: zero, including from `tick`.

A `REWIRE` that arrives before `files` noticed (an idle service) is served
if the old driver is really gone (below). A `files` that waits more than
`DETACH_PATIENCE_NS` ends itself (`files: ... did not come back in time`). The patience is longer than
the root task's **worst** restart of a driver: every attempt root makes in one
incident (`nacre_supervise::MAX_FAILED_STARTS` = 5: after five starts in a row
that never served, root gives the pair up, `root: the storage driver did not
serve in 5 starts in a row: given up`; the policy's own window does not bound
them, since a driver that is started again and again sees the early deaths leave
its 600 s window), each a backoff of up to 10 s, 120 s to serve, 10 s to end one
that did not and 20 s to reap its budget (`ROOT_DRIVER_ATTEMPT_NS` = 160 s), and
the two calls after it: 950 s in all (`attach::DETACH_PATIENCE_NS`; root's `const`
assertions tie it to `DRIVER_CALL_WAIT_NS`; `docs/storage-waits.md`). If it ends all the same while
root is rewiring, root takes it as a **failed rewire** (`policy.rewire_failed`,
the cascade's restart, uncounted), not as a death of its own (reviewed: it was
counted before, and five such waits would have given `files` up).

A `REWIRE` that arrives while `files` is attached asks the old driver first (a
read of block 0 on the old range and session): one that answers is not gone, and
`files` refuses (`INVALID`; root falls back to the cascade) rather than throw
away what it has not made durable; one that does not answer in time is not known
to be gone either, and is refused the same way, with a line that says so (a hung
instance, not "still answers"); one that does not (gone, or a new instance
answering the old session `INVALID`) is the loss it had not noticed. A disk call
that times out and then finds a new driver answering `INVALID` inside the reopen
that follows a failed pool is the same loss: the pool is left as it was, waiting
(not reopened, not marked `unproven`, the generation not moved), not half-recovered.

## Clients' calls: parked

`files` has one endpoint and receives in order, so it cannot wait for the
supervisor's message alone. While Detached a session's call is **parked**: its
reply object stays bound to the caller, and `files` receives with a new one
(design 4.3, open question 1: held in the run, see below). At most one call per
session is parked (a session's client is blocked in its call), at most
`SESSIONS` in all; any other call is answered `FULL` at once (nothing was done).
The client sees a pause, not an error, up to its own deadline; a parked call
whose client has gone is answered `NO_SESSION`/`Gone` as ever. The decisions
are the pure `nacre_files::attach::Attachment` (host-tested, with a proptest
against a model: every call answered at most once, parked calls in arrival
order, the interrupted request first, bounded, nothing served while detached
except the supervisor's `REWIRE`).

## The request that was running (design 5.2)

`files` is the only party that can know the outcome, because after the reopen
it sees the pool. `Service::request` keeps the request the loss interrupted
(slot, label, words, the pool's last checkpoint when it began;
`Service::take_interrupted`). After the reopen, once (`attach::resolve`,
`Service::resolve`):

| Request | Answer |
|---|---|
| Read-only (`READ`, `LOOKUP`, `STAT`, `LIST`, `VERSIONS`, `OPEN_AT`, `AT_TIME`, `COMMITS`, `SYNC`, `INFO`, `MAP_VERSION`) | Run again **once** (bytes copied out of the session buffer again, as for any request); a second loss during that run answers `FAILED`, never a third run (a request that ends the driver is not run again and again) |
| `COMMIT DURABLE` | By the checkpoint the commit **itself** was making (`Fs::commit_target`, set after any space was made): `OK` with the commit's number and id (and the **new** generation) iff the reopened pool's head is exactly that number **and** the pool was read from a device that was flushed, and a new root written by this instance has then been flushed (`docs/filesystem-format.md`, "The root an opening reads is in doubt"; a read-only pool answers `FAILED`); `ABORTED` if it is the number before (or the commit never got to its own checkpoint: the transaction went with the reopen); `FAILED` and an alarm line (`files: WRONG, the pool after the rewire is older…`) if the pool is older than the request began on, or is none of those numbers |
| `COMMIT` (not durable) | `ABORTED` (nothing of it reaches the device by itself); never `OK` |
| anything else | `FAILED`: it may have landed (it commits by itself) and its answer (a handle, an offset) cannot be made again. **Never run again.** |

The design's check "the id is the one `files` made" is not done: the id is
only known after the checkpoint, so the sequence is compared. `before + 1` is
**not** the commit's number when it first made a checkpoint to reclaim space
(`Fs::commit`, `reclaim`): that checkpoint is `before + 1` and the commit's own
is later, so a driver that ends during the second would have been answered `OK`
for a transaction that is not in the pool (review of aaa657a, defect 1). The
pool now records the number its commit's own checkpoint makes
(`commit_target`, cleared at the start of each request); the program keeps it
with the request. Host test `a_commit_that_made_space_first_is_not_landed_by_the_space_checkpoint`
(a crowded pool, another session's unsaved atomic commit beside it, a loss at
every device call, with and without the write applied): `OK` only when the
transaction is in the pool **after a power cut**; the sweep sees OK, ABORTED,
and a loss between the space checkpoint and the commit's own.

**A batch is one request** (S3, `docs/design-storage-perf.md` section 9). A
checkpoint's node and chunk writes go to the driver as one `WRITEV` (or several),
the roots as another, with a `FLUSH` between and after. A loss in the middle of
one leaves any subset of its extents in the drive's cache (the driver posts them
in order today and may post them together after S4; the engine cannot tell), and
the call fails: `write_many` returns the error, the checkpoint fails, the pool is
failed and, after the loss, opened again in place. The table above is unchanged:
`COMMIT DURABLE` is `OK` only if the head is exactly the commit's target and the
pool was read from a flushed device, so extents that did not land can never make
an `OK`, and nothing is sent again (a lost call's batch is not retried; the
queued writes of the failed checkpoint are discarded with it). Host test
`a_loss_in_the_middle_of_a_batch_leaves_any_subset_and_is_never_an_ok_for_what_did_not_land`
sweeps the loss over every device call of a durable commit with fifteen subsets
of the lost batch landed.

**A read-only new device is not flushed** (the driver refuses `FLUSH` on a range
with no write right). The reopened pool is then read from what the drive holds,
cache included: a root record the old driver left in the cache is read, and a
power cut takes it away. `Service::rewire(device, flushed)` knows; unflushed
(and the drive has a volatile cache) a durable commit is never `Landed`: it is
answered `FAILED`; `ABORTED` is still answered when the pool does not hold it.
Host test `a_durable_commit_is_not_landed_from_a_cache_nothing_flushed`; the host
rig has a volatile-cache model (`Drive`: writes sit in a cache a flush empties
and a power cut loses; a driver's end does not touch it), and the loss sweeps
power-cut after every `OK`.

A pool **older** than the one the request began on (an answered checkpoint is
not there, or an older root was opened) is not `ABORTED`: it is `FAILED`, with
the alarm line above. Exactly-once: the pool never runs a mutation twice; the
library never retries (`design-restart.md` decision 6); `ABORTED` and `LOST` mean
what they meant. Host test: a loss at **every** device call of a durable commit
(also with the write applied and not answered) answers `OK` only if the commit is
in the pool and `ABORTED` only if it is not, never twice, the pool checking
clean; the sweep sees both.

`SYNC (g, n)` of a commit of the earlier generation answers `LOST` (the
generation went up), even for a commit that landed (design 5.3, W4 not built).
A commit the rewired service itself answered `OK` for carries the new
generation and is good in it.

A request the loss met **before it began** (the periodic work found the driver
gone in front of it, in `request`'s own tick) is not answered `FAILED`: nothing of
it ran, so it is kept (`Interrupted.ran == false`) and run after the rewire,
whatever it is.

The library (`user::files::Session`) gains `reopened`: an answer that carries a
generation (`INFO`, `BEGIN`, `COMMIT`, `SYNC`) of the same instance and a higher
reopen count sets it, and `generation` follows (design 6.3, about 20 lines).
`restarted` is for a session that was lost and opened again; a kept session is
`reopened`.

**The pool must be the same pool.** A rewire records the pool's identity and last
checkpoint when the driver went (`settle`, and the reopen in `recover` that finds
the driver gone, which drops the pool and so keeps them apart). A reopened pool
with another identity (a driver bound to another disk of the same size), or at a
checkpoint **below** the recorded one (an older root opened because the newest did
not read, or a copy), is refused: `RewireError::NotThePool`, `files: WRONG, the new
driver holds another pool…`, nothing served, nothing written, the expectation kept
for the next attempt; root falls back to the cascade. Read-only or not, no request
need be in flight. Host tests `a_driver_on_another_disk_is_not_the_pool` and
`a_pool_rolled_back_is_not_taken_back`.

A request run after the rewire (one that never began, or a read run again) is
answered through the same follow-up as any request (`Server::outcome`): the
snapshot `MAP_VERSION` hands the client, `UNMAP_VERSION`'s end of the mapping, the
answer's bytes into the session's buffer, the durable-commit time. Only the
throttle (`Service::delay`) is not applied to it. Host test
`a_version_mapping_is_answered_the_same_when_it_is_run_after_a_rewire` (the
service's half: the bytes; the program's half is the shared `outcome`).

A pool that was read-only stays read-only on a device that takes writes: the
reopen is read-only if the device says so **or the pool was** (a pool opened
read-only by F-20's second failure, an older root, the supervisor's latch), whatever
the new range says (`Service::rewire`; the pool's own flag, kept across the loss).
The range must also start where the first one did (`may_rewire`: `blocks` and
`start`); its `origin` is **not** compared, since a driver instance makes its root
range afresh and a root's origin is its own id, so it differs by construction.

## Root (`user/src/bin/root/supervise_storage.rs`)

* Option `files-rewire=on|off|refuse` in the boot options
  (`nacre_supervise::kills::parse_files_rewire`, default **on**). `on`:
  `policy.set_rewirable(FILES, DRIVER)`. `off`: R5's cascade, unchanged (the old
  matrix lines write `off`). `refuse` (test only): a rewire is planned and counted
  refused without being tried, so the fallback runs.
* `driver_died`: the policy's plan is taken first (`policy.died(DRIVER)`); if
  it says `Rewire` for a running `files`, `files` is not ended; the budget goes
  (`reap_driver`), the new driver starts and serves, the latch is fed, a fresh
  range is made, then `rewire_files`: one call, `REWIRE`, with a copy of the
  range derived READ-only (`REWIRE_ANSWER_NS` = 120 s, above `files`' own work
  limit of 100 s, `REWIRE_WORK_NS`, which every call it makes honours, so a
  `files` that fails says `FAILED` before it is given up on; and both under
  `files`' wait for root). `OK`: `policy.rewired(FILES)`, `root: files rewired
  (driver instance k)`. A refusal, a failure, a timeout or an ended `files`: `root:
  the file service did not take the new driver; ending it, as the cascade does`,
  `files` is ended and reaped (the new driver releases nothing it never held; a
  `files` that ended by itself while it waited is the same: uncounted),
  `policy.rewire_failed(FILES)` gives the uncounted restart at the next number,
  and R5's restart path runs with the fresh range.
* A `files` that ended on its own at about the time of its driver is its own
  (counted) death, not a failed rewire (`policy.died(FILES)`), as W1's `net`.
* **A start of the driver that fails**: the policy's second plan supersedes the
  first rewire (W0), `owed_plan` keeps the first decision; `files` is left
  running (detached) until a driver serves. If the driver is **given up**, or
  its function is not clean, `files` is ended first (`end_waiting_files`), then
  `give_up_driver` closes its endpoint and (NVMe) runs the shutdown-only start
  as R5 does; no waiting `files` stays alive beside it.
* **Notifications are not lost.** Root waits on the events only by mask
  (`wait_serving`, the in-flight wait) or takes everything (the main loop);
  `REWIRE` is one call that waits on no notification, so a death of the new
  driver or of `files`, or the client's end, while it blocks stays in the
  notification and is the next iteration's (state is read from the domains, not
  from the bits). Root blocks in `REWIRE` for at most 120 s and serves nothing
  meanwhile, as in `driver_died` today (R5's "known limit").
* The stale-capability probe of R5 is not taken when `files` is kept (its
  driver node is the live one's, not a dead instance's), and so is not printed.
  A fallback after a failed rewire does not take it either.
* The kill harness: `kill-target=driver`, `files-rewire=on`: the restart-role
  client gets `wiring::KEEP_SESSION` (bit 48 of its argument) and keeps its
  session; a second client (`ROLE_READER`) reads `/churn` on a session of its own
  the whole time.

## NVMe (W3)

The drivers are unchanged (`nvme` and `block` answer the same calls), so W3 is
the same code on another driver, and the same rules, which the NVMe line
exercises:

* **Per instance, untouched.** The partition-table guard, the serial pin, the
  window and the write gate run in every driver instance (R5); `files` presents a
  range of the **new** instance (the old range, and any range of another origin,
  is `INVALID` in the driver: `presented`, `docs/restart-r5.md`). The matrix
  counts the guard line `kills + 1` times and compares every byte outside the
  gate after the run.
* **Sticky read-only.** Root's latch (`nacre_supervise::Latch`) is fed from each
  instance's `INFO` before the rewire; `REWIRE` carries it, and `fresh_range`
  asks for a read-only range if a write one was refused. `files` computes
  `read_only` itself from the flag, the range's write right and the driver's own
  `INFO` flags, and **refuses** (`INVALID`, root cascades) a rewire that would
  take a read-only pool to writable (`attach::may_rewire`, host test); a rewire
  that crosses into read-only opens the pool read-only and answers writes
  `READ_ONLY` (host test `a_new_driver_that_takes_no_writes_gives_a_read_only_pool`).
  Not exercised in the guest (it needs a table that changes between driver starts,
  as in R5): host test and code only.
* **Old instance's queued commands.** The assumption is that the new driver's
  bring-up resets the controller before it serves (NVMe `CC.EN` = 0, wait `RDY` = 0;
  virtio device reset, wait for status 0), so no write the old driver queued is
  completed by the controller **after** the request is resolved: the pool is read
  and the interrupted commit decided from a drive that the reset has quiesced, and
  `files`' `FLUSH` follows the reset. If a drive finished such a write later, a
  commit answered `ABORTED` could still land: the one case this note cannot
  exclude, as R5's cascade cannot (`design-restart.md` 5.4).
  The same holds for the **old** driver's own retire (`nvme-retire-wait`): a
  retire used to clear `CC.EN` and answer without waiting for `RDY` = 0; it now
  waits, and a controller that does not stop ends the driver (budget destroyed,
  bus mastering off) before anything is answered. The virtio driver resets and
  waits for status 0 after a request that did not finish, and ends the same way.
  Not shown on hardware or with a slow-resetting emulation.
  By the code it holds as far as the host can say: the old budget's `DESTROY`
  turns bus mastering off first (`docs/restart-r5.md` 2), so the controller can no
  longer read a queued command's data or write a completion; the new driver
  resets the controller (`CC.EN` = 0 and `RDY` = 0 for NVMe, a virtio reset
  waiting for status 0) **before** it serves, and root sends `REWIRE` only after it
  serves, so `files`' `FLUSH` is after both. Seen on QEMU only: 0 IOMMU faults, every
  `OK`-answered commit present. **Not verified**: whether a real drive finishes
  writes it had already taken into its internal queue after `CC.EN` = 0 and
  before the `FLUSH` (the `FLUSH` that follows orders after any it still
  holds, which is what the design relies on, `design-restart.md` 5.4); no hardware run.
* **No write before the new instance is ready.** `files` makes no device call
  while Detached; the new driver serves only after its guard (the `serving`
  signal), root asks `INFO` after that, and the first call `files` makes to the
  new instance is `INFO`, then `OPEN`, then (for a writable device) `FLUSH`. A
  call `files` made on its own before `REWIRE` (an idle service that had not
  noticed) goes to the new driver with a range and a session of the old one and is
  refused (`INVALID`); it can write nothing. The gate is never widened: no new
  authority is handed to `files` (a copy of the one range, with write only if
  the old one had it and the latch is clear).
* **`SHUTDOWN`** keeps its badge rules and its one run at the end.

## Matrix

* `x86-files-rewire` (virtio) and `x86-nvme-rewire`: `kill-target=driver
  files-rewire=on`. One client session kept across N kills (never lost),
  `files: rewire i: kept, generation g -> g'`, `SYNC` of every commit of the old
  generation `LOST` and of every commit the new generation answered `OK`, every
  durable commit answered present (also checked on the host: `nacre-fs check`,
  `churn` at least the last answered), `root: files rewired (driver instance
  k)` per kill, no `root: files restarted`, one `files: reattached` and one
  flush line per kill, the pool opened as a start once, at least one end that
  interrupted a request (`files: the storage driver is gone under a request`),
  a second reading session that saw the pool opened again, 0 IOMMU faults and
  the function detached with 0 windows at each reap, and, for NVMe, the guard
  and the gate `kills + 1` times and the disk unchanged outside the gate.
* `x86-files-rewire-fallback` and `x86-nvme-rewire-fallback`:
  `files-rewire=refuse`: R5's cascade lines instead, and `root: the file service
  did not take the new driver` once per kill.
* The old lines (`x86-virtio-blk-restart`, `x86-nvme-restart`,
  `x86-nvme-restart-giveup`) write `files-rewire=off`: the cascade stays tested.

## Divergences, unverified, deferred

* **Decision 3** (park) holds: a thread keeps one call bound and receives with a new
  reply object; the run kept **two** bound at once (the interrupted request and
  the receive that took `REWIRE`) plus the reader's parked calls. The kernel's
  limit past that is **not** shown; `PARK_MAX` is 8. A `create_reply` that fails
  answers the call `FULL` (nothing done).
* **Open question 2** (a DMA space under a live lender): shown again on QEMU's
  VT-d, with `files`' 512 KiB buffer mapped in the old driver's space while
  `files` runs: 0 faults, the next transfers correct. Not shown on hardware.
* **Open question 3** (any other call that mutates the pool outside a commit):
  every non-commit mutating call is `FAILED`, never run again; nothing is assumed.
* **W4** (`COMMITTED (id)`, the old-generation `SYNC` table) is not built.
* A request that finds the driver gone **between** two device calls of its own
  (a durable commit's data written, its root not) is the case the host sweep
  covers at every point; in the guest the kill lands where it lands.
* `OPEN` is `FULL` while Detached: a client that opens a session during the gap
  is refused, not parked (design 4.3).
* The fuzz target `files` (`fuzz/fuzz_targets/files.rs`) drives the file
  service with the design's `DeviceLost`/`Rewire` events at any device call,
  beside the proptest model and the device-loss sweep.
* **Not run:** a real controller's cache on `CC.EN = 0` (open question 8:
  flushed first as R5 does), the sticky read-only path in the guest, hardware, the
  aarch64 kernels (no disk driver there).
