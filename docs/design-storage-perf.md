# Storage performance: a faster path without a weaker one

Status: **proposal**; the owner approved decision 1 (take `store` off the data
path). **S0** (the bench, `docs/storage-bench.md`) and **S1** (bulk copies, the
512 KiB session buffer) are built. **S2 is built** (section 8). **S3 is
built** (section 9). S4 and S5 are not. Written against `98bffd4` (master after restart R4); file and line
references in sections 1 to 7 are to that commit, and S0 to S2 have moved some
of them. `docs/design-restart.md` is on `origin/design-restart`.

Scope: the path a block of a Pearl pool takes from the engine
(`fs`, `files`) through `store` to a driver (`block` for virtio-blk,
`nvme`) and the device. Goal: make bulk transfers and checkpoints cheaper
without weakening any check the path has today (range, window, gate, GPT
guard, flush rules, restart rules).

## 0. Summary

- **The premise is out of date.** The path does not move one 4 KiB block a
  call any more: `files` moves up to 16 blocks (64 KiB) a call since
  `41003b6` (`user/src/bin/files.rs:158`, `262-288`), and the engine issues
  1-, 4-, 32- and 64-block requests (section 2.1). Section 7 of
  `docs/design-files-on-disk.md` still says one block; it is stale.
- **What is actually slow** is that every request is synchronous and
  serial (queue depth 1 in both drivers), the store path copies the payload
  three times, two of them a byte at a time through volatile accesses, and
  each request costs one IPC hop per service plus an interrupt round trip.
- **What the matrix measures is the 20 ms checkpoint gap**, not the path. A
  durable commit takes a median 22 ms under QEMU on both drivers, of which
  20 ms is the service's deliberate gap (`docs/filesystem-service.md:285-291`).
  No line measures throughput. So the first stage is measurement.
- **Recommendation**, in order: S0 measure; S1 bulk copies, a reused buffer
  and a bigger session buffer (small, local, no protocol change); S2 every
  data transfer on the kernel-range path, `store` off the data path; S3 a
  vectored call (many extents, one call, still synchronous) with write-behind
  in the engine; S4 queue depth above 1 in both drivers; S5 group commit, an
  owner decision. A shared-memory ring is deferred until S3 and S4 are
  measured (section 4.7).

## 1. The path today, from the code

| Step | Store path (first start, format, churn) | Range path (second start) |
|---|---|---|
| Engine | `Store::write_run` writes one run synchronously (`fs/src/store.rs:285-301`); `read_run` reads one (`fs/src/store.rs:240`) | same |
| `files` | `DiskDevice` splits into ≤ 16-block calls; on write copies the payload into its buffer **a byte at a time, volatile** (`files.rs:277-283`); on read `copy_nonoverlapping` out (`files.rs:270`) | same, and presents its kernel range on every call (`files.rs:243-247`) |
| Hop 1 | `CALL` to `store` (`files.rs:248`) | `CALL` to the driver, with a capability |
| `store` | Checks the partition (`nacre_store::place`, `store.rs:244`); **allocates** a `Vec` per transfer (`store.rs:256`, `274`); `guarded::copy_in` (`rep movsb`, `user/src/guarded.rs:253`); then **a byte-wise volatile copy** into the driver's buffer (`store.rs:262-264`, read: `275-277`) | — |
| Hop 2 | `CALL` to the driver (`store.rs:266`, `270`) | — |
| Driver (`user/src/blockserve.rs`) | `admit` (`blk/src/call.rs:176`); window check for a write where writes are confined (`blockserve.rs:219-226`, `nacre_blk::inside`) | plus `range_info` on the presented range (`blockserve.rs:256`) and `delete` of the received copy (`drop_slot`, `blockserve.rs:157-160`) |
| virtio-blk | One chain at a fixed place in a one-page queue (`block.rs:178`, `331-362`); notify; arm the vector (MMIO write and read back), `wait_until`, `interrupt_ack`, disarm (`block.rs:408-445`) | same |
| NVMe | `Controller::write` checks the gate covers the whole request first (`nvme/src/controller.rs:466-476`); splits at MDTS (512 KiB on QEMU); each command goes through `gate::permit` and the one `submit`, which **waits for that command's completion** before returning (`controller.rs:364-415`); one PRP list page at a fixed place (`controller.rs:21`, `443-447`) | same |
| Depth | `INFO` says the virtqueue size (`block.rs:272`); NVMe says 1 (`nvme.rs:300`). Both have one request in flight | same |

The driver serves one session; a new `OPEN` replaces it
(`blockserve.rs:126-131`). The session buffer is mapped for DMA once, at
`OPEN` (`blockserve.rs:318`), never per request: `DMA_MAP` holds the world
lock and waits for the IOMMU (`docs/filesystem.md:293-296`).

## 2. What one request costs

### 2.1 Measured: what the engine asks for (host)

A counting wrapper around `MemDevice` (scratch program, not committed; host
Apple M4, release build, 32 MiB pool, volatile cache with flush):

| Operation | Reads (blocks) | Writes (blocks) | Flushes | Host CPU each |
|---|---|---|---|---|
| Format | 0 | 10 (142) | 5 | 221 µs |
| Open | 5 (137) | 0 | 0 | 128 µs |
| Durable commit, 40-byte overwrite (×200) | 0 | 5.9 (17.7) | 2 | 154 µs |
| Atomic commit, same, one checkpoint per 200 | 0 | 0.03 | 0.01 | 2.1 µs |
| Durable commit of a new 1 MiB file (×8) | 0 | 15 (278) | 2 | 2.3 ms |
| Cold read of a 1 MiB file in 64 KiB reads | 16 (**512**) | 0 | 0 | 3.6 ms |
| `check` of the pool | 211 (964) | 0 | 0 | 8.4 ms |

Request sizes over the whole run, in blocks: writes `{1: 424, 4: 830, 32: 64,
64: 2}`, reads `{1: 2, 4: 224, 32: 128, 64: 6}`. So a durable commit is about
four 16 KiB node writes, two one-block root records and two flushes
(`fs/src/fs.rs:1287`, `1306-1316`); file data goes as 128 KiB chunks. Two
findings: a 64 KiB read of a file reads its whole 128 KiB chunk each time
(`fs/src/fs.rs:785`, `fs/src/store.rs:240`), so sequential reads cost twice
the device bytes; and `files` splits each 128 KiB chunk into two calls.

### 2.2 Measured: QEMU (TCG, not KVM)

Host Apple M4, 10 cores; guest x86-64 under TCG, 1 vCPU (the matrix's own
machines, `scripts/test-matrix.py` `block_machine`, `nvme_machine`), serial
lines time-stamped on the host. Matrix: `x86-virtio-blk-q35`, `-persist`,
`-crash --kills 1`, `x86-nvme-q35` all pass at `98bffd4`.

| Figure | virtio-blk | NVMe |
|---|---|---|
| Durable commit, interval between `files: durable k` lines, k = 2..200 | median 22 ms (run 2; run 1: 29 ms, with a stretch of 96 ms at k = 61-105 on a loaded host) | median 22 ms, range 18-27 ms |
| Of which the 20 ms checkpoint gap | 20 ms | 20 ms |
| Format phase (`store: serving`, or `esp` exiting, to `files: formatted`): `files` start, `may_format` reading the whole 32 MiB partition, the format | 0.75 s (run 2), 1.38 s (run 1) | 0.80 s |
| CPU `files` was charged for its first start (format, counter, 200 durable commits) | 1.33 s; 1.96, 2.34 and 3.48 s in other runs | 0.86 s |
| Second start, range path: open and read the counter | 115 ms wall, 10-19 ms CPU | 22 ms wall, 10 ms CPU |

