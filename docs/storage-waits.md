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
| virtio-blk request | 2 s | `block` |
| `DRIVER_CALL_WAIT_NS` | 45 s | `store`, `bound` calling a driver |
| `STORE_CALL_WAIT_NS` | 60 s | `files`, calling `store` or the driver |
| `ESP_CALL_WAIT_NS` | 60 s | `esp`, calling `store` |

Root waits twice `DRIVER_CALL_WAIT_NS` for `store`'s partition discovery: the
first failed call ends discovery, so one call at its longest plus the time to
give up bounds it.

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
  a reopening starts empty.

## Session buffer

`files` (`DISK_PAGES`) and `store` (`MAX_PAGES`) both use `nacre_blk::SESSION_PAGES`
(128 pages, 512 KiB); a build fails if they could disagree.

## Rewire waits (`docs/restart-w2.md`)

| Wait | Value | Why |
|---|---|---|
| `files` detached, for root's `REWIRE` (`attach::DETACH_PATIENCE_NS`) | 950 s | Above the root task's worst restart of a driver: `ROOT_DRIVER_ATTEMPTS` (= `MAX_FAILED_STARTS`, 5: root gives the pair up after five starts in a row that did not serve, which the policy's window would not) × `ROOT_DRIVER_ATTEMPT_NS` (160 s: 10 s backoff + 120 s `DRIVER_PATIENCE` + 10 s end + 20 s reap) + two driver calls of `DRIVER_CALL_WAIT_NS` (45 s each) + 60 s margin. Root asserts the pieces at build time. |
| Root's wait for `REWIRE` (`REWIRE_ANSWER_NS`) | 120 s | Above `files`' own work |
| `files`' work in `REWIRE` (`REWIRE_WORK_NS`) | 100 s | Every call it makes gives up at this moment, so that a failing `files` answers before root gives up on it |
