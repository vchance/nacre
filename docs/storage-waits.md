# Storage waits and the one-chunk read cache

Status: describes `storage-s1`. Constants live in `blk/src/call.rs`
(`nacre_blk`); the orderings are pinned by host tests (`wait_order_tests`
in `nacre-blk`, `clients_outwait_the_driver` and
`a_split_call_is_held_to_one_budget` in `nacre-nvme`).

## Waits

A client must outwait every bounded wait of what it calls, so a driver that
ends a call with `TIMEOUT` is always heard and a failed call ends as an error.

| Wait | Value | Used by |
|---|---|---|
| NVMe command | 5 s | `nvme` controller |
| NVMe Flush | 30 s | `nvme` controller |
| NVMe shutdown (`SHST`) | 10 s | `nvme` controller; `shutdown` is a Flush then this: 40 s |
| NVMe transfer budget | 30 s for all commands one read/write splits into | `nvme` controller |
| NVMe retire (`NVME_RETIRE_PATIENCE_NS`) | 3 s (or `CAP.TO` if less) | after `CC.EN` = 0, until `CSTS.RDY` = 0; added to every call that ends in a retire |
| vectored call budget (`VECTOR_BUDGET_NS`) | 5 s for the extents of one `READV`/`WRITEV` | the driver (NVMe `Controller::transfer`, virtio-blk `nacre_blk::Requests`): no extent is started after it; answers `AGAIN` with the index of the first extent not posted; nothing in flight, the device healthy; the client sends the rest (at most 16 resumes, then `Timeout`) |
| virtio-blk completion (`VIRTIO_PATIENCE_NS`) | 2 s | `nacre_blk::Requests`: until the next request completes, with up to 16 in flight |
| virtio-blk flush (`VIRTIO_FLUSH_PATIENCE_NS`) | 30 s | `nacre_blk::Requests`: a flush, alone in flight |
| virtio-blk retire (`VIRTIO_RETIRE_PATIENCE_NS`) | 1 s | the reset after a request that did not finish, until status 0 |
| `DRIVER_CALL_WAIT_NS` | 45 s | `store`, `bound` calling a driver |
| `STORE_CALL_WAIT_NS` | 60 s | `files`, calling `store` or the driver |
| `ESP_CALL_WAIT_NS` | 60 s | `esp`, calling `store` |

Worst cases of a call that ends in a retire, each under `DRIVER_CALL_WAIT_NS`
(45 s): Flush 30 + 3 = 33 s; the transfer budget 30 + 3 = 33 s (a command's
5 s is cut to what is left of the budget); shutdown, a Flush then `SHST` then
a retire, 30 + 10 + 3 = 43 s (the caller's wait, `DRIVER_CALL_WAIT_NS`, is 2 s
more); virtio 2 + 1 = 3 s, its flush 30 + 1 = 31 s. If the controller does not stop within the retire
wait the driver ends itself and answers nothing, so no client reuses a
buffer the controller may still master (the clients' wait is never reached
by a retire). `clients_outwait_the_driver` (`nacre-nvme`) and
`a_client_outwaits_what_it_calls` (`nacre-blk`) pin these sums; `STORE_CALL_WAIT_NS`
(60 s) and `ESP_CALL_WAIT_NS` are above the whole.

Root waits twice `DRIVER_CALL_WAIT_NS` for `store`'s partition discovery: the
first failed call ends discovery, so one call at its longest plus the time to
give up bounds it. With two or more Nacre partitions it also looks at what
they hold (`docs/storage.md`). There a bad block does not end it, so the looking has a
time of its own (`nacre_store::may_look`): 20 s shared equally between the partitions
(`LOOK_NS`), and no read begun more than 40 s after the first (`LOOK_MOST_NS`): 40 + 45 = 85 s
with one call at its longest. What was found by then counts.

A vectored call (`docs/design-storage-perf.md` section 9) has up to 16
requests in flight. On NVMe one 30 s transfer budget covers the whole call (33 s
with the retire; the sum below is the looser one). On virtio-blk the 2 s start again
with each completion, so the last 16 may take 32 s: 5 + 32 + 1 = 38 s; the budget keeps the whole of it
bounded: the last extent started may take its own worst (a retire at the end:
NVMe 30 + 5 + 3 s in the conservative sum), so a batch is at most
5 + 38 = 43 s (5 + 30 + 5 + 3), under `DRIVER_CALL_WAIT_NS` (45 s) with a **2 s
margin**; `a_client_outwaits_what_it_calls` pins both sums. These are sums for
one call: a driver serves one at a time, so a client whose call waits behind another's
worst batch can give up first. A batch cut by its
budget leaves no command in flight and is answered `AGAIN`, not `TIMEOUT`: the
client sends the rest (`nacre_blk::send`), so a slow drive costs calls, not a
failed pool (a `TIMEOUT` fails the pool, and a pool that fails before its first
successful checkpoint is reopened read-only; the copy of its root that an
opening with no room for a tree writes is not one).

The root task's `SYNC` to the file service's first start (`finish_first`)
waits one `DRIVER_CALL_WAIT_NS` (45 s) for the whole request (`off` asks again
every 5 s, for three times that). The first checkpoint after an opening makes more flushes than one
later: four where the device has no `FUA` (before the first write, after the
trees, after each ring) and two with it, and two or three more where the pool
also records what the opening made free (`docs/filesystem-format.md` 7). A
drive slow enough to use up the wait makes `finish_first` report the first
start "in doubt" although it completes: a false warning, not damage. No
timeout was raised.