Reading these: under TCG the path's own cost per durable commit (about
eight requests) is roughly the 2 ms above the gap, about 250 µs a request
in emulation. The `files` CPU figure includes work done by `store` and the
driver on its donated scheduling context (`docs/ipc.md` 4.6) **(inferred,
not checked)**; it varies by 2.6× between runs, so TCG CPU figures say
little. Why the virtio runs cost more CPU than the NVMe one is **not
known**. Throughput (MiB/s) is not measured by any line.

### 2.3 Not measured: the laptop

No storage figure from the laptop exists. The laptop write run
(`docs/laptop-write-setup.md` 6) printed no times; zeroing its 20 GiB window
"takes some minutes" (`docs/laptop-write-setup.md:119`), and a 20 GiB pool
took a TCG guest over seven minutes a boot (`docs/design-nvme.md:682`). What
the laptop did measure that bears on this: a null system call is about
1 µs (VERSION call 2630 cycles at 2.63 GHz,
`docs/measurements/BENCH-646108a.TXT:122`; 1.04 M/s on one core,
`docs/laptop-results.md:19`). No IPC round trip was measured on hardware;
the host model's is 230 ns (`docs/locking.md:1177`), the target ≤ 500 ns
(`docs/ipc.md:71`).

### 2.4 Breakdown of one 64 KiB write, native (estimated)

Estimates for the laptop (i9-11950H at 2.5 GHz) unless marked. "Byte loop"
is a volatile byte store or load per byte, taken as about one cycle a byte
**(estimate; the compiler cannot widen volatile accesses)**; `rep movsb` as
about 20 bytes a cycle **(estimate)**.

| Item | Store path | Range path | Status |
|---|---|---|---|
| `files` byte loop, 64 KiB | ~26 µs | ~26 µs | estimate |
| `store` `Vec` allocation and `rep movsb` | ~2-4 µs | — | estimate |
| `store` byte loop, 64 KiB | ~26 µs | — | estimate |
| System calls: call, reply-and-receive ×2 hops, `wait_until`, `interrupt_ack`; range path adds `range_info`, `delete` and a capability transfer | ~7 × 1 µs + switches | ~6 × 1 µs + switches | 1 µs measured per null call; counts from the code; switch cost not measured |
| MMIO: notify, vector arm (write, read back), disarm (virtio); doorbell, CQ doorbell (NVMe) | ~1-3 µs | same | estimate (an uncached read is the slow part) |
| Interrupt delivery and wake | ~2-5 µs | same | estimate |
| Device, NVMe, 64 KiB write into its cache | ~20-40 µs | same | estimate, consumer TLC drive **(unverified; not measured on the laptop's drive)** |
| Device, NVMe, 64 KiB read | ~80-150 µs | same | estimate, as above |
| Flush | 0.05 to several ms; ~0 with power-loss protection | same | estimate, drive-dependent **(unverified)** |
| **Path CPU, total** | **~70 µs** | **~40 µs** | estimate |

So on hardware the copies are of the same order as the device for writes,
and a 64 KiB request is capped near 64 KiB / (path + device) ≈ 0.5-1 GiB/s
at best; a QD-1 read of a 20 GiB blank partition at 64 KiB (327,680 calls)
would take on the order of a minute **(estimate)**. A durable commit
(≈ 6 writes + 2 flushes) costs well under a millisecond of path and device
time against a 20 ms gap: **for durable latency the gap dominates by more
than 10×**, and making the path faster will not show there.

## 3. What must not get weaker

1. **The block contract** (`docs/filesystem.md:356-371`): no ordering among
   requests in flight; durability only by a completed `FLUSH` (covering
   writes completed before it was submitted, `blk/src/call.rs:27`) or `FUA`;
   overlapping writes in flight are undefined and the engine never issues
   them; bounds enforced by the block service.
2. **Bounds**: a client's range (`nacre_store::place` on the store path, the
   kernel range on the range path, `blockserve.rs:252-264`); the write window
   (`blockserve.rs:219-226`); the NVMe gate judging the whole request before
   any part is sent (`controller.rs:472`) and every entry again in
   `gate::permit` (`nvme/src/gate.rs:90`); the GPT guard at every start
   (`nvme.rs:268-276`).
3. **No FUA through the NVMe gate** (`gate.rs:12-14`); virtio 1.2 has none
   (`blk/src/call.rs:61`).
4. **DMA**: windows made at session set-up, never per request; at most
   2 MiB a window and 64 a space (`docs/filesystem.md:287-293`); a window
   goes with its memory capability and the IOMMU is waited for before the
   memory is reused.
5. **Hostile memory** (`docs/ipc.md` 4.8): anything a peer can write is
   copied out once, then validated.
6. **Timeouts**: NVMe Flush may take 30 s, other commands 5 s
   (`controller.rs:26-29`); virtio 2 s (`block.rs:52`); a timeout retires the
   device so nothing late reaches memory a later client is given
   (`controller.rs:418-423`).
7. **Restart** (`docs/design-restart.md` 5.2, 5.4, 6.2): a new driver resets
   the device before `DMA_ATTACH`; after a driver restart everything not
   covered by a completed `FLUSH` is unknown; `files`' first request to a new
   instance is a `FLUSH`; sessions and badges carry the instance number;
   non-durable acknowledgements become `LOST`.
8. **The engine's commit order**: nodes complete, flush, root records,
   flush (`fs/src/fs.rs:1287-1316`); the prefix rule of
   `docs/filesystem.md` 10.2.

## 4. Options

### 4.1 Bulk copies, a reused buffer, a bigger buffer

Replace the byte loops (`files.rs:277-283`, `store.rs:262-264`, `275-277`)
with `copy_nonoverlapping` followed by the fence already there; the system
call that follows is a compiler barrier, as on the read path
(`files.rs:270`) **(to be checked against the `user::call` asm clobbers)**.
Keep one buffer in `store` instead of a `Vec` per call. Raise
`DISK_PAGES` and `store`'s `MAX_PAGES` from 16 to 128 (512 KiB, NVMe's MDTS
under QEMU) or 512 (2 MiB, one whole window).

*For:* tens of lines; no protocol change; halves the request count for
chunks. *Against:* 2 MiB more of `files`' budget (6144 pages,
`docs/design-files-on-disk.md:175`) and of `store`'s (2048). *Safety:*
unchanged; the guarded copy stays where the source is a client's.

### 4.2 Collapse the store hop

The range path is built and tested: `store` hands out a kernel range
(`HANDOFF`, `store.rs:174-176`), the driver enforces it, and a block past it
is refused (`files.rs:197-205`). Using it for the first start too takes
`store` off the data path: one hop and two copies fewer, the same bounds.

What it needs: the `INFO_NACRE` fact `may_format` relies on
(`files.rs:181-183`) reaches `files` from `store`'s `INFO` before the
handoff; and the driver must hold **more than one session**, since `store`
keeps one for the ESP client and `bound`, and today a second `OPEN`
replaces the first (`blockserve.rs:126-131`). Sessions bound to the
presented range's origin, each with its own buffer window, at most four.

*Against:* the driver gains session state, and with it the fairness
question (4.12). `store` keeps its own copy path for the ESP, which is
small and rare.

### 4.3 Vectored transfers in the blk protocol

