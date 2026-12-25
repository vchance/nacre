# Storage stage S4: queue depth above 1, and its write-safety review

Status: **S4a is built** (section 15 says what differs from this design),
and so are S4b (section 16), S4c (section 17) and S4d (`docs/design-storage-perf.md`
section 10). Stage S4 of
`docs/design-storage-perf.md` (section 4.4, table in section 5). Written
against `da676ba` (master after rewire W2/W3); file and line references are
to that commit. S3 (`READV`/`WRITEV`) was **not built** at `da676ba`; S5 (group
commit) is being built on `storage-s5` in parallel and does not touch the
drivers. Figures marked **(estimate)** are reasoning, not measurement;
**(unverified)** means nobody has checked it on hardware or in the spec text.

## 0. Summary

- **Where depth comes from.** `files` is one thread and makes one call at a
  time (`docs/filesystem-service.md:29`, `42`); the driver is one thread and
  runs one call to completion before it receives the next
  (`user/src/blockserve.rs:163-378`). The only way to get N commands in
  flight without a second thread in `files` is **one call that names N
  extents**: S3's `READV`/`WRITEV`. S4 is then a driver-internal change: the
  driver posts the call's extents up to depth N and answers once all have
  completed or the device is retired. **S4 cannot start before S3**, and it
  changes neither the block protocol nor `files`.
- **The NVMe change** is a table of in-flight commands (slot and generation in
  the command id), one PRP list page per slot instead of the one at `LIST`
  (`nvme/src/controller.rs:21`), a completion loop that matches ids in any
  order and retires on any id it did not post, per-slot deadlines, "stage
  every entry of a wave, then ring the doorbell once", and **no Abort**: a
  timeout of one command still retires the controller, and every command in
  flight fails with it.
- **The write gate is not weakened**: every extent is checked before any is
  posted (window, range, gate cover), every entry still passes
  `gate::permit` in the one `submit` path, a `FLUSH` is never in flight beside
  a write, and nothing is posted after the first failure of a call.
- **A gap found that matters more at depth**: `retire` writes `CC.EN = 0` and
  answers at once, without waiting for `CSTS.RDY = 0`
  (`controller.rs:426-430`), while the session's DMA window stays mapped. At
  depth 1 one late command could still DMA into the client's buffer; at depth
  N, N could. Fix with the depth work: retire waits for `RDY = 0` within
  `CAP.TO`, and a driver whose controller does not quiesce ends itself so the
  kernel turns bus mastering off before anything is answered (section 7.4).
- **What it buys, honestly**: on the laptop's Toshiba KXG6, S4 attacks the
  disk share of bulk writes (about 13 ms of 26-38 ms per 2 MiB,
  `docs/storage-bench-laptop.md`) and **almost nothing of a durable commit**
  (its 2.25 ms is mostly two 0.84 ms flushes, which depth does not overlap).
  Reads only gain once the engine issues batches of reads (readahead, 4.6 of
  the perf note). Under QEMU TCG it may show nothing.
- **First measure, without writing anything**: the drive's own depth curve,
  taken by a read-only report stick (no Write command exists in that build)
  or from Windows with a read-only tool (section 11). If the drive's 64 KiB
  read rate at depth 16 is not well above depth 1, S4b (writes) is not worth
  its review.
- **Stages**: S4a the NVMe depth engine, reads only, plus the read-only depth
  probe; (S3 merged); S4b writes at depth through `WRITEV`, with the quiesce
  fix; S4c virtio-blk N chains; S4d readahead batches. About 650 lines of code
  and 1000 of tests in all **(estimate)**.

## 1. What exists, from the code

| Piece | Today | Line |
|---|---|---|
| NVMe queue size | `entries = min(CAP.MQES + 1, DEPTH)`, `DEPTH = 16`, the same for admin and I/O | `nvme/src/controller.rs:24`, `267` |
| Queue memory | 6 pages: admin SQ/CQ, I/O SQ/CQ, **one PRP list page**, the Identify page | `controller.rs:15-22` |
| Submission | `submit` is the one place an SQ is written; it takes the gate's answer, stores the entry, rings the tail doorbell and **waits for that command's completion** before it returns | `controller.rs:370-422` |
| Command ids | `queue.cid` wraps through all 65536 values; a completion with another id retires the controller | `controller.rs:378`, `415-416` |
| Completion entry | parsed: dword 0, cid, phase, status; **SQ head and SQ id are not parsed** | `nvme/src/cmd.rs:144-168` |
| Splitting | `transfer` splits a request at MDTS and posts the parts one after another, one shared 30 s budget | `controller.rs:434-468`, `blk/src/call.rs:294` |
| Write | the gate must cover the whole request before any part is sent, then every entry goes through `permit` again | `controller.rs:479-489`, `nvme/src/gate.rs:139-155` |
| FUA, Abort | refused by the gate in every build | `gate.rs:12-14`, `22-23`, `159-169` |
| Retire | sets `gone`, writes `CC` without `EN`; does not wait for `RDY = 0` | `controller.rs:426-430` |
| Waiting | `Hw::idle`: the MSI's notification with a 5 ms re-check that grows, or 20 µs polling when there is no interrupt | `user/src/bin/nvme.rs:165-185` |
| `INFO` depth | NVMe says 1; virtio-blk says its queue size (8) though it posts one chain at a time | `nvme.rs:368`, `user/src/bin/block.rs:310` |
| virtio-blk | one chain at a fixed place, header and status after the rings; waits for `used.idx` to move and **never reads the used element's id** | `block.rs:372-403`, `449-486`, `blk/src/virtio.rs:147-200` |
| virtio queue size | `min(max, 8)` | `blk/src/virtio.rs:97-103` |
| Driver loop | one thread, one call at a time; `RELEASE` and `SHUTDOWN` rely on "none in flight" | `user/src/blockserve.rs:163-378`, comment `220-221` |
| Window check | every write's absolute extent against the window, then the controller's own cover check | `blockserve.rs:352-360` |
| `files` | `DiskDevice::write` copies a part into its one session buffer and calls; one call in flight | `user/src/bin/files.rs:518-530` |
| Session buffer | 128 pages, 512 KiB; each session's window 2 MiB apart | `blk/src/call.rs:283`, `blk/src/call.rs:99` |
| Engine | `Store::write_run` writes synchronously; `read_run` reads synchronously | `fs/src/store.rs:351-361`, `277-289` |
| Commit order | node writes, `flush`, two root records (with FUA if offered), `flush` | `fs/src/fs.rs:1318-1351` |
| Crash model | `FaultDevice` gives every write no flush covered its own fate (kept, lost, torn, mixed); `crash.rs` requires no block written twice between flushes | `fs/src/device.rs:222-263`, `fs/tests/crash.rs:281-282` |
| Timeouts | NVMe command 5 s, Flush 30 s, call budget 30 s, client waits 45 s | `blk/src/call.rs:285-306`; test `controller.rs:551-559` |

