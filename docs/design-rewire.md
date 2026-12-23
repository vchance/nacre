# Rewire: dependants that survive a restart of what they depend on (stage R9)

Status: **proposed** (2026-12-22). W0 and W1 are built (`docs/restart-w1.md`);
W2 and W3 are built (`docs/restart-w2.md`, which says where it differs); W4 is not.
The rest of this note is as it was written. It is stage
R9 of `docs/design-restart.md` (section 11), and replaces, for chosen edges,
that note's rule "a dependant restarts with what it depends on, and every
session of the old instance dies" (`design-restart.md` 6.4, decision 3).

Written against `master` at `6f18a69`, and against two branches in review:
`origin/restart-r5` at `83d64b8` (written **r5:** below; `docs/restart-r5.md`)
and `origin/network-n6` at `ec2b45d` (written **n6:**; `docs/restart-n6.md`).
Claims about code cite `file:line` at those commits. Claims not checked
against code, a run or a document are marked **(unverified)**. Line counts
are estimates.

## 1. Summary

- **Rewire two edges, in this order:** `net` survives a `vnet` restart
  (W1), then `files` survives a storage driver restart (W2, W3). The
  dependant keeps its process, client sessions and in-memory state; only
  its link to the restarted service is rebuilt.
- **Do not rewire** clients across a restart of `files` or `net`
  themselves, nor anything through `store`: that state *is* the dead
  instance's memory (section 3).
- **`net` re-`ATTACH`es on its own.** Its link to `vnet` hangs from root's
  kept endpoint (n6:`user/src/bin/root/netsup.rs:118-127`, `197`), its ring
  and pools are its own memory; TCP sockets, ARP and the lease stay valid
  (same MAC, same address). The gap is packet loss.