Consequences, as designed: a wedged driver process blocks the single-threaded
`files` service for up to 45/60 s a call; a drive with a small MDTS fails a
large call after the 30 s budget and is retired, as after any timeout.

A buffer is reused after a client-side timeout (pre-existing): `files` and
`store` give up on a call while the driver may still be using the session
buffer. A timeout retires the NVMe controller, and `files` reopens through a
new `OPEN` after a driver restart, but a driver that is merely slow keeps the
buffer until it answers.

## The one-chunk read cache

`Store::read_chunk` (`fs/src/store.rs`) keeps the last file chunk read, named
by address, length and hash, so reading a file in pieces smaller than its
chunk reads each chunk from the device once. Limits:

- It keeps runs of at most `RUN_KEPT` = 256 KiB. Chunks may be up to 1 MiB
  (`CHUNK_SHIFT_MAX`); for those the cache is silently off. The default chunk
  is 128 KiB.
- It does not detect media corruption that appears between two reads of the
  same chunk: the second read is answered from memory. `check`, `scrub` and
  node loads use `read_run` and always read the device.
- It is dropped by every `write_run`, flush, root write and `device_mut`, and
  a reopening starts empty. A `write_run` is now queued (S3) and reaches the
  device in the next batch; a read of a queued block sends the queue first, so a
  cached chunk never outlives a write it should have seen.

## Session buffer

`files` (`DISK_PAGES`) and `store` (`MAX_PAGES`) both use `nacre_blk::SESSION_PAGES`
(128 pages, 512 KiB); a build fails if they could disagree.

## The checkpoint gap and group commit

Constants in `files/src/service/group.rs` (`nacre_files::service::group`),
the service's policy and not a driver wait:

| Constant | Value | Meaning |
|---|---|---|
| `CHECKPOINT_GAP_NS` | 20 ms | At most one checkpoint this often (F-16); the first after an idle period is not held |
| `CHECKPOINT_EVERY_NS` | 5 s | Changes not yet durable are made so after this long |
| `DRAIN_MAX` | 8 (`SESSIONS`) | Requests already queued that are taken before a due checkpoint |
| `REPLY_OBJECTS` | 9 (`SESSIONS` + 1), at most | Reply objects, one pool: one to receive with, one for each call kept, of either kind (applied and waiting for a checkpoint, or kept while the driver is gone). Made when wanted, only while more than `MAKE_ABOVE` (5) of the 32 capability slots are free, and given up (or the group's checkpoint made) when fewer than `SHRINK_BELOW` (3) are, so that a full set of sessions can always open; the program refuses to start with fewer than `SESSIONS` + 3 free after its heap |

Durable commits that arrive within one gap share one checkpoint
(`docs/design-storage-perf.md` 4.13). The wait a client sees is therefore up
to the gap plus the checkpoint, and a driver call inside the checkpoint is
bounded as above; a parked client must outwait both: its deadline is at
least `STORE_CALL_WAIT_NS`, far above 20 ms plus one checkpoint, but a
client that gives a `files` call a shorter deadline may time out before the
group's checkpoint and then find its commit durable.

## The waits of `off`

`off` in the shell (`docs/terminal.md`) has root call the file service for at most
`FINISH_PATIENCE` (three `DRIVER_CALL_WAIT_NS`, 135 s: a checkpoint is several driver
calls), in calls of `FINISH_ONE` (5 s) each: between two root sees whether the service
or its driver has ended, as neither would answer then. A `SYNC` asked again does what is
left. In all, from root taking up the request to its answer:

| Wait | At most |
|---|---|
| The `SYNC` (`FINISH_PATIENCE`, and the call that is under way then) | 140 s |
| The end of the file service (`wait_end`) | 10 s |
| The driver's `RELEASE` of the service's sessions, one for each partition: one wait for them all (`DRIVER_CALL_WAIT_NS`) | 45 s |
| `SHUTDOWN` (`DRIVER_CALL_WAIT_NS`) | 45 s |
| The end of the driver (`wait_end`, twice) | 20 s |
| **Sum** | **260 s**, about four and a quarter minutes |

A restart that is under way is finished first, with waits of its own.

## Rewire waits (`docs/restart-w2.md`)

| Wait | Value | Why |
|---|---|---|
| `files` detached, for root's `REWIRE` (`attach::DETACH_PATIENCE_NS`) | 950 s | Above the root task's worst restart of a driver: `ROOT_DRIVER_ATTEMPTS` (= `MAX_FAILED_STARTS`, 5: root gives the pair up after five starts in a row that did not serve, which the policy's window would not) × `ROOT_DRIVER_ATTEMPT_NS` (160 s: 10 s backoff + 120 s `DRIVER_PATIENCE` + 10 s end + 20 s reap) + two driver calls of `DRIVER_CALL_WAIT_NS` (45 s each) + 60 s margin. Root asserts the pieces at build time. |
| Root's wait for `REWIRE` (`REWIRE_ANSWER_NS`) | 120 s | Above `files`' own work |
| `files`' work in `REWIRE` (`REWIRE_WORK_NS`) | 100 s | Every call it makes gives up at this moment, so that a failing `files` answers before root gives up on it |