Two facts shape the design. First, the engine never has independent requests
to issue: every node write and run read is a synchronous call, so depth needs
S3's write-behind queue (writes) and readahead (reads) **above** the driver.
Second, the crash model already allows any subset of unflushed writes to land
in any state (`Fate`), so reordering inside a batch adds no state the engine
does not already survive, provided no flush is ever in flight beside the
writes it must cover.

## 2. What depth can buy on this drive

From `docs/storage-bench-laptop.md` (one machine, two runs, order of
magnitude):

| Figure | Value | What depth does to it |
|---|---|---|
| 2 MiB written in 64 KiB requests | 26.4 ms, of which 13.2-13.6 ms in disk calls (41 requests, ~0.33 ms each) | The disk share can fall to the drive's streaming time, **~1-2 ms (estimate**: the KXG6's rated sequential write is GB/s, a vendor figure not checked for this unit). The non-disk ~13 ms stays unless S3 removes it |
| 2 MiB written in 4 KiB requests | 38.3 ms, 521 requests, ~25 µs path cost each | Depth alone saves little: the cost is per call. S3 + S4 together: one call per checkpoint batch |
| Durable commit, service's own time | median 2.25 ms; 130 flushes for 64 commits at 0.84 ms | Two flushes are ~1.7 ms of it; node writes ≤ ~0.5 ms. Depth can save at most that 0.5 ms **(estimate)**; with the 20 ms gap or S5 the client sees nothing |
| Reads | served from the engine's cache after 16 disk reads a phase | Nothing, until readahead issues batches (S4d) |

**Expected, all estimates:** with S3 and S4 together, bulk write MiB/s on the
laptop 2× to 4× at 64 KiB requests (the disk share collapses, the call count
falls); commit latency unchanged. S4 is a throughput stage. If commits are
what matters, decision 4 of the perf note (FUA on root records, saving one of
the two flushes) is worth more than S4 on this drive **(unverified**: some
drives implement FUA as a full cache flush).

**Under QEMU TCG:** QEMU's NVMe model may run several requests through the
host's AIO at once, but the guest CPU is emulated and the image is a host file
in its page cache; the matrix may show no change or a small one
**(expected)**. TCG is for correctness, the laptop for the figure.

## 3. Above the driver: what must exist first

### 3.1 How a one-thread `files` keeps more than one in flight

| Option | What it takes | Verdict |
|---|---|---|
| **A. Vectored call** (S3): one call, a list of extents; the driver posts them up to depth N, answers once | S3 as designed (perf note 4.3); the driver's loop unchanged; `files` unchanged beyond S3 | **Chosen.** The only option with no new thread, no new notification and no new protocol state |
| B. Several calls in flight to the driver | `files` cannot: one thread blocks in `CALL`. The driver could take calls from several sessions at once with `n` reply objects (`docs/ipc.md:306-309`) and `BIND` to wait for calls and its interrupt together (`docs/ipc.md:246`). Only the ESP client and `bound` would ever overlap `files` | Deferred: it gives overlap between sessions, not within `files`; it makes `RELEASE` and `SHUTDOWN` meet commands in flight (section 6.4) |
| C. Shared-memory ring | A second thread or `BIND` in `files` (F-3), a ring state machine in every driver, re-`ATTACH` on restart (perf note 4.7) | Deferred, as the perf note says, until S3/S4 figures show calls dominate |

With A, the client thread is blocked from the call to the answer, so the
session buffer cannot be reused while the device may still DMA (section 7).
This is the property that makes depth safe without new ownership rules.

### 3.2 What S3 must provide for S4 (check at S3's review)

1. The extent list is **copied out of the session buffer once** and admitted
   whole before anything is posted (perf note 4.3, 4.8): range, window,
   gate cover, extent inside the buffer, extents pairwise disjoint in the
   buffer (for reads: no two device writes into one byte) and, for a write,
   disjoint on the disk.