New `READV` and `WRITEV`: one call, a list of extents (buffer offset, block,
count), at most one list page at the start of the session buffer. The
driver **copies the list out**, then admits every extent (range, window,
gate cover, extent inside the buffer, extents pairwise disjoint for a
write) **before posting any**; a refusal refuses the whole call and nothing
is sent. Then it posts them (at depth 1 in this stage, at depth > 1 after
4.4) and answers once all complete: `OK`, or the first failing extent's
index and status. Reads and writes are never mixed in one call, and `FLUSH`
stays its own call, so a flush is never in flight beside the writes it must
cover.

In the engine, `BlockDevice` gains `write_many` and `read_many` with
default bodies that loop (`fs/src/device.rs:57-67`), so `MemDevice`,
`FaultDevice` and the host tool are unchanged. `Store::write_run` queues
instead of writing; the queue drains in one call before each `flush()` and
when the session buffer is full. This is sound because nothing between two
flushes is ordered (rule 1) and copy-on-write never rewrites a block that a
reachable root names; two queued writes to one block would need a block
freed and reused within one checkpoint, which the waiting-blocks rule
should exclude **(to be asserted, not assumed)**.

*For:* one call, one interrupt arm and one range check for a whole
checkpoint's writes; the enabler for depth > 1. *Against:* a second request
shape in the driver and the fuzzer; the engine's writes are only known to
have landed at the next drain, so an error surfaces later (4.9).

### 4.4 Queue depth above 1

(Built for NVMe, `docs/design-s4-queue-depth.md` sections 15 and 16; what follows
describes the code before that.)

NVMe: `submit` today posts one entry and waits for its completion, and
refuses any completion whose command id is not the one just posted
(`controller.rs:409`). Depth N needs a table of in-flight command ids, a
completion loop that matches ids in any order and refuses unknown or
duplicate ones (retire, as now), one PRP list page per in-flight command
instead of the one at `LIST` (`controller.rs:21`), and `DEPTH` (16,
`controller.rs:24`) as the bound. `gate::permit` still sees every entry; the
gate's cover check still sees the whole request first. virtio-blk: N
chains and N header and status slots instead of one chain at a fixed place
in a one-page queue (`block.rs:178`, `346-348`), and the used ring read for
several ids.

*For:* the device works on several requests at once: on NVMe, 64 KiB reads
at depth 16 approach the drive's bandwidth instead of its latency
**(estimate)**; a checkpoint's node writes overlap. *Against:* the timeout
logic becomes per command; a timeout of one still retires the whole
controller (keep that). Under TCG the device emulation is serial, so the
win may not show in the matrix at all **(expected)**.

### 4.5 Ordering, Flush and FUA: what the Pearl commit needs

The checkpoint needs: every node write complete → `FLUSH` → both root
records written → `FLUSH` (or `FUA` on the root writes)
(`fs/src/fs.rs:1287-1316`). With 4.3 and 4.4:

- The node writes of one checkpoint may be one batch, in any order.
- The two root-record writes (one per ring) may be one batch: each is
  self-checking and recovery takes the newest valid one, so either order
  or only one landing is a state the crash model already allows
  **(to be checked against `docs/filesystem-format.md` root rings)**.
- The first flush cannot go without FUA on every node write. The second
  can be replaced by FUA on the two root writes, saving one flush a
  checkpoint; that needs the gate to admit FUA on a Write (a change to
  `gate.rs:12-14` and its property test) and is useless on virtio. Worth it
  only if measured on the laptop's drive: some drives make FUA a full cache
  flush **(unverified)**.
- The driver never posts a `FLUSH` while writes are in flight, and posts
  nothing after it until it completes. Keeping `FLUSH` out of batches makes
  this structural.

### 4.6 Readahead and write batching: in the engine, not in `store`

`store` the program is a partition guard and should not cache: a cache
there would hold data across a restart of `files` and make `store` a second
place durability is reasoned about. Write batching belongs in the engine's
`Store` (4.3). Readahead belongs there too: read a whole chunk once and keep
it (fixes the 2× read of 2.1, a few lines), then read the next chunks of a
file being read sequentially in the same `READV`. The pager's demand paging
(`docs/pager.md`) is the first real sequential reader **(not measured)**.

### 4.7 Shared-memory ring versus calls

A ring pair as between `vnet` and `net` (`ring` crate, `docs/ipc.md` 4.8,
`docs/design-network.md` 4.4) removes system calls under load and lets
`files` compute while I/O is in flight. Its costs here: `files` is one
thread and deliberately has no doorbells (`docs/filesystem-service.md:42`,
F-3), so a ring needs a second thread or `BIND` in `files`; a second
protocol state machine in every driver, with descriptor validation; and a
re-`ATTACH` on driver restart, as N6 does for `vnet`. A vectored call gets
most of the batching win with none of that. Choose the ring only if S3/S4
measurements show system calls or the lack of overlap dominate.

### 4.8 The window, gate and `inside()` at batch size

Each check is O(1) an extent; a batch of 64 extents is 64 comparisons
against several microseconds of call cost. The rules: check every extent
before posting any (all or nothing); keep `Controller::write`'s whole-request
cover check and the per-entry `permit`; present the kernel range once a
call and look it up once (`range_info`) rather than per extent; sort the
extents once to check disjointness. Fuzz the vectored admit like `admit`.

### 4.9 Partial batches and errors

A refused batch (bounds, window, gate, malformed list) posts nothing. A
device error or medium error on one extent after posting: the driver still
waits for every posted command (they own the buffer, 4.10), then answers
with the first failing index. The engine treats any failed write in a batch
as it treats a failed write today: the pool fails and is reopened in place
once (`docs/filesystem-service.md:370`), and everything not covered by the
last completed checkpoint is gone. A timeout retires the device as now;
the call answers `TIMEOUT` and the state of every extent is unknown. Reads:
the failing extent's index lets the engine report the right block; data of
the others is valid.

### 4.10 DMA buffer ownership and IOMMU lifetime

The session buffer is the client's memory object, mapped for the device at
`OPEN` and unmapped at close or a replacing `OPEN` (`blockserve.rs:298-321`).
With a synchronous vectored call, ownership is simple: the client thread is
blocked from the call to the answer, and the driver answers only after every
posted command completed or the device was retired. Rules to keep:

- No per-request `DMA_MAP`. More than 2 MiB in flight means several windows,
  made at `OPEN` (one capability each), counted against the 64 a space.
- A `close` or replacing `OPEN` while commands are in flight is impossible
  with one thread serving; with several sessions (4.2) the driver must
  drain or retire before unmapping a session's window.
- On driver death the kernel tears the DMA space down and waits for the
  IOMMU before the window goes (`docs/iommu.md` 11.4); the memory itself is
  `files`' and stays, but it may hold partial reads: `files` must treat it as
  garbage after `GONE`.

### 4.11 The restart design

- **In flight at a crash.** Depth N means up to N commands' effects unknown
  instead of one; the rule "everything not covered by a completed `FLUSH` is
  unknown" (`docs/design-restart.md` 5.4) already says this. Nothing new
  for the engine.
- **Reset before attach** matters more: a stale command of the old
  instance could DMA once bus mastering is on again. `docs/design-restart.md`
  5.2 found `block` attaching first; at `98bffd4` it resets
  (`block.rs:110`) before `dma_attach` (`block.rs:182`), as `nvme` does.
  Depth > 1 must keep that order and its test.