- **`files` is pushed a new range** by a supervisor-badged `REWIRE` (the
  old range died with the driver's budget), re-`OPEN`s, `FLUSH`es first and
  reopens the pool in place (F-20's `recover`,
  `files/src/service.rs:445-468`): generation +1, open transactions
  aborted, sessions, handles and grants kept. Clients' calls are parked: a
  pause, not a loss. The request in flight is answered once, by `files`,
  from the reopened head (5.2).
- **Every failure falls back to the R5/N6 cascade**, the correctness floor.
- **Prerequisite (W0):** the block driver answers `RANGE` to any badge
  (r5:`user/src/blockserve.rs:148-152`), so `files` can mint itself a range
  of any extent the driver's roots allow. Restrict it to the supervisor.

## 2. What exists

| Fact | Where | Consequence for rewire |
|---|---|---|
| Root keeps each driver endpoint with `RECEIVE`: callers queue through a restart | `design-restart.md` 3.2; r5:`docs/restart-r5.md:27-28` | `files`' driver capability and `net`'s `vnet` link stay valid across a driver restart |
| `files`' driver capability hangs from a per-`files`-instance node, badge `client_badge(instance)` | r5:`blk/src/call.rs:56-66`; r5:`docs/restart-r5.md:43-48` | Not revoked by a driver restart; the badge is stable, so the new driver's session check works unchanged |
| The driver binds its one session to the opening badge; `OPEN` of another badge is `FULL`; `RELEASE` only on `SHUTDOWN_BADGE` | r5:`blk/src/call.rs:73-100`; r5:`user/src/blockserve.rs:132-165` | A fresh driver has no session: `files`' re-`OPEN` is allowed, nobody else's is |
| `files` reaches the disk through `RANGE`, a kernel range made by the driver | r5:`user/src/bin/files.rs:207-226`, `272-283` | Dies with the driver's budget (r5:`docs/restart-r5.md:25-27`); must be re-given |
| A driver accepts only ranges whose origin is one of its own roots | r5:`user/src/blockserve.rs:298-305` (`presented`) | A range from the old instance is refused even if it lived: defence in depth |
| Any badge may ask the driver for a `RANGE` | r5:`user/src/blockserve.rs:148-152`, `321-330` | A client widens its own authority; fix first (W0) |
| R5 cascade: driver dies → `files` ended, driver reaped, `DMA_INFO` checked, driver restarted, `INFO` feeds the read-only latch, fresh range, `files` restarted | r5:`user/src/bin/root/supervise_storage.rs:521-627` | Rewire replaces two lines of this (end `files`; start `files`) and keeps the rest |
| `files`' pool reopen in place: generation +1, transactions and maps cleared, handles kept; a second failure before a checkpoint opens read-only (`unproven`) | `files/src/service.rs:438-468` | The rewire's reopen; `unproven` must not be set by a driver death (decision 6) |
| Session badge: bit 63, instance (20 bits) above bit 43, nonce (40), slot (3); generation `instance << 32 \| reopens` | `files/src/proto.rs:35-50`; `files/src/service.rs:270-276`, `340-345` | Rewire keeps the instance and bumps the reopen half |
| `SYNC (g, n)`: `LOST` if `g` is not the current generation | `files/src/service.rs:817-834`; `files/src/proto.rs:113-117` | After a rewire every old-generation `SYNC` is `LOST`, even for a commit that landed (5.3) |
| `COMMIT DURABLE` returns the commit's 16-byte id | `files/src/service.rs:718-733` | The durable name of a commit |
| `COMMITS` lists (sequence, wall time, id) of the newest `BUFFER / 32` commits, only on the root folder with `ADMIN` | `files/src/service.rs:792-815`; `files/src/proto.rs:110-112` | Answers 5.4: no general lookup by id today |
| The library never retries; `reopen` sets `restarted` when the generation differs | `user/src/files.rs:358-376` | Rewire must also report a generation change on a *kept* session |
| `net` attaches by `ATTACH` (ring, two pools, a signal) over `VNET`, answer carries MAC and a bell | n6:`user/src/bin/net.rs:281-304` | The same call is the re-attach |
| `vnet` runs one `cycle` per `ATTACH`, zeroes its queues, unmaps the pools at the end; at most 8 `ATTACH`es in 60 s | n6:`user/src/bin/vnet.rs:221-236`, `274-283`, `453-457`; n6:`docs/restart-n6.md:27-32` | A new `vnet` already accepts a stack that was running before |
| N6 cascade: on `vnet`'s end, `net` is ended first "so that nothing of it is mapped to the device's memory when the driver's budget goes" | n6:`user/src/bin/root/netsup.rs:301-316` | Rewire destroys a DMA space that maps a *live* domain's memory (6.3) |

## 3. Which edges (question 1)

| Edge | Benefit | Cost | Correctness risk | Verdict |
|---|---|---|---|---|
| `net` ← `vnet` | High: TCP connections, sockets, grants, lease and ARP survive a NIC driver crash. Today every client loses every connection (n6:`docs/restart-n6.md:43-50`) | Low: `net` repeats a call it already makes; root stops ending `net` | Low: the network is lossy by contract; nothing durable | **Rewire (W1)** |
| `files` ← `block`/`nvme` | Medium: sessions, handles, derived grants and mappings' handles survive; clients need no reopen or re-lookup by path | Medium: a supervisor message, a parked-call state, a new range, reopen in place | Medium: storage. Bounded by reusing F-20's reopen and R5's flush-first, both already in use | **Rewire (W2)**, after W1 |
| `store` ← driver, `files` ← `store` | None after the first start: `store` has ended before the supervised phase (r5:`docs/restart-r5.md:116-119`) | A cut format, a proxy with no state | — | **Do not** |
| clients ← `files` (its own restart) | Sessions would survive a `files` crash | A session table outside the instance (the supervisor's, or on disk), handles re-validated against a reopened pool, transactions lost anyway | High: a crash of `files` may be a bug in exactly that state | **Do not** (keeps `design-restart.md` open question 2 at "no") |
| clients ← `net` (its own restart) | Sockets would survive a `net` crash | Checkpointing TCP state (sequence numbers, windows, buffers) per segment | High: a resumed socket with a stale sequence space corrupts the stream | **Do not** |

A rewire is worth it when the dependant's state is valid without the dead
instance: TCP state refers to the peer, pool state to the disk. Clients of
a dead `files` or `net` hold state that *was* the dead instance's memory.

## 4. Mechanism (question 2)

### 4.1 `net` ← `vnet`

1. **Noticing.** `net` learns of `vnet`'s death when a signal to the bell
   `vnet` gave it answers `GONE` (`docs/ipc.md` 4.16; the bell is
   n6:`user/src/bin/net.rs:300`, used through `Wake::signal`, `125-127`).
   An idle `net` signals nothing, so root also sends a supervisor-badged
   `REATTACH` on `net`'s endpoint once the new `vnet` has taken `CONFIG`.
   Either cue starts the same idempotent step; a `REATTACH` while the
   current bell still answers is ignored.
2. **Detached state.** `net` stops posting to the ring and treats every
   pool buffer the device owned as the device's until the new `ATTACH` is
   answered (6.3). Its stack keeps running: TCP timers fire, sends queue or
   are dropped as on a lost link (`Stack::link(false)`,
   n6:`net/src/stack.rs:571`). Client calls are served as usual.
3. **Re-attach.** `net` re-initialises its ring (`ring::init`,
   n6:`user/src/bin/net.rs:279`), derives fresh capabilities to the ring and
   pools, and calls `ATTACH` on `VNET` as at start
   (n6:`user/src/bin/net.rs:281-299`). The call queues on the endpoint root
   keeps and is received by the new instance's first `cycle`, which exists
   only after root destroyed the old budget.
4. **Checks on the answer.** The MAC must equal the one the stack runs on;
   a different MAC (another function) ends `net` with an error, and root
   falls back to the cascade. The link bit is fed to `Stack::link`.
5. **Supervisor.** On `VNET_ENDED`: do **not** end `net`; reap `vnet`
   (`DESTROY`, function check), restart it, `CONFIG`, then `REATTACH` to
   `net` with a deadline. `net` answers after its new `ATTACH` is answered.
   No answer, or an error: the N6 cascade.

Nothing new is handed to `net`: its link node (n6:`netsup.rs:120`) and its
memory are kept. The supervisor's only new state is the badge it derives
for `REATTACH` (one slot).

### 4.2 `files` ← `block` / `nvme`

1. **Noticing.** A device call answers an error (`GONE` for the call in
   flight; a refused range or `INVALID` from a new driver with no session
   for a queued one; `TIMEOUT`). Today each becomes `DeviceError::Gone` or
   `Timeout` (r5:`user/src/bin/files.rs:253-260`) and fails the pool.
   With rewire, `files` enters **Detached** instead: no device I/O, no
   checkpoint, no retention pass; the interrupted request is kept (5.2).
2. **Supervisor.** As R5 (r5:`supervise_storage.rs:521-627`), except: do
   not end `files` and do not revoke its driver node; after the new driver
   serves, `INFO` feeds the latch, a fresh range is made (`fresh_range`,
   r5:`supervise_storage.rs:287-300`), then root calls `REWIRE` on `files`'
   endpoint with a badge only root can derive (root holds the unbadged
   endpoint, `design-restart.md` 6.2), carrying a copy of the range and the
   read-only flag. `files` answers `OK` when the pool is open again.
3. **`files` on `REWIRE`.** Accepted only on the supervisor badge, and in
   Detached or Attached (a rewire may come before `files` noticed: it then
   detaches first). In order:
   - Check the range: `range_info` must give the same block count as the
     pool's (r5:`files.rs:208-210`) and no write right if the flag says
     read-only. Otherwise answer `INVALID` (root cascades).
   - Delete the dead range, put the new one in `RANGE`, re-`OPEN` with its
     own buffer (r5:`files.rs:235-240`); recompute `read_only` from `INFO`
     and the range (r5:`files.rs:215`, `249`).
   - `FLUSH` first (unless read-only), as a restarted instance does.
   - Reopen the pool in place (the `recover` body), read-only if the device
     now is. The pool's root record is read and its hash checked by the
     open, as after a power cut.
   - Resolve the interrupted request (5.2), then serve the parked calls in
     arrival order, then answer `REWIRE`.
4. **Supervisor's fallback.** `REWIRE` refused, failed or past its deadline:
   end `files`, reap it as R5 does, start the next instance (uncounted).

### 4.3 What `files` does with clients while Detached

`files` has one endpoint and receives in order, so it cannot wait for the
supervisor's message alone. Three choices:

| Choice | Client sees | Cost |
|---|---|---|
| **Park** (recommended): keep the call's reply object, create a new one to receive with (`docs/ipc.md` 4.5); at most one parked call per session (a session's client is blocked in its call) plus `OPEN`s, answered `FULL` while Detached | A pause, up to its own deadline | ~60 lines. That one thread may hold `SESSIONS` + 1 reply objects bound at once is **(unverified)** |
| New status `AWAY` ("not executed"), library sleeps and retries | A pause, more calls | Breaks `design-restart.md` decision 7 (no new wire status) |
| Second endpoint for the supervisor | A pause | A second receive point with no way to wait on both (`BIND` is designed, `docs/ipc.md` 4.7, not in the ABI) |

A parked call whose client times out is answered into `REPLY_LOST`; the
client already reads a timeout as "outcome unknown".

### 4.4 Protocol additions

| Message | Who → whom | Words | Answer |
|---|---|---|---|
| `REWIRE` (files op 33) | root (supervisor badge) → `files` | `[read_only, 0, 0, 0]`, one capability: the range | `OK`, `INVALID` (range wrong), `FAILED` (pool did not open) |
| `REATTACH` (net control op) | root (supervisor badge) → `net` | none | `OK` after the new `ATTACH` was answered; `INVALID` (MAC changed) |
| `RANGE` (existing, block op 8) | root (`SHUTDOWN_BADGE`) and `store` (the range-only `RANGE_BADGE`, which may call nothing else), after W0 | as now | `NOT_PERMITTED` (8) to any other badge |
| `ATTACH`, `OPEN`, `FLUSH` (existing) | dependant → new driver | as now | as now |

No new kernel call. `RELEASE` is not needed on a rewire: the new driver
holds no session of anyone.

## 5. In-flight requests (question 3)

### 5.1 Between a dependant and the restarted driver

| Request | Idempotent? | Rule |
|---|---|---|
| Block `READ` | Yes (data is hash-checked by the pool) | Not retried at this level: the reopen re-reads what it needs; a client's read is re-run (5.2) |
| Block `WRITE` | Yes at an address with the same data, but the data belongs to an in-memory state the reopen discards | Never retried. Copy-on-write puts it in free blocks or in a root slot the open picks or not (`docs/filesystem.md` 10.2) |
| Block `FLUSH` | Yes | Always the first request after re-`OPEN` |
| `vnet` TX frame | No (a frame may have left) | Never retried by `net`; TCP retransmits, UDP is lossy |
| `vnet` RX buffer | — | Reposted after re-`ATTACH`; contents of an uncompleted buffer are never read |

### 5.2 A client request `files` was serving when the driver died

`files` is the only party that can know the outcome, because after the
reopen it sees the pool. It answers once, after the reopen:

| Request | Answer |
|---|---|
| Read-only (`READ`, `LOOKUP`, `STAT`, `LIST`, `VERSIONS`, `OPEN_AT`, `COMMITS`, …) | Run again once on the reopened pool. A second device loss during that run answers `FAILED` (poison guard, section 7) |
| `COMMIT` (either durability) | `files` noted the sequence it was about to write. If the reopened head is that sequence and its id is the one `files` made, `OK` with the id (durable) or sequence (atomic) and the new generation; otherwise `ABORTED`: the transaction is gone with the reopen, so it did not land and never will |
| `SYNC` | `LOST` if the generation is no longer current (5.3), else run again |
| Other mutating calls | **(unverified)** whether any mutates the pool outside a transaction's commit; if one does, it follows the `COMMIT` rule; if not, it touched only in-memory state and the reopen aborted it: `ABORTED` |
| `RETAIN` | Run again (a retention pass is a commit of its own) **(unverified)** |

**Exactly-once rules.** (a) A request is executed at most once by the
pool: `files` never replays a mutation; it only reports whether the one
attempt landed. (b) The library never retries a mutation
(`design-restart.md` decision 6, unchanged). (c) A parked call has not
started, so it runs normally after the reopen. (d) `ABORTED` and `LOST`
mean "not landed"/"maybe not landed" exactly as today.

### 5.3 What a rewire loses, and the generation

The reopen loses what a power cut loses: atomic commits not yet in a
checkpoint, open transactions, private map data not written back. The
generation's reopen half rises (`files/src/service.rs:455`), so `SYNC` of
an old-generation commit answers `LOST`, even for a commit that landed.
That is safe and conservative.

**Option W4 (later):** `files` keeps, across the rewire, the (sequence,
id) of commits it acknowledged in the previous generation and not yet
checkpointed (at most one checkpoint's worth). `SYNC (old g, n)` then
answers `OK` if the reopened pool holds `n` with that id, `LOST` if not.
About 80 + 120 lines.

### 5.4 "Can a client look up a commit by its id today?"

**No, not in general.** `COMMIT DURABLE` returns the id
(`files/src/service.rs:718-733`), but the only way back from an id is
`COMMITS`, which needs the root folder with `ADMIN` and lists only the
newest `BUFFER / 32` = 2 048 commits (`files/src/service.rs:792-815`;
`BUFFER` is 64 KiB, `files/src/proto.rs:14`). Closes
`design-restart.md` 14, item 5.

**Recommendation (W4):** `COMMITTED`: 16-byte id in the buffer → (sequence,
generation) or `NOT_FOUND`, or `DROPPED` if retention removed it. Allowed
on any session: an id names one commit and is only known to whoever was
told it. That ids are unguessable (they come from the commit's hash) is
**(unverified)**; if they are not, restrict it to handles with `HISTORY`.
About 60 + 80 lines. Not needed by rewire, which answers in-flight commits
itself (5.2); it serves clients that lost their *own* answer to a
`files` restart.

## 6. Identity, generations and stale capabilities (question 4)

### 6.1 Who allocates what

| Identity | Allocated by | Across a rewire |
|---|---|---|
| `files` instance number (R1 width 20 bits) | Root (`nacre_supervise`) | Unchanged: the process is the same |
| `files` session badge (instance ‖ nonce ‖ slot) | `files` | Unchanged; sessions and their badges stay valid |
| `files` generation (`instance << 32 \| reopens`) | `files` | Reopen half +1. 2^32 − 1 reopens per instance, then `FAILED` (`service.rs:450-454`) |
| Driver session owner (`client_badge(files instance)`) | Root, as the badge of `files`' driver node | Unchanged; the new driver binds the re-`OPEN` to it |
| Driver instance number | Root | New; never seen by `files` |
| Range capability | The driver that made it | New; the old one is dead and also refused by origin (r5:`blockserve.rs:298-305`) |
| `net` instance, grant generations (`instance << 40`) | Root, `net` | Unchanged |
| `vnet` bell, `vnet`'s copies of `net`'s memory | `vnet` | New; old bell answers `GONE` |

### 6.2 How stale capabilities stay dead

The dead driver's range, bell and copies of the dependant's memory went
with its budget. The dependant's own capabilities (`files`' `DISK`, `net`'s
`VNET`) are meant to stay: they name the endpoint, not an instance, and the
new instance holds no session or attachment until the dependant makes one.

### 6.3 Clients' view of the generation

Answers carry the generation in word 3 for most calls
(`files/src/service.rs:515`, `557-563`), not all (`ABORT`, `RELEASE` answer
zeros, `service.rs:735-750`). The library records the generation at `OPEN`
(`user/src/files.rs:185-186`); W2 adds: a word-3 generation on a kept
session that differs sets `Session::reopened` (not `restarted`: the
session is intact), and the next `SYNC` of an older commit answers `LOST`
as it does now. About 40 lines.

## 7. Security and DMA (question 5)

### 7.1 Authority

1. **No dependant gains authority.** `files` gets one range from root, of
   the same extent, with write only if the previous one had it and the
   read-only latch is clear (r5:`supervise_storage.rs:572-592`); it checks
   the block count itself (4.2). `net` gets nothing new.
2. **W0 first.** Today `files` could call `RANGE` itself and get any
   extent the driver's roots allow, writable within the write window
   (r5:`blockserve.rs:148-152`, `321-330`). Answer `NOT_PERMITTED` unless the
   badge is the supervisor's. About 15 + 30 lines.
3. **The NVMe rules are per driver instance, untouched by rewire.** The
   GPT guard, serial pin, window and gate run in every instance
   (r5:`docs/restart-r5.md:55-64`); the sticky read-only latch lowers the
   new range. A rewire that crosses into read-only makes `files` reopen
   read-only (its `read_only` is recomputed, 4.2), never the reverse:
   a writable range after a read-only one is refused by `files` and by
   root's latch.
4. **`REWIRE` and `REATTACH` only on a badge root alone can derive.** Badges
   are set once (r5:`blk/src/call.rs:54-55`), clients hold session or
   grant badges, and the services check the exact value. A client that
   sends `REWIRE` on its session is answered `NO_SESSION`/`UNSUPPORTED`.
5. **A hostile or broken restarted driver** gains nothing: same image
   (`design-restart.md` decision 5), only what root gives every instance;
   its data is checked by the pool's hashes, and a reopen that finds no
   valid root record answers `FAILED` to `REWIRE` (root cascades).
6. **`files` never formats on a rewire**, as on a restart.

### 7.2 DMA

- **Order.** No new driver before the old budget is destroyed and the
  function reported detached with 0 windows (R5's check,
  r5:`supervise_storage.rs:135-160`); the new driver resets the device
  before `DMA_ATTACH`. Unchanged.
- **A lender stays alive.** Today the dependant is ended before the
  driver's space goes (n6:`netsup.rs:305-309`). With rewire, `DESTROY`
  removes windows onto memory of a *live* `files` or `net`. By
  r5:`docs/restart-r5.md:87-92` each window is unmapped and the IOTLB
  waited before the detach, whoever owns the pages; that this holds for
  another domain's pages is **(unverified)** and must be shown by a run
  (IOMMU faults 0, the dependant's next transfer correct).
- **Between the death and the `DESTROY`**, the device may still write into
  buffers it owned: `files`' session buffer, `net`'s RX buffers posted to
  the device. Rule: a dependant reads nothing the device owned and writes
  nothing to it until its re-`OPEN` / re-`ATTACH` is answered, which
  cannot happen before the `DESTROY`. `files` already never trusts the
  buffer of a failed call.

## 8. Crash loops, backoff, supervisor state (question 6)

- **The driver's policy is unchanged** (backoff, 5 in 10 minutes, give-up,
  shutdown-only start for NVMe). Rewire changes the dependant's action:
  `nacre_supervise` gains `Action::Rewire { dependant }` in place of the
  cascade's `Restart` for edges marked rewirable, with the cascade as the
  fallback. Neither counts against the dependant's own limit.
- **On the driver's give-up:** end the Detached dependant; close its
  endpoint as R5 and N6 do.
- **A driver crash loop** costs `files` one reopen per rewire: generation
  +1, transactions aborted. Bound by the driver's limit. `recover` must not
  set `unproven` for a device loss (decision 6): today a second failure
  before a checkpoint opens read-only (`service.rs:445-468`), which would
  make two quick driver deaths a read-only pool for the rest of the boot.
- **Poison requests.** A request that crashes the driver and is re-run
  after the rewire would crash it again. 5.2 runs a read again **once**; a
  second loss answers that client `FAILED` and the next request goes on.
  For `net`, `vnet`'s 8-in-60-s `ATTACH` limit and the policy's give-up
  bound a frame that kills `vnet`; attribution stays
  `design-restart.md` open question 3.
- **Supervisor state.** One slot per rewirable dependant (the badged
  `REWIRE`/`REATTACH` capability); root already keeps a range copy
  (r5:`supervise_storage.rs:580-582`) and has 32 slots
  (r5:`docs/restart-r5.md:129`). Root blocks on `REWIRE` up to `DISK_WAIT`
  plus the pool's open time; proposed 60 s, then the cascade. That nothing
  else root supervises must not wait that long is **(unverified)**.

## 9. Testing (question 7)

### 9.1 Host

- **A pure `Attachment` state machine** in `files` (`files/src/attach.rs`):
  states `Attached`, `Detached { interrupted, parked }`, `Reopening`,
  `Failed`; events `DeviceLost`, `Rewire(range ok, read_only)`, `ReopenOk`,
  `ReopenFail`, `Call(op)`, `Deadline`. Proptest over random sequences: no
  device I/O while Detached; the first I/O after `Rewire` is `FLUSH`; every
  parked call answered exactly once, in order; an interrupted mutation
  answered `OK` only if the head shows it; writable never follows
  read-only; the generation rises by one per reopen, instance bits fixed.
- **`nacre_supervise`:** `Rewire` only after `Destroy` and a clean function;
  never alongside a live old instance; fallback to `Restart` on a refusal;
  rewires not counted; give-up of the driver ends the dependant.
- **`nacre-blk`:** `RANGE` refused to non-supervisor badges (W0).
- **`net`:** the TCP stack across a link gap with every in-flight frame
  dropped and a fresh ring (`net/tests/tcp_link.rs` style): connection
  survives, no RST, data intact; ARP and the lease kept.
- **Fuzz:** the files protocol target gains `DeviceLost`/`Rewire` events
  between messages; `vnet_used`/`net_frame` gain "ring re-initialised".

### 9.2 Matrix (`scripts/test-matrix.py`)

| Line | Checks |
|---|---|
| `x86-vnet-rewire` | `kill-target=vnet rewire=on`: one TCP echo connection kept open across N kills, its bytes intact; no DISCOVER after the first lease; no RST from us; `root: net rewired (vnet instance k)` per kill; `net`'s instance stays 1 |
| `x86-virtio-blk-rewire` | `kill-target=driver rewire=on`: one client session kept across N kills (never `session_lost`), handles still valid, `files: reattached (driver instance k, generation g)`, one flush line per kill, every durable commit present, interrupted commits answered `OK` only if present, host `check` clean, 0 IOMMU faults |
| `x86-virtio-blk-rewire-fallback` | `rewire=refuse` (test option: `files` refuses): R5's cascade lines appear instead |
| `x86-nvme-rewire` | As virtio, plus the guard line once per driver instance, outside-window digest unchanged, one `SHUTDOWN` at the end |
| `x86-nvme-rewire-readonly` | Needs a table that changes between driver starts (R5 could not exercise its latch either, r5:`docs/restart-r5.md:62-64`); host-test only until a harness exists |

The kill harness gains a `rewire=on|off|refuse` key in the options file
(`nacre_supervise::kills::parse_options`); the restart-role client gains a
"keep the session" mode. Existing `-restart` lines keep running with
`rewire=off`, so the cascade stays tested.

## 10. Stages (question 8)

| PR | What | Lines (code + tests) | Needs |
|---|---|---|---|
| W0 | `RANGE` only on the supervisor badge; `Action::Rewire` and fallback in `nacre_supervise` | 60 + 120 | R5 merged |
| W1 | `net` re-`ATTACH` (detached state, `REATTACH`, MAC check); root: no cascade on `vnet`'s end, fallback; `x86-vnet-rewire` | 200 + 250 | N6 merged, W0's policy part |
| W2 | `files`: `Attachment` machine, parking, `REWIRE`, reopen without `unproven`, interrupted-request answers; root: rewire then fallback; library `reopened`; virtio lines | 380 + 450 | R5, W0 |
| W3 | NVMe: `x86-nvme-rewire`; read-only transition host tests | 40 + 150 | W2 |
| W4 (optional) | `COMMITTED (id)`; old-generation `SYNC` answers from a kept table | 140 + 200 | W2 |

Total W0–W3 about 680 + 970, against `design-restart.md`'s 350 + 250 for
R9: the estimate there had no parking, no in-flight resolution, no
network edge and no model test.

**First:** W0 (small, closes a real gap regardless of rewire) and W1
(cheapest edge, largest user-visible gain, no storage risk). W2 only after
W1 has shown that a DMA space can go under a live lender (7.2).

**Explicitly not:** sessions across a `files` or `net` restart; the
`store` hop; the first (formatting) start; re-sending unflushed writes
(`design-restart.md` decision 4 stands); library retries of mutations;
rewire to a different driver image, to another function, or after the
supervisor gave up; keeping open transactions across a reopen.

## 11. Decisions for the owner (question 9)

1. **Rewire `net` ← `vnet` and `files` ← driver; nothing else.**
   *Recommended.*
2. **`net` re-attaches by itself, with a supervisor hint; `files` is pushed
   a range by `REWIRE`.** *Recommended.* (Alternative for `files`: a pull
   call to root, which would make root receive from a service, against
   `design-restart.md` 3.3.)
3. **`files` parks clients' calls while Detached** rather than a new
   `AWAY` status. *Recommended*, if the reply-object check (open question 1)
   passes; otherwise `AWAY`, which revisits decision 7 of
   `design-restart.md`.
4. **Any rewire failure falls back to the cascade.** *Recommended.*
5. **Open transactions are aborted by a rewire**, as by F-20's reopen.
   *Recommended.* Keeping them when the head did not move is possible later.
6. **A device loss does not mark the pool `unproven`.** *Recommended.*
7. **W0: `RANGE` only for the supervisor.** *Recommended, independently of
   rewire.*
8. **`files` resolves the request it was serving from the reopened head.**
   *Recommended.*
9. **`COMMITTED (id)` and the old-generation `SYNC` table (W4): later,
   optional.**

## 12. Open questions

1. Can one thread hold `SESSIONS` + 1 reply objects bound to callers at
   once, and answer them later (`docs/ipc.md` 4.5 says a reply can be kept
   or moved; the count is not stated)? **(unverified)**
2. Does `DESTROY` of a driver budget whose DMA space maps a live domain's
   memory leave that memory intact and mapped in its owner? **(unverified)**
3. Does any `files` call mutate the pool outside a transaction's commit
   (5.2)? **(unverified)**
4. Are commit ids unguessable (5.4)? **(unverified)**
5. How long a gap does TCP survive in practice: root's backoff reaches 10 s
   and `vnet`'s bring-up adds to it; peers' user timeouts vary
   **(unverified)**. Should `REATTACH` carry a "gap" to let `net` probe
   connections at once?
6. Should a rewired `files` client be told *why* the generation rose
   (rewire vs. a pool failure)? This note says no, as
   `design-restart.md` open question 6.
7. A limit on rewires per dependant instance (say 5 in 10 minutes, then the
   cascade), or only the driver's limit? This note: the driver's only.
8. What a real NVMe controller does with its volatile cache on `CC.EN` = 0
   is still `design-restart.md` open question 1; rewire assumes "unknown"
   and flushes first, as R5 does.
9. Read from code, not run **(unverified)**: an `ATTACH` queued during the
   gap reaches the new `vnet`'s first `cycle` (n6:`user/src/bin/vnet.rs:73-74`);
   a `files` call queued during the gap is refused by the new driver (dead
   range, no session; r5:`blockserve.rs:132-195`); an idle `net` notices
   nothing without `REATTACH`. All line counts are estimates.