2. Reads and writes are never mixed in one call; `FLUSH` stays its own call.
3. The answer names the first failing extent and its status, and is given
   only after every posted command has completed or the device is retired.
4. `Device` (`blockserve.rs:68-79`) gains `readv`/`writev` taking the admitted
   list; S3's depth-1 bodies post the extents one after another. S4 replaces
   those bodies only.
5. The engine's `Store` queues node and chunk writes and drains them in one
   call **before** each `flush()` (`fs/src/fs.rs:1320`, `1349`) and when the
   session buffer is full. The two root-record writes (`fs.rs:1341-1345`)
   either stay two plain writes or become one batch; the second needs the
   perf note's open question (both root rings in flight together) answered
   against `docs/filesystem-format.md`. S4 works either way.
6. The FaultDevice host harness logs each extent of a batch as its own event,
   so crash points fall inside batches (perf note S3 tests).

### 3.3 Does the engine issue independent work?

- **Writes, yes, after S3.** Copy-on-write never rewrites a block a reachable
  root names, and between two flushes the store never writes a block twice:
  `FaultDevice` counts it (`fs/src/device.rs:248-250`, `353`) and the crash
  sweep fails on it (`fs/tests/crash.rs:281-282`). A queued batch is therefore
  a set of writes to distinct blocks with no order among them. S3 should turn
  that counter into a `debug_assert` in the queue itself, since with depth the
  device's order is arbitrary and two writes to one block in one batch would
  be undefined (`docs/filesystem.md:356-371`).
- **Reads, mostly no.** A tree walk is dependent (the next node's address is
  in this one). Independent reads exist where a leaf names several chunks of a
  file read sequentially: readahead (perf note 4.6). Until that lands, read
  depth is only measurable with a synthetic reader (section 11).

### 3.4 The Pearl commit at depth: barriers

The checkpoint is: every node write complete → `FLUSH` → root records →
`FLUSH` (or FUA on the root writes). With depth:

- **The barrier is the answer of the vectored call.** The driver answers
  `WRITEV` only once every command of it has completed (or the device is
  retired). The engine calls `flush()` only after that answer. The barrier is
  therefore drain-then-flush, enforced by the call structure, not by a device
  feature.