- **Durable commit id.** A durable answer is given only after the second
  flush completes, whatever the batching. With group commit (S5), every
  commit waiting on an interrupted checkpoint answers not durable; the
  generation and `LOST` rules hold unchanged.
- **Re-`ATTACH` and instances.** Vectored calls keep the session a call
  protocol: a restarted driver answers the old session's next call with
  `NO_SESSION`, `files` re-`OPEN`s, `FLUSH`es, reopens in place. Sessions
  bound to the instance (badge carries the instance number) as R1 did for
  `files` and `net`. Only a ring (4.7) would need an N6-style re-`ATTACH`.
- **The kill harness** (`x86-*-crash`) gains strength: with depth > 1, a
  SIGKILL leaves QEMU with several requests issued to the host, some done,
  some not, which is closer to the reordering the engine's host power-cut
  harness models.

### 4.12 Memory bounds and fairness

Per session: its buffer windows (client's budget), one list page, at most
`depth / sessions` commands in flight (driver state ≤ 16 entries and 16 PRP
list pages, fixed at bring-up). Per call: at most 64 extents and the
session's buffer. Across sessions: the driver takes calls in arrival order
and runs one call to completion, so a 2 MiB batch delays the ESP client by
one batch, bounded. Inside `files`, one thread serves every client; fairness
among them is `files`' existing rule (the 20 ms gap, F-16), not the
driver's.

### 4.13 Group commit (the 20 ms gap)

Status: built (S5, branch `storage-s5`). The code is
`files/src/service.rs` (`request_grouped`, `due`, `flush`),
`files/src/service/group.rs` (the policy and its named constants) and the
loop in `user/src/bin/files.rs`; tests are `files/tests/group.rs`.

The gap exists to bound checkpoints (F-16, 50 a second). Before S5 the one
service thread slept out the gap *before* handling a durable request, so
commits of K sessions were served one after another, each a checkpoint
20 ms after the last: K commits took K gaps, and every other session was
blocked meanwhile.

**What S5 does.** A durable request (the `DURABLE` label bit or `SYNC`) is
applied as an atomic commit, kept with the reply object of its call
("parked") and not answered. The service goes on receiving. When a
checkpoint is due, it makes **one** checkpoint (`Fs::checkpoint`: nodes,
flush, both root records, flush) and answers every parked request with the
result, after the checkpoint has returned. A commit that did not need the
checkpoint (nothing unsaved) is answered at once.

**The policy** (documented with the constants in `service::group`):

1. A checkpoint is made no sooner than `CHECKPOINT_GAP_NS` (20 ms) after the
   last began. Unchanged: this is the F-16 rate bound, 50 checkpoints a
   second, whoever asks.
2. **After an idle period the first durable commit is not held**: the last
   checkpoint is more than a gap old, so the checkpoint is due at once. The
   service first takes what is already queued (at most `DRAIN_MAX` = 8
   requests, so a client that keeps calling cannot postpone it), so commits
   sent together share it, then makes it. A lone commit costs the service's
   own time (checkpoint, ~2 ms on the laptop's drive) and not a gap. This
   was already true of the old `delay` for a request that arrived after an
   idle gap; the difference now is that nothing else is blocked while a
   commit waits.
3. Commits that arrive inside a gap wait for its end and share one
   checkpoint: K commits in one gap cost one checkpoint, not K. The commits
   that arrive *during* a checkpoint are queued while the thread is busy and
   are taken after it, so they share the next.
4. **A single client committing back to back is still held to one commit
   a gap**: the gap is the rate bound and group commit does not change it.
   The laptop's 20.0 ms median for a lone serial committer
   (`docs/storage-bench-laptop.md`) is this, and is not changed by S5 except
   by lowering the gap. That is an owner decision (below): at 5 ms the
   bound would be 200 checkpoints a second and the ring of 64 root slots
   would turn in 0.3 s. The gap is also what `REUSE_DELAY` (3, in
   `fs/src/format.rs`) is worth in time: it counts **checkpoints**, not
   time, so a freed block is protected from reuse for 3 gaps = 60 ms at
   20 ms, and only 15 ms at 5 ms (the older-root protection window
   shrinks with the gap).

**What a parked commit is visible as.** A parked durable commit is applied
before it is durable: other sessions read its data in the meantime (as they
read any atomic commit), and a transaction of another session that
conflicts with it answers `CONFLICT` even if the group's checkpoint then
fails and the commit never lands. Both are as for non-durable commits; only
the answer to the committer waits.

**Every answer durable or none.** A parked request is answered `OK` only
when the checkpoint returned `Ok` and the pool has not been opened again
since the request was applied (`generation`). If the checkpoint fails (a
write or a flush; `Fs::checkpoint` fails the pool), the pool is opened again
and every parked request answers `FAILED`; if another request failed the
pool while they waited (a read that met a failed device), they answer
`FAILED` too: what they did is gone. The `SYNC` rules are as before: a
number from a lost generation says `LOST`.

**Restart.** A request parked when the service is killed gets no answer
from it; the client's call ends `Restarted` (R1-R5) and nothing retries
it, as for any call in flight. A parked commit is not durable, so the
client is told nothing false.

`NO_SESSION` answered to a parked call (its session closed or was evicted
while it waited) means the **outcome is unknown**: the commit was applied and
may or may not reach a checkpoint. A client treats it like `Restarted`.

**With a driver that is replaced (W2/W3, `docs/restart-w2.md`).** One pool of
`REPLY_OBJECTS` reply objects serves two kinds of parked call: **applied**
(a grouped durable commit, applied in memory and waiting for the checkpoint:
`Service::parked`) and **not started** (a call that came while the driver
was gone, kept by `attach::Attachment` and run after the reopen). Rules:

- An applied request is **never run again**; only the pool says what became
  of it. A checkpoint that meets the driver's loss is not answered: the
  whole group stays parked (`Service::flush` returns nothing and keeps it).
- Nothing is flushed while detached (`Service::due` is `None`; the program
  does not make the "every reply object is bound" wait either, it answers
  `FULL`), so the group is held until the reattach.
- After the rewire `Service::resolve_parked` answers **every** member by the
  reopened pool's head with `attach::resolve`'s rules for a durable commit,
  against the checkpoint **that member** waited for (`Parked::target`: the
  one after the pool's last when it was applied, after any space it made, so
  members of one group may differ): `OK` only if the head is exactly that
  checkpoint and the new device was flushed; `ABORTED` if the head is the one
  before; otherwise `FAILED` (a head past the member's target is in doubt: not
  `OK`; one older than the request began on is also an alarm). `OK` carries
  the new generation. A create that is not `OK` gives its handle back.
- A parked member also remembers the opening (generation) of the pool it was
  applied in. A pool opened again under it (a failed checkpoint of another
  request) does not hold its change, and a later checkpoint may reach the
  same number as its target for other requests: such a member is answered
  `FAILED` at the next `flush` (before its checkpoint) and, if it is still
  parked at a rewire, by `resolve_parked`, which follows the rewire's own
  generation bump only for members of the opening the driver went under.
- A parked `SYNC` whose checkpoint did not land is `LOST` (what `SYNC` says of
  an acknowledged and not durable commit), the other members `ABORTED`.
- The reply object a call that is not kept would take is not taken
  (`Replies::take_if`): none is lost to a loss met with nothing to keep.
- The matrix ends the driver under the group's checkpoint in `x86-files-rewire`
  and `x86-nvme-rewire` and, with `files-group=off` on the stick (the file
  service does not group), under a plain request in the `-ungrouped` lines
  (W2's in-flight resolve). The restart and rewire lines use a second client
  of 20 commits (`CHURN_SECOND_SHORT`), the crash and block lines 100.
- The capability table has 32 slots (`abi::SLOTS`), and what a full set of
  sessions needs is kept: a token each and the three an `OPEN` holds. Reply
  objects are made when wanted, only while the free slots exceed
  `group::MAKE_ABOVE`, and idle ones are given up (or the group's checkpoint
  is made, which returns the answered ones) when they fall below
  `group::SHRINK_BELOW`; a receive with no free slot takes no capability and
  an `OPEN` is refused `FULL`, the service does not end. The program checks
  at start, after its heap, that `SESSIONS` + 3 slots are free. With `files-group=off` no pool exists
  (each call kept is made when wanted and deleted when answered). An earlier
  build made nine objects at start and a ninth session could not open
  (`receive` failed `Full`, seen as the crash line's last boot).
- A request the loss interrupted *while it was being applied* is the single
  `Interrupted` of W2 (its commit never began a checkpoint of its own when
  grouped: `ABORTED`).
- The answers of the resolved group go out before the calls that waited.
- Host tests: `files/tests/group_rewire.rs` (the driver goes at every device
  call of a K-session grouped checkpoint, applied or not, new device flushed
  or not, with the drive's volatile cache and a power cut after every `OK`;
  members with different targets).

**Reply objects.** One thread, `REPLY_OBJECTS` = `SESSIONS + 1` reply
objects: one armed to receive, and each parked call keeps its own until it
is answered. A closed session's parked calls are answered `NO_SESSION`
and their objects taken back; when every object is bound, the service
waits for the checkpoint.

**What is not weakened.** Checkpoint order and the flush before the root
record are the engine's, untouched. The NVMe write gate and the driver are
not touched. Atomic requests are not delayed any more than before (they
never were); a request with `DURABLE` inside an open transaction, which
makes no checkpoint, is no longer held for the gap.

**Measured** (QEMU, TCG: emulation, host shared with other work, so
figures move several ms between runs; the laptop was not run).

- *Back-to-back durable commits, one client* (`bench`, 64 commits): median
  34.4 ms (virtio-blk) and 28.6 ms (NVMe) before; 21.7 and 21.5 ms after, on
  a quieter host. The runs are not comparable to better than the host's
  noise, and S5 is not expected to move this figure: under TCG the
  checkpoint itself takes 16-25 ms (`files: timing: durable requests`),
  which is longer than the gap, so the gap does not bind. On the laptop it
  does bind (checkpoint ~2.3 ms), and S5 leaves a serial committer at one
  commit a gap (point 4 above).
- *Lone commit after idle* (new bench line, 16 commits each after two idle
  gaps): median 15.9 ms (virtio-blk), 16.1 ms (NVMe), which is the
  checkpoint's own time under TCG; the service no longer adds a gap to it
  (it did not before either: `delay` was already 0 after an idle gap).
- *Two clients committing together* (the boot client of `x86-virtio-blk-persist`
  and `-crash` is now two: `/churn` 200 commits and `/churn2` 100, in
  threads with a session each): the line makes 300 durable commits a
  boot in 29.1 s against 200 in 29.5 s with one client before. The extra
  100 commits ride on the first client's checkpoints. Host test: K = 4
  sessions, one new commit and one checkpoint's flushes, against K.

## 5. Recommendation and stages

Line counts are estimates, code then tests.

| Stage | Change | Lines | Tests | Win, and how it is measured |
|---|---|---|---|---|
| **S0** | Measure. `files` prints the time of its open, `may_format`, format and of each durable commit's checkpoint (cycles, from the clock it already reads). A `bench` role of `files`: write and read back N MiB sequentially through one session, report MiB/s and requests. Matrix lines `x86-virtio-blk-bench`, `x86-nvme-bench`, reported not gated. A host test with a counting device pinning the request counts of section 2.1. A laptop stick variant that runs `bench` on the window | 150 + 150 (Python 80) | the lines; the host test | Baselines for everything below, under TCG and, by one owner run, on the laptop |
| **S1** | 4.1: bulk copies in `files` and `store`, one buffer in `store`, session buffer 128 pages; the engine keeps its last chunk (2× read) | 60 + 80 | existing block lines; a host test that a sequential read reads each chunk once | Path CPU a 64 KiB request: ~70 → ~25 µs (estimate); `may_format` time; `bench` MiB/s. TCG should show it, since byte loops are expensive there too **(expected)** |
| **S2** | 4.2: data always on the kernel range; `INFO_NACRE` before the handoff; driver sessions per range, at most four | 200 + 150 | block and NVMe lines unchanged in output; host tests of session admission in `blk`; `bound` gains "two sessions at once, neither sees the other's range" | One hop and two copies fewer on first start; the store path's figures become the range path's |
| **S3** (built, section 9) | 4.3: `READV`/`WRITEV`, list copied out and admitted whole; `BlockDevice::write_many`/`read_many`; write-behind in `Store`; assert no two queued writes overlap | 250 + 300 | `blk` host fakes; fuzz target for the vectored admit (the list is hostile); `FaultDevice` power-cut harness with batches cut at every extent and in every order; crash lines | Calls a checkpoint: ~8 → 4 (two batches, two flushes); `bench` with S4 |
| **S4** | 4.4: NVMe depth ≤ 16 with an id table and per-command PRP lists; virtio-blk N chains | 300 + 300 | `nvme/src/fake.rs` with out-of-order, duplicate and unknown completions, a timeout mid-batch; `gate::permit` property test unchanged; virtio fake in `blk/src/service.rs`; the kill lines | `bench` read MiB/s at 2 MiB batches on the laptop (expected several ×, **unverified**); checkpoint write phase ≈ one device latency instead of six. TCG may show nothing |
| **S5** (built) | 4.13: group commit in `files` | 120 + 150 | service host tests: K sessions, one checkpoint, every answer durable or none; crash line with two churning clients | Durable commits a second with K clients: 50 → up to 50·K, same checkpoint rate |
| deferred | 4.7 ring; FUA on root records (4.5); readahead beyond one chunk (4.6; built as S4d, section 10) | — | — | Only after S3/S4 figures |

**First: S0, then S1.** S0 because no line measures what this note is
about and the only storage figure is the policy gap; S1 because it is local,
small and removes the largest estimated CPU term. S2 before S3 so the
vectored call is built once, on one path. S4 depends on S3 (a single-threaded
client cannot keep more than one plain call in flight).

Crash-kill interplay at each stage: S0-S2 change nothing in the crash
model and the existing lines must pass with identical `churn found k ≥ K`.
S3 and S4 change what is in flight at a kill; the crash lines run with
`--kills 10` locally at each of them, and the host power-cut harness gains
batch cuts before the stage merges.

## 6. Decisions for the owner

1. **Store hop.** Take `store` off the data path (S2), keeping it as the
   table reader, the range granter and the ESP's server; the driver then
   holds up to four sessions. *Recommend:* yes.
2. **Vectored calls before rings.** Keep the block session a call protocol
   with `READV`/`WRITEV`; build a ring only if measurements after S4 show
   system calls dominate. *Recommend:* yes.
3. **Group commit.** Let durable commits arriving within one 20 ms gap share
   one checkpoint (S5). It changes service behaviour clients can observe in
   timing only. *Approved by the owner; built.*
3a. **The gap itself.** S5 keeps 20 ms as the rate bound, so a single client
   committing back to back still gets one commit a gap (4.13, point 4). A
   smaller gap (say 5 ms) would cut that client's latency to ~7 ms and
   raise the bound to 200 checkpoints a second, which F-16 was written
   against, and `REUSE_DELAY`'s 3 checkpoints would cover 15 ms, not
   60 ms. (A reviewer puts the latency at ~5 ms, not 7: the gap is measured
   from the start of the last checkpoint.) *Not changed; owner to decide.*
4. **FUA through the NVMe gate.** Admit FUA on Write for root records only,
   saving one flush a checkpoint. *Recommend:* not now; measure flush and
   FUA cost on the laptop's drive in S0 first.
5. **Session buffer size.** 128 pages (512 KiB) per session in S1, or one
   whole 2 MiB window. *Recommend:* 128 pages; 2 MiB with S3.
6. **A laptop run.** S0's bench stick on the laptop window, once, read and
   write. *Recommend:* yes; it is the only way to see S3/S4's win.

## 7. Open questions and unverified claims

- Why the virtio-blk runs charge `files` 1.3-3.5 s of CPU and the NVMe run
  0.86 s for the same work (2.2). Possibly the donated context, the
  virtio wait loop, or host noise; S0's per-phase times should tell.
- The stretch of 96 ms commits in one virtio run (k = 61-105), not seen in a
  second run: host load, or something in the guest?
- **Timeouts disagree**: `files` gives a disk call 15 s (`files.rs:159`),
  `store` 15 s (`store.rs:38`), but NVMe Flush may take 30 s
  (`controller.rs:29`). A Flush between 15 and 30 s fails the pool while the
  driver still waits. A batch at depth 1 multiplies the worst case by the
  extent count. The client deadline must be at least the driver's worst case
  for a whole call, or the client should wait for the driver's `TIMEOUT`
  answer. Found reading the code; its effect not tested.
- Whether a block can be freed and reused within one checkpoint (4.3), which
  would make two queued writes overlap.
- Whether both root-record writes may be in flight together (4.5).
- Whether `copy_nonoverlapping` before the call is ordered correctly for the
  device without volatile stores (4.1): the system call must be a compiler
  barrier for memory.
- Device latencies, the FUA cost and whether a controller or virtio reset
  drops the volatile cache: estimates or unknown (2.4,
  `docs/design-restart.md` 5.4).
- Whether TCG can show S3/S4 at all, and whether KVM with VT-d emulation
  works for these lines (`docs/design-files-on-disk.md:249-250` says it was
  not tried).
- Native costs of a context switch and of an IPC round trip with a
  capability on the laptop: not measured.

## 8. S2 as built

What changed, against section 4.2:

- **Data always on the kernel range.** The first start of `files`
  (`ROLE_DISK_SERVICE`) asks `store` for `INFO` (which says the partition has
  the Nacre pool type, `INFO_NACRE`, so `may_format` is known before the
  handoff), then `HANDOFF`, then opens a driver session and presents the range
  on every transfer, as the second start already did (`DiskDevice::open_on`).
  `store` is not called again. It stays the table reader, the range granter
  (`HANDOFF`, and `RANGE` through its `RANGE_BADGE`) and the ESP's server; its
  own data path (`transfer`, `open_client`) serves the ESP only. A `HANDOFF`
  the driver refuses (a write range outside the gate's window, say) makes the
  first start refuse the partition, as a partition with no pool does.
- **Driver sessions, at most eight** (`nacre_blk::MAX_SESSIONS`; four until the file
  service got one for each part of its volume, `docs/design-strands.md` 7.1). A session is
  one client badge's: `OPEN` by a badge that holds one replaces it, by another
  badge takes a free place, and with none free is `FULL` and nobody's session
  is touched (`open_place`). Only the opener's badge uses its session
  (`session_of`); a call whose badge opened none is `INVALID`. `RELEASE`
  (supervisor badge only) names a badge and ends that badge's session. Each
  session has its own window (`STRIDE`, 2 MiB apart, in the driver's address
  space and in the device's DMA space, mapped at `OPEN` and unmapped at close,
  never per request), and its own `DERIVE` range (it was one for the whole
  driver). The `Device` trait takes the session's IOVA. The driver still serves
  one call at a time, so a close never meets a request in flight (4.10).
- **Badges and places.** `CLIENT_BADGE` is `store`'s and the range client's
  (one place: the same badge); `FIRST_FILES_BADGE` is the first start of
  `files`; `PROBE_BADGE` is the range client's second session; a supervised
  instance has `client_badge(instance)`. At the range client's time that is
  three places taken, and a fourth for the next. All three first-start badges
  (`FIRST_START_BADGES`) are released by the root task as soon as the range
  client has ended (so a dead client's buffer does not hold a place or a DMA
  window for the driver's life), by the bench path as by the supervised one;
  the supervisor releases them again at its start and retries what failed
  through `pending`. With a supervised instance starting while its predecessor
  is not yet released, each with four parts at most, all eight places can be
  taken; one badge more is `FULL`.
- **An open is checked against its object.** The driver maps the buffer
  and reads the last claimed byte (guarded) before it makes the DMA window; an
  object with fewer pages than claimed is refused `INVALID`, so a bad client
  cannot send the device past its window and retire it for everyone.
- **The first start trusts `INFO` only if it is the range's.** `files` compares
  `INFO`'s blocks and first block with the range it was handed
  (`nacre_store::describes`) before it lets `INFO_NACRE` format anything, and
  gives back the range and the buffer when it refuses.
- **The range client holds read-only ranges.** `bound` derives a read-only range
  of each partition and deletes what the storage manager gave; the matrix
  requires that a write through the data partition's is refused. Not done: a
  session's default (no range presented) stays writable where the device
  allows, because `store`'s ESP path writes through its own session without a
  range; only `files` presents a writable range, and the gate and the window
  still bound every write.
- **Not weakened.** The NVMe gate (serial, NSID, block size, window) and the
  GPT guard are in the driver before any session; the window check on every
  write and the whole-request cover check are unchanged and apply to every
  session; each session's DMA window is made at `OPEN` and the IOMMU confines
  the device to the windows; the sticky read-only latch, `SHUTDOWN` (supervisor
  badge), the restart cascade and `RELEASE` keep their rules; `RANGE_BADGE`
  still makes `RANGE` and nothing else, and a client's `RANGE` is still
  refused (`bound`). `bound` gains "two sessions at once, neither saw the
  other's buffer" and "... narrowed range".

Measured, QEMU TCG on a loaded host, one run each (emulation, not a drive's
figures; noisy: the commit median is the 20 ms gap plus noise). The bench's
first run is the first start of `files` and is the one that moved (it went
through `store`; now through the driver on the range); its second run was on
the range already.

| First run | virtio-blk before | after | NVMe before | after |
|---|---|---|---|---|
| open, blank partition (probe and `may_format`) | 2.25 s (2.20 s) | 0.43 s (0.40 s) | 2.54 s (2.48 s) | 0.46 s (0.40 s) |
| write 4 KiB per request | 2958 KiB/s | 3516 | 1785 | 2926 |
| write 64 KiB per request | 6530 KiB/s | 8476 | 8820 | 11939 |
| read 64 KiB per request | 9292 KiB/s | 10262 | 10646 | 14348 |
| durable commit median | 22.5 ms | 22.3 ms | 21.9 ms | 22.4 ms |

Second run (range path both times): virtio-blk write 64K 8.8 → 5.5 MiB/s, read
64K 9.8 → 7.9; NVMe write 64K 7.5 → 10.7, read 64K 7.2 → 12.8: the swings in
both directions are host noise; the second run's code path did not change
except for the session table. The request counts are the same (521 / 137 / 41
writes, 512 / 128 / 32 reads).

**What a file service that is captured reaches, today (read from the code, 2027-01-01; what it is now is said after the table).** Before the pins: a session whose client
presents no range has the whole disk to read (`user/src/blockserve.rs`, "A client that presents no range"); the range
on a transfer is a guard against a fault in the client, not a boundary against a captured one. Where writes stop is
the driver's:

| Driver | Reads | Writes |
|---|---|---|
| NVMe | the whole drive | only the window of the build's gate (`nvme/src/controller.rs` `write`, `gate.rs`; and `Roots.write` in `blockserve`); none in a build without a gate |
| virtio-blk | the whole disk | the whole disk where the disk is writable: the driver has no window (`user/src/bin/block.rs`, `write: None`) |
| USB disk (`usbdisk`) | the whole stick, until the session is pinned (below) | none, except `WRITER_BADGE` in the save build |

There is no AHCI driver. **PIN** (`nacre_blk::op::PIN`, `PINNED_BADGE`) is the way to make a session reach a range
and nothing else: the supervisor binds the badge to `start..start + blocks` (and to reading, or to writing where the
driver and the build allow it: it only narrows) before the client opens, an `OPEN` by that badge with no pin is
refused, and neither a re-`OPEN`, a `DERIVE`, a presented range nor an info call gets past it. The pin is refused
while the badge holds a session, ends with the session's `RELEASE`, and with the driver. The driver holds eight pins
(`PINS_MAX`: an instance whose release is retried and its successor, each with four parts of a volume at most); a full
table refuses a new pin and drops none. Each part has a badge of its own (`part_badge`), its own pin and its own session;
two parts of one client never have a block in common, and no session is ever widened. To the record of failed flushes
(`Unflushed`) they are one client, which is told once and forgotten when its last part is released.

**Since the internal pool's PIN.** Every driver that serves with `blockserve` refuses, by default, the `OPEN` of the
badges that are a file service's and have no pin: `PINNED_BADGE` (a stick's Pearl partition), `FIRST_FILES_BADGE` (the
internal pool's first start) and every `client_badge(n)` of an instance from 1 up (`nacre_blk::needs_pin`). Root binds
them: the first start's before the service starts (from what `store` says of the data partition), each supervised
instance's before it starts, and the running instance's again on a new driver before the file service is put on it. It
is a badge's default, not an argument: nothing root leaves out opens the whole disk. The write word of a pin is the
partition's flag and what the driver and the boot allow, whichever is less. What stays on the whole disk, on purpose:
`store` (`CLIENT_BADGE`: it reads the partition table to find the partition), the range client `bound` and
`unsupervised_files` (test kernels with no shell: `block`, `storage-bench`, `ramdisk-test`; none of `full`, `full-save`,
`full-nvme-write`, which have `shell`), the `WRITER_BADGE` and the [`whole_badge`] sessions of `usbdisk` and the
RAM-disk test. The file service checks at each start, and again on a new driver, that the block before its partition,
the one after it and block 0 are refused.

## 9. S3 as built

What changed, against section 4.3. The protocol is built once, on the S2
path (driver sessions, one per client badge).

- **The calls.** `READV` (12) and `WRITEV` (13), words `[count, 0, 0, 0]`
  (`WRITEV` word 2 non-zero asks for `FUA` and is `UNSUPPORTED`, as for `WRITE`;
  any other word non-zero is `INVALID`). The first page of the session buffer
  is the list: up to 64 entries (`nacre_blk::MAX_EXTENTS`) of 24 bytes (buffer
  offset in bytes, first logical block, logical blocks; three little-endian
  `u64`, `nacre_blk::entry`). The data of extent `i` is in the buffer at its
  offset, which is a multiple of 4096 and not below the list page (4096), so the
  client has 127 pages of a 128-page buffer. A client presents a range as for
  `READ` (blocks relative to it); the range capability is consumed as for the
  other data calls, and a call whose badge opened no session is `INVALID`
  (`uses_session`), so a new driver instance answers an old client's vectored
  call as it answers its `READ`: the instance is lost (`instance_lost`).
- **Admission, whole, before anything is posted** (the list; the device's own
  gate may still refuse extent `i` after `0..i` were written, so the call is
  not atomic: a failure leaves the extents before its index done and the rest
  unknown to the client) (`nacre_blk::plan`, pure, no
  system call; `blockserve::vector` around it). The driver **copies the list
  out once** with the guarded copy (a buffer that went ends that session only,
  `GONE`), then, for every extent: not empty; `count * logical` does not
  overflow and fits `MAX_TRANSFER`; the data is inside the window, page aligned
  and past the list page; the blocks are inside the range (the session's
  narrowed one, or the presented one). Pairwise: no two extents share a byte
  of the buffer (reads and writes), and for a write no two share a block of the
  device. A write also needs the session's range and the device to take writes
  (`READ_ONLY`), and, where writes are allowed on a window only, every extent
  inside the window (`blockserve`, as `WRITE`'s) before the first is posted.
  Disjointness is checked pairwise (at most 64 extents: 2016 pairs) rather than
  sorted. A refusal answers `BAD_LIST` (10; or `READ_ONLY`) for the whole call and
  posts nothing. It is **not** `INVALID`, which a driver with no session of the
  caller's also answers and which `instance_lost` reads as a replaced driver: a
  refused list must not make `files` detach and wait for a rewire. The fuzz target `blk_vector` and the property test
  `a_hostile_list_never_writes_outside_what_it_may` hold the invariants;
  `bound` runs honest and hostile lists in the kernel on both drivers.
- **Execution.** (Before S4b and S4c: both drivers now have up to 16 requests
  in flight, `docs/design-s4-queue-depth.md` sections 16 and 17.) The extents are posted
  one after the other, in the order given, none after a failure, each through the driver's own
  `Device::write`/`read`, so the NVMe gate (serial, NSID, block size, window),
  the `Controller::write` cover check, the GPT guard, zero mode, the sticky
  read-only latch and `SHUTDOWN` apply per extent unchanged, and a trace line
  (`drv: begin write N`) and the stuck counter of the restart tests count
  extents. Nothing in the protocol depends on that order (disjoint extents):
  S4 may post them all and answer when all complete. The answer is `OK`, or the
  first failing extent's status with its index in word 1 (`MEDIUM` also names
  its block in word 0); the other extents of a failed write are unknown (a
  prefix has been written at depth 1), and the buffer of a failed read is
  unspecified except the extents before the failing index.
  `FLUSH` stays its own call, so no flush is in flight beside writes it covers.
- **A new wait** (`nacre_blk::VECTOR_BUDGET_NS`, 5 s, `docs/storage-waits.md`):
  a batch starts no extent after it has spent 5 s, and answers `AGAIN` (9) with
  the index of the first extent **not posted** in word 1. Nothing is in flight
  and the device is healthy, so this is not `TIMEOUT` (which retires). The
  client (`nacre_blk::send`, used by `DiskDevice`) sends the rest as a new
  call, at most `VECTOR_RESUMES` (16) times; the driver always posts the first
  extent of a call, so each resume progresses. Safe because the extents are
  disjoint, those before the index completed and the rest were never posted.
  A batch that still is not done after 16 resumes is a `Timeout`. Without the
  resume, two 5 s stalls before the first successful checkpoint would have
  failed the pool and left it read-only after recovery.
- **The engine.** `BlockDevice::write_many`/`read_many` (default bodies loop;
  `MemDevice`, the host tool and the other fakes are unchanged) and
  `batch_bytes` (what one request holds). `Store::write_run` queues the write
  (whole blocks, **asserted pairwise disjoint**: a second queued write to a
  block is `Error::Internal`, never reordered silently) and the queue goes to the
  device as one `write_many` when it holds 64 extents or `batch_bytes`, before any
  flush (`Store::sync`, the only way the engine flushes), before a read of a
  queued block, and the two root records are a second `write_many` after the
  first flush. A checkpoint is therefore **two batches and two flushes: four
  calls** (three with `FUA`) for up to 127 pages and 64 extents; bigger
  checkpoints send more batches before the first flush. A failed checkpoint
  discards its queue (the pool is failed with it) so it cannot reach the device
  among the writes of one that succeeds.
  `DiskDevice` in `files` packs a batch into the session buffer, splits an
  extent that does not fit and sends one `WRITEV` per buffer. `read_many` and
  `READV` are built and tested the same way; the engine's caller came with
  readahead (section 10).
- **Crash and restart.** Rule 1 is unchanged (everything before a completed
  flush is durable, nothing between two flushes is ordered), so a batch is one
  write request whose effect is unknown until a completed flush, and the
  engine acknowledges nothing it holds back. `FaultDevice` completes a batch's
  extents in a chosen order (`BatchOrder`) and `fs/tests/crash.rs` cuts the
  power before every extent of every batch, extents last first, rotated and
  shuffled, with any subset of the unflushed writes kept: every disk opens,
  checks, and holds exactly an acknowledged checkpoint or the one in the
  making. **Mutation-checked:** a flush before the queue is drained, and a
  second flush skipped, both fail it (`OlderRoot`, `holds none of the allowed
  states`). The rewire host test (`files/tests/rewire.rs`) loses the driver in
  the middle of a batch with any subset of the extents in the drive's cache:
  `COMMIT DURABLE` is answered `OK` only if the reopened pool holds the commit
  and was read from a flushed device (`docs/restart-w2.md`), never for what did
  not land, and an interrupted batch is never run again (a client sees a failed
  write, as for a failed `WRITE`).
- **For S4.** The overlap assert covers the queue only. With a batch in
  flight while the next is queued (depth above 1), the batches in flight must be
  covered too, and the engine must not queue a write to a block of a batch not
  yet completed.
- **For FUA on a vectored write (later).** FUA covers the whole call: the
  driver answers only when every extent is on the medium. The crash harness must
  then model the FUA extents of an in-flight batch as pending (any fate) until
  the call returns, which `FaultDevice` does not do today (it logs each extent as
  a completed write with `fua` set); that change is part of adding FUA, not done
  here, and `DiskDevice::write_many` refuses `fua` until then.
- **Not done.** Depth above 1 (S4); `FUA` on a vectored write; the ring;
  readahead into `READV` (built since, section 10).

Measured, QEMU TCG on a loaded host (another build and matrix ran beside), the
bench's second run, calls to the driver (counts are exact; speeds are noise, and
this host was slower for the S3 run, which says nothing about S3):

| Calls to the driver (virtio-blk, `bench`) | `c184ace` (S2) | S3 |
|---|---|---|
| 64 durable commits: writes + flushes | 442 + 130 = 572 (8.9 a commit) | 130 + 130 = 260 (4.06 a commit) |
| 2 MiB written in 4 KiB / 16 KiB / 64 KiB requests (device writes, flushes) | 28 / 22 / 22 writes, 4 / 2 / 2 flushes | 8 / 7 / 7 writes, 4 / 2 / 2 flushes |
| 2 MiB read in each size | 16 reads | 16 reads (no engine caller of `READV`) |

The matrix line checks the first row (`check_bench`: at most four calls a
checkpoint, a count). NVMe's counts are the same by construction (the same
engine path) and `x86-nvme-bench` passes the same check; the laptop has not been run.

## 10. S4d as built: readahead

A file read in order has its next chunks read in the request that reads the
current one (`fs/src/store.rs`, `Stream`, `Store::kept_chunk` and `read_chunk`;
`fs/src/fs.rs`, `Fs::stored_chunk`), on both pool versions.

- **When.** The store follows the two files read last (`STREAMS`). From the third
  chunk in a row on, a request for a chunk that is not in memory asks for more:
  as much again as the reader's request at first, twice that each time all of it
  was used, up to 384 KiB in one request (`STREAM_BYTES`: three chunks of the
  default 128 KiB, what one session buffer holds). A read that covers several
  chunks asks for those together from the start. Of chunks above 128 KiB two do
  not fit, so files made with them are read as before, but for a short last
  chunk.
- **Waste.** Chunks read ahead are lost when the reader goes elsewhere, when
  another file or another version of the file takes their place, and at every
  write and flush, which drop everything kept (the rule of S1). Each loss doubles
  the number of chunks that must be read in order before the next try (2 to 64),
  and each window that was all used halves it. So a reader that alternates with
  durable writes reads at most a fifth more over 8 MiB, in no more requests
  (`a_reader_beside_a_writer_wastes_little`), and less the longer it goes on.
  Files of three or more read in turns have nothing read ahead unless a turn is
  longer than two chunks. The engine's own callers may read more than 384 KiB at
  once; such a read at random places can have a window read past its end (the
  service's requests are at most 64 KiB).
- **Memory.** At most 768 KiB of chunks kept, of the service's 12 MiB heap, and
  one request's buffers (384 KiB) while it is under way. Before, it was one chunk
  of at most 256 KiB.
- **Nothing is checked less.** Each chunk is checked against its pointer's hash
  before it is kept, and the pointer is looked up again when the chunk is asked
  for, so a kept chunk is used only for the content the reader's view names.
- **A chunk ahead that fails** (its read, its hash, its pointer) is dropped, the
  chunk that was asked for is read alone, and nothing more is read ahead for this
  reader until it goes elsewhere. The error is that of the read that asks for the
  bad chunk.
- **A timeout is the exception.** It is answered at once, so that a request never
  waits twice, also when the chunk that timed out is one nobody asked for yet. The
  service then opens the pool again, as after any device error of a read: open
  transactions and changes not yet durable are lost. Before readahead that came
  only when the bad chunk itself was read.
- **Transactions.** A chunk read ahead is not in the transaction's list of what
  it read, so it cannot make a commit conflict.
- **At depth.** Both drivers have the extents of a `READV` in flight together (NVMe
  since S4b, virtio-blk since S4c).

Measured with `x86-nvme-bench` (QEMU, TCG: emulation, so only the counts carry
over), four runs of each build in turn, on a machine that ran other tests too:

| | Before | With readahead |
|---|---|---|
| calls to read 2 MiB in order | 16 | 7 |
| time in those calls | 24 to 33 ms | 14 to 27 ms |
| 64 KiB reads | 19.7 to 23.4 MiB/s | 22.0 to 26.6 MiB/s |
| 4 KiB reads | 4.2 to 4.7 MiB/s | 4.2 to 5.1 MiB/s |

One run of the four before was disturbed (5.4 MiB/s) and is left out. The ranges
of the speeds overlap: the calls saved are certain, the speed gained is not.