- **NVMe gives no order among commands in a queue** (NVM Express base
  specification: commands may complete in any order; fused operations aside,
  which the gate refuses, `gate.rs:97`). **Flush covers only commands completed
  before it was submitted** (NVMe 1.3, Flush command, **to be quoted from the
  spec text at S4b's review**). Both rules make "Flush in flight beside a
  write" a hole; the driver must make it impossible, not unlikely:
  - `FLUSH` is its own call, so it arrives with nothing of the session in
    flight;
  - `Controller::flush` asserts the in-flight table is empty and retires if
    it is not (a bug, never a device behaviour);
  - nothing is posted while a Flush is in flight: the call blocks until it
    completes.
- **FUA vs Flush.** Unchanged: the gate refuses FUA (`gate.rs:12-14`), `INFO`
  says `fua: false` (`nvme.rs:370`), so the engine writes the root records
  without FUA and flushes after them (`fs.rs:1341-1350`). FUA on node writes
  could not replace the first flush unless every node write carried it, and
  is not proposed. Perf-note decision 4 stays separate.
- **virtio-blk** has no FUA in 1.2 (`blk/src/call.rs:235`); `VIRTIO_BLK_T_FLUSH`
  likewise covers completed requests only; the same drain rule applies.

## 4. NVMe at depth N

### 4.1 Sizes

| Item | Proposed | Why |
|---|---|---|
| I/O queue entries | `min(CAP.MQES + 1, 32)` | room for depth 16 with a margin; the admin queue stays at 16 |
| In flight, most | `min(entries - 1, 16)` = `DEPTH_MAX`; `INFO` says it | an SQ of `e` entries holds `e - 1`; with in-flight ≤ `e - 1`, neither the SQ nor the CQ can overflow (4.3) |
| PRP list pages | one per slot: 16 pages | a command of at most 2 MiB needs at most one list page (`nvme/src/prp.rs:21-34`, test for 512 pages) |
| Queue memory | 6 → 22 pages (88 KiB), plus the I/O SQ at 32 × 64 B and CQ at 32 × 16 B, which still fit a page each | fixed at bring-up, mapped for the device once, never per request |
| In-flight table | 16 entries: cid, kind, extent index, LBA, blocks, deadline, PRP page | under 1 KiB of driver memory |

`QUEUE_PAGES` is used by the read-only report path too
(`user/src/bin/nvme.rs:739-760`); the larger value costs it 16 pages and
changes nothing else. The fake (`nvme/src/fake.rs:89-121`) takes its queue
sizes from the Create commands, except the admin queue's hard 16
(`fake.rs:183`).

### 4.2 Command ids and the table

- `cid = generation << 4 | slot`, `slot` in 0..16, `generation` a 12-bit
  counter per slot bumped when the slot is freed. A completion is accepted only
  if its slot is busy **and** the generation matches; then the slot is freed.
- `cid = 0xFFFF` is never used **(spec, unverified)**: the error log uses it for
  "no command". Today's wrapping counter can reach it (`controller.rs:378`).
- The admin queue keeps depth 1 and its own counter: bring-up, Identify and
  queue creation are not on the data path.

### 4.3 Posting: stage the wave, then ring once

For an admitted call of extents `e[0..k]`, each split at MDTS into commands:

1. While commands are left and a slot is free: build the entry, ask
   `permit`; **if refused, undo every entry staged in this wave** (the tail
   doorbell has not been written, so the controller cannot have fetched them),
   mark the call failed and stop posting. Refused here means admission and
   `permit` disagree: a bug, answered `READ_ONLY`/`INVALID` as today, and
   with a `debug_assert`.
2. Otherwise store the entry at the shadow tail, write its PRP list into its
   slot's page, record the slot.
3. After the wave: one `fence(SeqCst)` and **one** SQ tail doorbell write.
4. SQ accounting: the controller fetches in order, so every SQ entry not yet
   fetched belongs to a command not yet completed; in-flight ≤ `entries - 1`
   therefore bounds the SQ. Every completion entry belongs to a command in
   flight, so the CQ (same size) cannot overflow either. Parse the completion's
   SQ id and check it is 1; the SQ head it reports is checked to lie between
   the last seen head and the shadow tail, else retire **(cheap; catches a
   confused controller)**.

The one `submit` remains the only code that writes an SQ: it is split into
`stage` (permit + store, no doorbell) and `ring`. The admin path calls both in
a row, as today.

### 4.4 Reaping completions

One pass: read the CQ entry at `head`; while its phase is the expected one,
`fence(Acquire)`, re-read it, match it, advance `head` (flipping the expected
phase at the wrap, as `controller.rs:409-412` does), and go on. After the pass,
**one** CQ head doorbell write. Then, if slots freed and commands remain, post
the next wave (4.3).

| Completion | Action |
|---|---|
| cid of a busy slot, generation matches, status 0 | free the slot; the extent's commands count down |
| same, status ≠ 0 | free the slot; remember the first failing extent (lowest index) and its status; **post nothing more of this call**; keep reaping until the table is empty |
| cid of a free slot, or a wrong generation (duplicate, stale) | retire: `Unusable("it completed a command that was not asked")`, as today |
| cid out of range, SQ id ≠ 1, SQ head out of range | retire |
| completed out of order | normal; nothing depends on order |
| none by the earliest deadline among busy slots | retire: `Timeout` |
| `CSTS.CFS` | retire: `Fatal` |

Interrupt vs poll: keep `Hw::idle` as it is. With the MSI, one wake reaps
everything that completed, so completions coalesce by themselves; no
interrupt-coalescing feature is set (Set Features beyond Number of Queues is
refused by the gate, `gate.rs:126-128`, and stays so). Polling keeps its 20 µs
first pause. Neither changes the safety argument.

### 4.5 Timeouts: per command, but a timeout ends everything

- Each slot's deadline is its post time plus 5 s (`NVME_COMMAND_PATIENCE_NS`);
  the call keeps the 30 s budget of all its commands
  (`NVME_TRANSFER_BUDGET_NS`), so `clients_outwait_the_driver`
  (`controller.rs:551-559`) holds unchanged: `DRIVER_CALL_WAIT_NS` (45 s) is
  above both. A Flush is never in a batch, so its 30 s stays its own.
- **No Abort.** The gate refuses it (`gate.rs:22-23`); the spec makes it
  best-effort (a controller may complete the command anyway), it needs an
  admin command on the data path and its own completion matching, and after a
  timeout the controller is suspect. A timeout of one command retires the
  controller; **every command in flight fails with it**; the call answers
  `TIMEOUT`, and every extent of it is unknown (perf note 4.9). The device
  stays retired for the instance, as today; the supervisor's cascade and
  `files`' rewire rules handle the rest (section 8).
- A failed status on one command (`Status`, `Medium`) does **not** retire:
  the others are reaped normally, the call answers with the first failing
  extent (same as `a_failed_command_is_reported_and_the_queue_goes_on`,
  `controller.rs` tests).

### 4.6 Reads first

S4a builds the engine with `Controller::read_many` only. Reads cannot change
the drive, so the id table, reaping, timeouts, PRP slots and the fake are all
proved (fake, TCG, and the laptop's read-only probe) before any write uses
them. S4b adds `write_many` behind `#[cfg(feature = "write")]`, as `write`
is today (`controller.rs:478`), so the read-only build still has no Write
command at all.

## 5. virtio-blk at depth N

(Section 17 says what was built otherwise.)

- **Descriptors.** Today's queue is 8 entries (`QUEUE_WANT`,
  `blk/src/virtio.rs:98`) and a data chain takes 3: two chains at most. Either
  ask for 64 entries (21 chains of 3) or negotiate indirect descriptors.
  **Choose 64 entries, no indirect** (one fewer feature to admit and fuzz); the
  depth is `min(size / 3, 16)`.
- **Per-chain header and status**, one 16-byte header and one status byte per
  slot after the rings (today one, `queue_parts`, `virtio.rs:134-138`). The
  status byte is written `0xff` at post and read only after the chain's used
  element is seen.
- **Used ring.** Read `used.ring[i].id` for each new element (today only
  `used.idx` is watched, `block.rs:397-398`); the id must be the head
  descriptor of a busy chain, once; anything else fails the device (`fail`,
  as a timeout does). `used.len` is checked against the chain's device-writable
  length for reads **(the spec allows a device to report less; treat less as
  an error for a read)**.
- **Notify once per wave.** All chains' heads into the avail ring, one release
  fence, one `avail.idx` store, one notify.
- **Timeouts.** virtio has no per-request abort either: one chain past 2 s
  (`VIRTIO_PATIENCE_NS`) resets the device, and all in flight fail.
- **The arm/disarm dance** (`block.rs:449-486`) stays per wait, not per chain.
- `INFO` then says the real depth; today it says the queue size while the
  driver posts one chain (`block.rs:310`): harmless (nothing reads it as a
  promise) but wrong, fix it in S4c.

## 6. The write gate at depth

Every rule of `docs/design-nvme.md` 5.2 and the perf note's section 3 holds.
The rules depth adds, each to be a test:

1. **Admit the whole call before posting any of it.** Range (`placed`), the
   window (`nacre_blk::inside`, `blockserve.rs:352-360`), the controller's
   cover check (`controller.rs:485`) for every extent; a refusal posts nothing.
2. **Every entry passes `permit`** in the one staging function, with the
   doorbell rung only after the wave was staged whole (4.3): a disagreement
   between admission and `permit` sends nothing of the wave.
3. **Nothing is posted after a failure.** The first failed status, timeout or
   fatal status stops posting; a retired controller (`gone`) refuses every
   later staging, as `submit` does now (`controller.rs:371-373`).
4. **No command escapes the table.** A completion the table did not issue
   retires. The table is the only record of what the device may still touch,
   and the call does not answer while it is non-empty, except by retiring and
   quiescing (7.4).
5. **The GPT guard** runs at bring-up, before the session loop and before the
   gate is used (`nvme.rs:327-336`); its reads may stay at depth 1. Depth
   changes nothing in it.
6. **The read-only latch with writes in flight.** `withdraw_gate` is called
   only at bring-up (`nvme.rs:332`, `342`), before any session exists. It must
   stay so: a withdraw cannot recall a command already in the SQ. If a later
   change withdraws at run time, it happens between calls (the loop serves
   one at a time) and so with the table empty. Add an assertion in
   `withdraw_gate` that the table is empty.
7. **`SHUTDOWN` with commands in flight.** Impossible with option A: the loop
   runs one call to completion (`blockserve.rs:228-246`), so the table is empty
   when `SHUTDOWN` is received. `Controller::shutdown` asserts it, flushes,
   then writes `CC.SHN` (`controller.rs:513-534`). If option B is ever built,
   the rule is **drain, then shut down**: stop staging, reap the table to empty
   within the call budget, then flush; a drain that times out retires (no
   `CC.SHN` on a controller with commands outstanding).
8. **FUA stays refused**, and so do Abort, interrupt coalescing and every
   opcode the gate refuses today. The gate's tests are unchanged; a new test
   asserts that `stage` never builds an entry `permit` refuses for any admitted
   extent (property, section 10).

## 7. DMA and buffer ownership per command

1. **Owner.** Every command in flight reads or writes a page of the calling
   session's window. The window is mapped at `OPEN` and unmapped only at a
   replacing `OPEN`, `RELEASE` or close (`blockserve.rs:435-483`); all three
   are separate calls, served only between calls, so never with that session's
   commands in flight.
2. **No reuse while the device may still DMA.** The client is blocked in the
   call until the answer; the driver answers only with the table empty or the
   controller quiesced. `files` copies its next write into the buffer only
   after the answer (`files.rs:518-530`).
3. **Extents never overlap in the buffer** for a read (two device writes into
   one byte, in any order, is garbage), checked at admission (3.2).
4. **Retire must quiesce before it answers.** Today `retire` writes `CC.EN = 0`
   and returns (`controller.rs:426-430`); the call answers `TIMEOUT`/`GONE` at
   once while the session's window is still mapped. A controller reset aborts
   outstanding commands, but the spec bounds the time to quiesce only by
   `CSTS.RDY` reaching 0 within `CAP.TO` **(reading of the spec; unverified
   on the KXG6)**. Until then a command may still read the buffer (a write's
   data, harmless to memory) or **write it** (a read's data, into memory the
   client will reuse). Rule at depth: `retire` waits for `RDY = 0` within
   `CAP.TO` (as `disable` does, `controller.rs:192`) before any answer. If it
   does not drop, the driver ends itself; the kernel's teardown turns bus
   mastering off and waits for the IOMMU invalidation before the windows go
   (`docs/iommu.md:450`), and the client sees an instance loss, which `files`
   handles by rewiring (`docs/restart-w2.md`). This is a fix to today's code
   too; at depth 1 the exposure is one command.
5. **PRP list pages** are the driver's, one per slot, rewritten only when the
   slot is free, i.e. after the command that used it completed or the
   controller quiesced.
6. **IOMMU windows** are unchanged: no per-request `DMA_MAP`; with
   `SESSION_PAGES` at 512 (2 MiB, perf-note decision 5) one window per session
   still holds a whole batch.

## 8. Sessions, fairness, memory

- **Four sessions (S2).** With option A only one call runs at a time; depth is
  per call. A 2 MiB `WRITEV` delays the ESP client or `bound` by one batch:
  ~1-3 ms at depth on the laptop, at most the 30 s budget on a sick drive
  **(estimate)**. No share of slots per session is needed while calls are
  serial; the perf note's "`depth / sessions` each" (4.12) applies only to
  option B.
- **Memory.** Driver: +16 pages of PRP lists, +1 page of larger queues, the
  table (< 1 KiB): fixed at bring-up. `files`: none beyond S3 (its batch is
  bounded by its session buffer). Per call: at most 64 extents (S3's list
  page), at most `MOST` (2 MiB) of buffer.
- **Batch length vs latency of others.** Bound a call to `DEPTH_MAX` waves of
  MDTS-sized commands or the buffer, whichever is less; S3 already caps the
  list at one page.

## 9. Restart and rewire

- **Driver death mid-call.** The kernel turns bus mastering off and waits for
  the IOMMU before the windows go (`docs/restart-r5.md:92`); `files` sees an
  instance loss and parks (`docs/restart-w2.md`). Up to N commands' effects
  are unknown instead of one; the rule "everything not covered by a completed
  `FLUSH` is unknown" already says so. **`files`' resolve rules are unchanged**:
  a durable commit is `OK` only if the reopened pool's head is its checkpoint
  and the pool was read after the new instance's `FLUSH`
  (`docs/restart-w2.md:105-150`).
- **Reset before serving.** The new instance disables the controller
  (`CC.EN = 0`, wait `RDY = 0`, `controller.rs:173-194`) before it makes queues;
  `files`' first data call is `FLUSH`. The one case W3 could not exclude, a
  drive finishing a write it had taken in before the reset, after the reset
  (`docs/restart-w2.md:263-281`), grows from one command to N. The argument
  that covers it is the same (the `FLUSH` orders after anything the drive still
  holds), and it is still **unverified on hardware**.
- **Group commit (S5).** A batch may carry several clients' commits; a death
  mid-batch makes every durable commit waiting on that checkpoint resolve by
  the reopened head, as today. Nothing new.
- **Kill harness.** The `x86-*-crash` and `-restart` lines kill the driver at
  random; at depth, QEMU has several requests in flight at the kill, closer to
  the host power-cut model. Run them with `--kills 10` locally at S4b and S4c.

## 10. Testing

| What | Where | Proves |
|---|---|---|
| Fake NVMe: **reorder** (complete in a seeded order), **duplicate** (post a completion twice), **unknown cid**, **drop** (never complete one), **delay** (per-command time), **wrong SQ id**, **status on one** | `nvme/src/fake.rs` gains a pending list between "fetched" and "completed", driven by the test | 4.4 table, every row |
| Phase and wrap at depth: 1000 commands through a 32-entry queue with random completion order | `controller.rs` tests | 4.3, 4.4; extends `reads_wrap_the_queues_and_split_at_mdts` |
| A refused entry mid-wave: nothing of the wave is fetched (the fake records the tail doorbell values) | `controller.rs` tests | 6.2 |
| Timeout mid-batch: retire, `RDY` waited for, every slot failed, nothing staged after | `controller.rs` tests | 4.5, 7.4 |
| Flush with the table non-empty: retires (cannot happen through the loop) | `controller.rs` tests | 3.4 |
| **Property** on the id table: any interleaving of post, complete, duplicate, stale and unknown completions; invariant "a slot is freed exactly once per post; every unexpected completion retires; in flight ≤ `DEPTH_MAX`" | `nvme` crate; needs `proptest` as a dev-dependency (only `blk` and `fs` have it, `blk/Cargo.toml:15`) or a hand-rolled seeded loop | 4.2 |
| **Property** on the gate at depth: for any admitted extent list, every staged entry is permitted and inside the window | `nvme` crate | 6.1-6.2 |
| Barrier property: in any trace of the driver, no Flush is posted with a write in flight, and no answer is given with the table non-empty | trace from the fake | 3.4, 7.2 |
| FaultDevice power cut with reordered completions: batches cut at every extent, every fate | `fs/tests/crash.rs` with S3's `write_many` logging per extent | 3.3; nothing new to the engine |
| virtio: used-ring ids out of order, duplicate, unknown | `blk/src/service.rs` fake | 5 |
| Matrix: `x86-nvme-*`, `x86-virtio-blk-*` unchanged in output; `x86-*-bench` reported; `-crash`/`-restart` `--kills 10` locally | `scripts/test-matrix.py` | regressions |

QEMU TCG may show no speedup; the matrix is for correctness only.

## 11. Measure before building writes: a probe that cannot write

Two ways, the cheaper first.

**E0, from Windows (no Nacre code).** On the laptop, in Windows, a read-only
run of a disk benchmark against the drive, e.g. `diskspd` with `-w0` (no
writes), 64 KiB and 4 KiB blocks, sequential and random, `-o1` and `-o16`,
one thread, a few seconds each, against `#0` (the physical disk, read only)
**(flags to be checked against diskspd's documentation before the owner runs
it; BitLocker makes the data cipher text, which does not matter for timing)**.
It gives the drive's own depth curve under a mature driver: an upper bound for
what S4 can gain. It needs the owner at the laptop (or SSH); it does not need
Nacre.

**E1, the read-only report stick with a depth probe (after S4a).** The report
stick's build has no Write command (`gate.rs:150-153`, `controller.rs:478`;
`scripts/laptop-stick.py` refuses a report stick whose binary lacks the
read-only build text, `nvme.rs:664-671`), sends no Flush, and disables the
controller at the end whatever happened (`nvme.rs:727-735`). Add, after the
report: read a bounded part of the Nacre partition (the first 256 MiB of it;
today the report reads only its first and last 64 KiB, `report::SAMPLE_BYTES`,
so this is a new allowance in the read budget, reads only) at depth 1, 2, 4, 8,
16, with 4 KiB and 64 KiB commands, sequential and random (a fixed seed);
print MiB/s and IOPS per point, `CAP.MQES` and MDTS (the repository has
neither for the KXG6), and a SHA-256 of each pass, which must all agree. About
120 lines in `nvme.rs` and `report.rs`, 30 in `laptop-stick.py`. It measures
exactly the code S4b would use, through Nacre's own interrupt path.

Decision rule **(proposal)**: if E0 or E1 shows 64 KiB reads at depth 8 less
than 2× depth 1, stop after S4a and spend the effort on FUA (decision 4) and
S3's call count instead.

## 12. Stages

Lines are estimates, code + tests.

| Stage | Change | Lines | Needs from the owner |
|---|---|---|---|
| **S4a** | NVMe depth engine for reads: id table, per-slot PRP pages, stage/ring, reaping, per-slot deadlines, `read_many`; `retire` waits for `RDY = 0` (7.4, also fixing depth 1); fake with reorder/duplicate/drop/delay; properties; the E1 probe in the report stick | 280 + 450 | Decisions 1-3; one laptop boot of the report stick (read only) |
| (S3) | `READV`/`WRITEV`, write-behind in `Store`, per-extent FaultDevice logging (perf note) | 250 + 300 | its own review |
| **S4b** | `write_many` (write build only), `Device::readv/writev` bodies at depth in `nvme`, flush-with-table-empty assertion, the withdraw and shutdown assertions; `INFO` depth | 120 + 250 | Decision 4; a run of the `--nvme-bench` stick (writes inside the window only, as before) |
| **S4c** | virtio-blk: 64-entry queue, N chains, per-slot header/status, used ids matched | 180 + 200 | none (QEMU only) |
| **S4d** | Readahead: a sequential file read issues the next chunks in one `READV` (perf note 4.6) | 80 + 100 | none; the bench shows it |

Order: S4a can be built and measured before S3 is merged, since it touches
only the `nvme` crate and the report stick. S4b needs S3. S4c and S4d are
independent of each other.

## 13. Decisions for the owner

1. **Depth through vectored calls only (option A)**, no concurrent calls in
   the driver, no ring. *Recommend:* yes.
2. **No Abort; a timeout of one command retires the controller and fails every
   command in flight.** *Recommend:* yes (as today at depth 1).
3. **A retire that does not see `CSTS.RDY = 0` within `CAP.TO` ends the driver**
   (the kernel turns bus mastering off) instead of answering. It changes a
   sick drive's failure from "pool fails, driver answers `GONE`" to "instance
   lost, `files` parks and the supervisor restarts the driver" (and, at the
   sixth death, gives up). *Recommend:* yes; it applies at depth 1 too.
4. **Depth 16, I/O queue of 32 entries.** *Recommend:* yes; revisit after E1.
5. **E0 before S4a** (a read-only benchmark from Windows on the laptop), and
   **E1 with S4a** (the report stick probe). *Recommend:* yes; both read only.
6. **Stop rule** of section 11. *Recommend:* yes.
7. **`proptest` as a dev-dependency of `nvme`.** The crate has no dependencies
   but `nacre-blk` (`nvme/Cargo.toml`); a seeded hand-rolled loop is the
   alternative. *Recommend:* `proptest`, dev only, as `blk` and `fs` have it.

## 14. Unverified claims

- The KXG6's depth curve, MDTS and `CAP.MQES`: not in the repository. E0/E1
  measure them.
- The expected win (2× to 4× bulk write with S3 + S4; commits unchanged):
  reasoning from one bench run, section 2.
- NVMe spec readings: commands in one SQ have no ordering; Flush covers only
  commands completed before its submission; a controller reset aborts
  outstanding commands and DMA has stopped once `RDY = 0`; cid `0xFFFF`
  should not be used. To be quoted from the specification at S4a's review.
- Whether a real drive finishes a write it took in before `CC.EN = 0` after
  the reset (W3's open item, now up to N commands).
- Whether QEMU TCG shows any change: expected not, or little.
- That the two root-record writes may be one batch (perf note, open).
- That `diskspd -w0` against a physical disk under Windows reads only: true by
  its documentation as remembered, **to be checked before use**.
- FUA cost on the KXG6 (decision 4 of the perf note): unknown; E1 cannot
  measure it (it writes nothing).

## 15. S4a as built

`nvme/src/inflight.rs` (the table), `nvme/src/controller.rs`
(`Controller::read_many`, `transfer`, `stage`, `ring`, `reap`), the probe in
`user/src/bin/nvme.rs` (`depth_probe`) and `nvme/src/report.rs`
(`PROBE_SHAPES`). Built on the recommendations of section 13. What differs:

- **Every I/O command goes through the table**, `read`, `write` and `flush`
  too, at depth 1, so one queue never holds ids of two kinds. Nothing that
  serves calls `read_many` yet: only the probe does. The driver's
  `Device::readv` stays at depth 1 until S4b.
- **Queue memory is 21 pages**, not 22: the per-slot lists replace the old one.
- **The reported submission queue head is only checked to be a valid index**,
  not to move forward: nothing depends on it, and a false alarm would retire a
  good drive.
- **An extent past the end of the drive refuses the whole call** before
  anything is sent; before, the parts that fit were read first.
- **A command overdue while others complete** retires the controller too: the
  deadline is looked at after each pass, not only when nothing came.
- **Properties are seeded loops**, not `proptest`: no new dependency
  (decision 7 is not needed).
- **The probe** reads the first 128 MiB of the window in 64 KiB reads and the
  first 16 MiB in 4 KiB reads (not 256 MiB), each in order and scattered, at
  depth 1, 2, 4, 8, 16 and again 1, after a pass that is not timed, 64 reads
  to a call. Judge depth 8 by the better of the two figures at depth 1: if they
  differ much, the drive was still warming up. It spins for completions: a
  sleep would be measured as the drive's time, and would flatter depth. The
  queue drains at the end of each call, so depth 16 is a little understated.
  It says how many reads were all zero: a drive may answer for blocks never
  written without reading its flash, and such figures say little about depth.

The laptop ran it on 2026-12-24 (revision `62a001b`, KXG6AZNV1T02): 64 KiB reads at
depth 8 were 3.8 times as fast as at depth 1 in order (2,612 against 687 MiB/s) and
4.3 times scattered (1,980 against 465), so S4b was built. Two thirds of the 64 KiB
reads were all zero, which a drive may answer without reading its flash.

## 16. S4b as built

`Controller::write_many` (write build only) and `Device::many` in
`user/src/blockserve.rs`, which NVMe answers with `write_many` and `read_many` at
the depth `INFO` now says (16, or one less than the queue's entries). Virtio-blk kept
its loop until S4c (section 17).

- **The barrier is the answer** (3.4): `transfer` returns only with the table empty
  or the controller retired, `FLUSH` is a call of its own, and `flush` retires a
  controller that still holds a command. The fake fails a test in which a Flush is
  sent beside another command.
- **The gate judges every extent whole before a command is sent**, and every entry
  again as it is staged. Extents of a write that share a block are refused by the
  controller too, not only by the list's admission.
- **After a failure any part of the batch may be on the drive**, not only a prefix.
  `BlockDevice::write_many` always said so and the crash sweeps assume it: the pool
  fails, and what a failed checkpoint wrote is named by nothing. That holds for the
  two root records too, which are one batch: each checks itself, and the slots of
  the checkpoint before are elsewhere. `fs/tests/crash.rs` tries every pair of
  fates of the two (`both_root_records_in_flight_with_every_pair_of_fates`).
- **The 5 seconds of a vectored call** (`VECTOR_BUDGET_NS`) are kept inside
  `transfer`: past them no further extent is begun, what was begun is finished, and
  the answer is `AGAIN` with the first extent not begun. Extents are begun in the
  order of the list, so all before it are done.
- **`withdraw_gate` asserts that nothing is in flight**; the program ends if
  something is, and the kernel then turns bus mastering off.
- **In the trace of the restart tests a batch is one write**, so a checkpoint is
  four requests, and every 7th is held for a kill (it was every 8th: always the
  same one of the four). Every third held batch goes out in two halves with the
  hold between, so an end can leave part of a batch on the drive. The stuck
  counter still counts extents, and those before the one named are written.
- **What Flush covers.** Microsoft's reference for the command says it applies to
  all commands completed before the Flush was submitted; the driver counts on no
  more than that. The text of the NVMe specification itself was not at hand.
- **A command's 5 seconds include its wait in the drive's queue.** A drive that needs
  more than 300 ms for each command would be retired at depth 16 and not at 1.

What it gains on the drive is not measured: that takes the `--nvme-bench` stick, which
writes, and so the owner's go.

## 17. S4c as built

`nacre_blk::Requests` (`blk/src/requests.rs`) holds the requests in flight and all
decisions about them, over a small trait for the queue's memory and the notify, so
that the host tests run it against a device that reorders, loses, repeats and lies.
`user/src/bin/block.rs` is that trait and `Device::many`.

- **Sizes** as in section 5: 64 entries asked for, `min(size / 3, 16)` requests, no
  indirect descriptors. A device that offers 8 entries gets two. One that offers 1 or
  2 is refused: a request has three descriptors, and before this the third was
  written past the table.
- **A request's 2 s start again with each completion**, unlike section 5, which gave
  every request 2 s from its post. A request waits behind up to 15 others, and a host
  that was fast enough for one at a time must be for 16. The whole call stays bounded
  (`docs/storage-waits.md`): 5 + 16 x 2 + 1 = 38 s.
- **What retires the device**: nothing completed in time, a used element that names no
  request in flight, more elements than requests, an index that moved and moved back,
  for a read a length larger than what the device may write, and an element whose status byte still holds the `0xff` of the post.
  The last was an `INVALID` answer before, with the buffer given back.
- **A successful read that says it wrote less than was asked** is a medium error, since
  a driver may not rely on bytes past that length. A device that always reports 1, as
  bhyve's does, cannot be read with this driver.
- **The barrier is the answer**, as for NVMe: `run` returns with nothing in flight or
  the device reset, and a flush is a `run` of its own.
- **`INFO`** says the depth, not the queue's size.
- **The restart tests** trace and hold batches of virtio-blk as those of NVMe
  (section 16), so `one_by_one` is gone from `blockserve`. Every hold is at a point
  where the device has nothing: before a batch, after it or between its halves. An end
  with requests in the device's hands is met by luck only; the kernel's teardown (bus
  mastering off before the memory goes) does not depend on how many there are.

QEMU only: what it gains is the host's affair, and its figures are emulation.
