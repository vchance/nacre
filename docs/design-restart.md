# Restarting dead services, and reconnecting their clients

Status: **proposed** (2026-12-21). Nothing in this note is built. It covers
the storage path (`block`, `nvme`, `store`, `files`) and the network's stage
N6 (`vnet`, `net`, re-`ATTACH`) together, because they need the same
supervisor, the same kernel facts and the same client rules.

Written against `080d499` (`master`). Claims about the code cite `file:line`
at that commit. Claims about specifications, QEMU or hardware that were not
checked against a document, a run or the source are marked **(unverified)**.
Line counts are estimates.

## 1. Summary

- **The root task is the supervisor, for now.** It already holds every
  authority a restart needs and is the only program that waits on others'
  ends (`user/src/bin/root.rs:1396-1415`). A separate `supervisor` program
  comes later, holding a listed subset (section 3); nothing below depends
  on which program it is.
- **A restart is: end, wait for `ENDED`, `DESTROY` the dead instance's
  budget, `REVOKE` its instance node, then spawn a fresh instance with a
  new instance number.** Today the root task deletes each child's budget
  capability right after the spawn (`root.rs:113`), so it cannot do the
  third step; it must keep it.
- **The supervisor keeps, across a restart:** the endpoint each service
  receives on (with `RECEIVE`, so it never closes: `docs/ipc.md` 4.16), the
  PCI function capability and the BAR's memory capability of each driver,
  the unbadged driver endpoint (the `SHUTDOWN` badge's source), and the
  root grants. Everything else of the dead instance dies with its budget.
- **Drivers become restartable without a function-level reset**, because
  the device object never goes: the supervisor claims the function, as it
  already does for `vnet` (`root.rs:1203`), and keeps the capability
  instead of deleting it (`root.rs:1252`). The DMA space is the driver's
  and dies with it, which turns bus mastering off and unmaps every window
  with the invalidation waited for (`docs/iommu.md` 11.4, teardown table).
  The new driver resets the device (virtio status 0, NVMe `CC.EN` = 0)
  **before** `DMA_ATTACH`. `nvme` and `vnet` already do this in that order
  (`user/src/bin/nvme.rs:221-228`, `user/src/bin/vnet.rs:179-200`);
  `block` does not (`block.rs:172` attaches, `block.rs:180` resets inside
  `bring_up`), and must.
- **Clients learn of a restart by `GONE` on their session, then reopen
  through a grant that survived.** Sessions, handles, sockets and open
  transactions never survive. The libraries surface `Restarted`, carry the
  service's generation, and never retry a mutating request on their own.
- **Two latent bugs make restart unsafe today** and are the first PR:
  `files` starts its session nonce at 0 and its generation at 1 in every
  instance (`files/src/service.rs:254-255`, `323-324`), so after a restart
  a stale session badge can name another client's new session, and
  `SYNC (1, n)` can answer `OK` for a commit the old instance acknowledged
  and lost. `net`'s grant badges (`index << 59 | generation`,
  `docs/design-network.md` 11.x "Grants") have the same shape. The instance
  node (section 6.2) closes both in the kernel; an instance number in
  badges and generations closes them again in the service.
- **`files` does not re-send unflushed writes after a device restart**, as
  `docs/filesystem.md` 17.4 says it would. It reopens the pool in place,
  as F-20 already does on a failed write (`docs/filesystem-service.md` 10):
  the generation goes up, non-durable acknowledgements become `LOST`.
  17.4 should be corrected (decision 4).
- **Restart loops:** exponential backoff from 100 ms to 10 s; give up after
  5 restarts in 10 minutes; giving up closes the endpoint, so every client
  gets `GONE` at once, for good.

## 2. What exists

| Fact | Where | What it means here |
|---|---|---|
| A PCI function is handed out once a boot; it is `SPENT` once its **object** goes | `abi/src/lib.rs` `PCI_CLAIM` doc; `kernel/src/arch/x86_64/iommu.rs:1253-1263` (`pci_released`) | The object, not the capability. An object the supervisor still holds is not spent |
| A device object goes with the budget of the domain that made it | `docs/teardown.md` 9, "Who pays for what" | `block` and `nvme` claim their own function with the device control capability (`block.rs:96`, `nvme.rs:196`; root gives `CONTROL_SLOT`, `root.rs:992`), so their death spends the drive. `vnet`'s function is claimed by root (`root.rs:1203`) |
| Last capability to a DMA space goes: device detached, bus mastering off, context entry cleared, invalidation waited; the device object stays, blocked | `docs/iommu.md` 11.4 teardown table | Driver death quiesces DMA before its memory is reused, if the space is the driver's |
| Memory is not freed until the IOMMU invalidation completes; an unconfirmed one leaks and marks the space broken | `docs/iommu.md` 5, 11.4 | Leaking is safe; the supervisor must check for a broken space before restarting |
| An endpoint closes when its last `RECEIVE` capability goes, and never reopens | `docs/ipc.md` 4.16 | A supervisor that keeps `RECEIVE` keeps the endpoint open: callers queue during the gap instead of failing |
| Deleting a capability gives its children to its parent | `docs/revocation.md` 8, "What changes the tree" | When an instance dies, what it derived (session caps, grant caps) is re-parented, not deleted. Hence the instance node (6.2) |
| `DOMAIN_INFO` says running, ending, ended, and how | `abi/src/lib.rs` `mod domain` | There is no end notification; root polls with doubling sleeps (`root.rs:1396-1415`) |
| A domain fault handler gets a faulting thread's fault | `root.rs:450-491` (`lazy`) | The supervisor can learn of a fault at once by being the handler |
| Unmap notices | `abi/src/lib.rs` `MAP` doc (3.6) | Ring peers already learn of a peer's death this way (`vnet` bit 2, `docs/design-network.md` 4.6) |
| `files`: generation, `LOST`, reopen in place once | `docs/filesystem-service.md` 6, 10; `files/src/service.rs:418-429` | The client-visible restart vocabulary exists; it is per instance today |
| `files` maps any device error but a timeout to `DeviceError::Gone` | `user/src/bin/files.rs:237`, `297` | A driver death fails the pool (F-20), it does not pause it |
| The block driver serves one session; a new `OPEN` replaces it | `user/src/blockserve.rs:126-131` | A restarted `files` reopens cleanly; but every client holds the same `CLIENT_BADGE` (`root.rs:1007`, `1061`, `1084`), so the session is not bound to who opened it |
| NVMe write gate, GPT guard, zero rule | `docs/design-nvme.md` 5.2, 15 (B1, B2, S2, S3) | The guard runs in `run()` on every start (`nvme.rs:268-276`); nothing skips it |
| `vnet` resets the device on the stack's unmap notice and ends | `docs/design-network.md` 4.7, 11.x | N6 is to make it wait for a new `ATTACH` instead |
| Kill tests | `scripts/test-matrix.py:1534-1609` (`run_crash`, `boot_and_kill`), `--kills`, `--seed` | SIGKILL of QEMU: a power cut. Nothing kills one service inside the guest |

## 3. The supervisor

### 3.1 Who

**Recommendation: the root task, in a module of its own (`user/src/supervise.rs`
for the policy, pure and host-tested; the sequencing in `root.rs`).** A
separate program is the right end state but buys nothing until the root task
has other work that should not share a failure with restarts. Moving it out
later means handing over the capabilities in 3.2 and nothing else.

### 3.2 What it holds

| Holds | Why |
|---|---|
| Each restartable service's budget capability, with `DESTROY` | Step 3 of 6.1. Today dropped at `root.rs:113` |
| Each service's endpoint, with `RECEIVE` (it never receives on it) | The endpoint survives; queued callers wait instead of `GONE` |
| One **instance node** per running instance: a capability derived from the endpoint and given to the instance | Revoked after death: kills everything the instance derived (6.2) |
| Root grants (files: badge `FILES_GRANT`; net: badge 1, `ROOT_BADGE`) derived from its own endpoint copy, not the instance's | They survive a restart, so programs reopen through them |
| PCI function capability and BAR memory capability of each driver | The device object survives; re-given to the next instance |
| The unbadged driver endpoint | Source of `SHUTDOWN_BADGE` (`docs/design-nvme.md` 15, S3) |
| `to_vnet` (badge `VNET_BADGE`) | Given to each new `net`; today deleted at `root.rs:1297` |
| Restart counters, instance numbers, the sticky "read-only" flag of the NVMe gate | Policy state (section 7) |

### 3.3 What it must not hold or do

- **No mapping** of any service's memory, session buffer, DMA window or BAR.
  It holds the BAR's memory capability to give it on, and never maps it.
- **No session** with any service, and it never calls `RECEIVE` on a
  service endpoint (it would steal clients' messages).
- **No data capability to a pool beyond what it hands out**: the partition
  range it passes `files` (`root.rs:1051`, `1088`) is read-only, and it
  makes no other.
- **Not the device control capability**, once a separate supervisor exists:
  it claims at boot and then keeps only the claimed functions. Drivers stop
  getting `CONTROL_SLOT` (`root.rs:992`): today any driver could claim any
  function.
- It parses nothing a service writes except status words and its own
  readiness bits. A service is trusted to do its job, not to tell the
  supervisor how to restart it.

## 4. Detecting failure

| Failure | How it is seen | Built? |
|---|---|---|
| A fault | The supervisor is the domain's fault handler; it ends the domain (`end_faulted_program`) and restarts | The mechanism, yes (`root.rs:456`); not for services |
| `EXIT`, panic, last thread ends | `DOMAIN_INFO` polled at 100 ms; later a kernel notice | Polling yes |
| A ring peer of the service dies | The peer's own concern (unmap notice); it reports nothing to the supervisor | Yes |
| A hang (alive, not answering) | Watchdog: `PING` on a supervisor-badged capability, after the service has signalled ready | No |
| A spin | `CONTEXT_NOTIFY` overruns, if the service runs with a budget | Mechanism yes |

**Decisions.**

1. **Crash detection first, hangs later.** Every crash ends the domain, so
   `DOMAIN_INFO` sees it. Poll every 100 ms (the cap the root task already
   uses, `root.rs:961`) for the services under supervision.
2. **A kernel end notice, small and soon:** `DOMAIN_NOTIFY (domain,
   notification, bits)`, as `CONTEXT_NOTIFY` (abi 43): the bits are set when
   the domain reaches `ENDED`. About 120 lines with host tests and the
   fuzzer's call table. It removes the poll and makes "the old instance is
   wholly gone" an event (6.1 step 2 needs `ENDED`, not `ENDING`).
3. **The watchdog is opt-in, per service, with generous limits.** A service
   is probed only after it signalled ready (as `store` signals `partitions`,
   `root.rs:1009`), every 10 s, and declared hung after 3 missed answers. The
   limit must exceed the longest internal wait: NVMe Flush may take 30 s
   (`docs/design-nvme.md` 15, smaller items), a 20 GiB pool open took minutes
   under TCG (`docs/design-nvme.md` 15, S5). `PING` is answered from the
   main loop, never from a helper thread, or it proves nothing.
   `files` with one thread and a 20 ms checkpoint sleep is fine at these
   numbers. Drivers get no watchdog in the first stages: their own command
   timeouts already end them or retire the device.
4. A hung instance is ended with `DOMAIN_END` and handled as a crash.

## 5. Devices across a restart

### 5.1 What survives, what is re-derived

| Thing | Survives? | Owner across the restart |
|---|---|---|
| PCI function object, BAR memory object | **Yes** | Supervisor |
| DMA space, windows, queue memory, PRP lists, bounce buffers | No: driver's budget, destroyed | Re-made by the new driver |
| Message interrupt (`MESSAGE`, call 60), interrupt binding | No | Re-armed by the new driver. A second `MESSAGE` on the same held function works while the first is still held (the `x86-message-msi` line of the test matrix, ABI 5.2); what a re-armed message does after the first is deleted is **(unverified)** |
| Kernel range objects (`RANGE`) made by the driver | No: the driver's budget | Re-derived from the new driver; see 6.4 |
| Queue state (SQ/CQ heads, virtqueue indices, phase bits) | No | Reset with the device |
| Controller state that the gate lets the driver change: number of queues (Set Features, Save clear) | Reset by the controller reset **(unverified for every NVMe controller)** | Re-negotiated |
| NVMe write gate, GPT guard result | Gate: compiled in. Guard: re-run by every instance | 5.3 |
| `files` pool commit state | On the device; nothing in memory | Re-read by the reopen (8) |

### 5.2 DMA safety: the order

The rule is section 5 of `docs/iommu.md`: a frame is not reused until the
invalidation has completed. For a restart that becomes, in order:

1. The old instance's domain ends. Its capabilities go; those with mappings
   go in the steps that free the domain (`core/src/scheduler.rs:3605-3700`).
2. **The supervisor waits for `ENDED`.** No new instance before.
3. **The supervisor `DESTROY`s the old budget**, to completion. The DMA
   space goes: bus mastering off, context entry cleared, IOTLB invalidation
   waited (`docs/iommu.md` 11.4). Its memory goes after, unmapped first.
   If the invalidation does not complete, the space is broken, the frames
   are never returned, and the supervisor must not restart a driver for that
   function this boot (it reads the space's state through `PCI_INFO` /
   `DMA_INFO`; which field says "broken" is to be settled in the PR).
4. The new driver maps the BAR, **resets the device with bus mastering off**,
   checks the reset finished, and only then `DMA_CREATE`, `DMA_ATTACH`,
   `DMA_MAP`.

Why step 4's order matters even though the windows are gone: the new driver
maps fresh memory at the **same IOVAs** (`QUEUE_IOVA` and the like). A device
that still holds the old queue addresses would read and write the new
instance's memory as soon as `DMA_ATTACH` turns bus mastering on. A reset
before the attach makes the device forget them.

- `nvme`: `disable()` (`CC.EN` = 0, wait `CSTS.RDY` = 0) at `nvme.rs:223`,
  before `dma_attach` at `nvme.rs:228`. Correct today.
- `vnet`: `reset_within` at `vnet.rs:183`, before `dma_attach` at
  `vnet.rs:200`. Correct today.
- `block`: `dma_attach` at `block.rs:172`, then `bring_up` at `block.rs:180`,
  which writes status 0 without waiting for it to read back 0
  (`virtio/src/transport.rs:89`). **Must change**: call
  `transport::reset` (which waits, `transport.rs:185-195`) before the
  attach, and retire the device if it does not finish.

**FLR or class reset?** The kernel spends a function because "nothing resets
a device, so what its last holder left in it would reach the next"
(`docs/iommu.md` 12.2). Keeping the object in the supervisor side-steps that
rule without a kernel change, and the next holder is a fresh copy of the same
driver, which resets the device class-wise before attaching. Recommendation:
accept the class reset for restarts of the **same** driver image; keep "once a
boot" for anything else (a different image, or after the supervisor gave
up). A function-level reset in the kernel (100 ms wait) stays the open item
of `docs/iommu.md` 12.7 (2). Whether a virtio reset in QEMU with
`iommu_platform=on` drops cached ring addresses is **(unverified)**; N6 was
already to test it (`docs/design-network.md` 4.7).

### 5.3 The NVMe gate, guard and zero rules across a restart

- **The gate cannot be skipped**: it is compiled in (`docs/design-nvme.md`
  5.2). A restarted writer is the same binary.
- **The guard runs again.** `table_check` is in `run()` (`nvme.rs:268-276`)
  on every start; the restart argument must not select a path around it. A
  test requires the guard's line once per instance (10.2).
- **Withdrawal is sticky for the boot.** If any instance withdrew the gate,
  the supervisor starts later instances with an argument that makes them
  read-only (an argument may lower authority, never raise it). The guard is
  deterministic, so a later instance would withdraw again; the rule is for
  a table that changed between starts, which the guard alone would accept.
- **The zeroing stick is never restarted.** It is a kernel of its own with
  no supervisor (`docs/design-nvme.md` 15, B2). If it crashes, `nvz:
  complete` is never printed and the owner runs it again; it is idempotent.
- **`files` never formats on a restart.** Every restart uses the
  never-format role (`ROLE_DISK_RANGE`, as the second start does,
  `docs/design-files-on-disk.md` 11). A format cut by a crash is left to a
  person, as a format cut twice is today.
- **Shutdown.** The supervisor keeps the unbadged endpoint and sends
  `SHUTDOWN` to whichever instance is current at the end. If it has given
  up on the driver, it starts the driver once more with a "flush and shut
  down" argument and no clients (decision 6), so the drive does not lose
  power with a full volatile cache.

### 5.4 In-flight writes, Flush, and what a client may assume

The block protocol is one `CALL` per request (`blk/src/call.rs:1-6`). A
driver death leaves each caller one of:

| Request state when the driver died | Caller sees | On the device |
|---|---|---|
| Queued, not received | Waits (the supervisor holds `RECEIVE`), then reaches the **new** instance, which has no session for it and answers `NO_SESSION` | Nothing |
| Received, being served | `GONE` (`docs/ipc.md` 4.16) | **Unknown**: not, partly or wholly written |
| `WRITE` answered `OK`, no `FLUSH` since | Nothing | Written to the controller, maybe only in its volatile cache. Whether a controller reset (`CC.EN` = 0) or a virtio reset keeps or drops the cache is **(unverified)**. Assume unknown |
| `FLUSH` answered `OK` | Nothing | Every write completed before the flush was submitted is durable (`blk/src/call.rs` `FLUSH`) |

So the rule for any block client: **after a driver restart, everything not
covered by a completed `FLUSH` is unknown, in either direction.** For `files`
that is already the crash model: copy-on-write puts every unflushed write
either in free blocks or in a root slot whose hash picks it or not
(`docs/filesystem.md` 10.2, statements 1 to 4). The new instance's first
I/O from `files` is a `FLUSH`, so whatever did land is made stable before
the pool is reopened on top of it.

## 6. Clients

### 6.1 The restart sequence

1. Detect (section 4). If the domain is not ending, `DOMAIN_END` it.
2. Wait for `ENDED`.
3. `DESTROY` its budget to completion (bounded steps, `docs/teardown.md` 3).
   Its memory objects go: session buffers clients mapped are unmapped from
   them (their libraries see the buffer go, `user/src/files.rs:13`); per-grant
   endpoints `net` made go, so the copies clients hold answer `GONE`.
4. `REVOKE` the instance node (6.2).
5. Check the device's space is not broken (5.2), for a driver.
6. Wait for the backoff (section 7).
7. Split a fresh budget, give the kept capabilities and a fresh instance
   node, pass `restart | instance` in the argument, start.
8. Wait for its readiness bit; then dependants are told or restarted (6.4).

### 6.2 The instance node, and badges

Deleting a capability re-parents its children (`docs/revocation.md` 8).
When `files` dies, the session capabilities it derived for clients
(`files.rs:572`) move up to the supervisor's endpoint copy and **stay
valid**; they still reach the endpoint, which the next instance receives on.
The same holds for `net`'s grant endpoints if `net` derived them from an
endpoint the supervisor also holds.

So the supervisor gives each instance not its own copy but a child of a
per-instance node:

    supervisor: E (RECEIVE, unbadged)        -- kept for the boot
                ├── root grant (badge G)      -- kept, given to programs
                └── node_n (unbadged)         -- kept, one per instance
                    └── instance n's copy     -- given to instance n
                        └── everything instance n derives

After instance *n* ends, its copy is deleted and its children re-parent to
`node_n`; `REVOKE node_n` deletes all of them. The root grant is a sibling
and survives. This uses only built calls. Cost: one slot in the supervisor
per running instance.

**Defence in depth, in the service:** every badge and generation an
instance mints includes its instance number, passed in the argument:

- `files` session badge: bit 63 ‖ instance (20 bits) ‖ nonce (40) ‖ place
  (3), in place of `SESSION_BADGE | nonce << 3 | slot`
  (`files/src/service.rs:324`).
- `files` generation: `instance << 32 | reopens`, instead of starting at 1
  (`files/src/service.rs:254`). Then `SYNC (g, n)` from before a restart
  answers `LOST`, as F-18 means it to.
- `net` grant generations start at `instance << 40` within the 59 bits
  (`docs/design-network.md` 11.x, "Grants"); a node still retires at
  2^59 − 1.

The instance number is never reused within a boot (a 64-bit counter in
the supervisor); nothing promises anything across boots, where every
capability is new anyway.

### 6.3 What a client sees, and the libraries

| Event | Client sees | Library does |
|---|---|---|
| Call queued during the gap | A pause, up to its deadline | Nothing |
| Call in flight at the death | `GONE` | Marks the session dead; returns `Restarted { outcome: Unknown }` for that request |
| Next call on the old session | `GONE` (the capability was revoked) | Same |
| Reopen through the root grant | A new session; `OPEN`'s answer carries the generation | Compares with the one it had; returns `Restarted` once to the caller, then serves |
| Supervisor gave up | `GONE` on the grant too | `Gone`, for good |

**Decisions.**

5. **No new wire status.** The kernel's `GONE` on a session, followed by a
   successful `OPEN` with a different generation, *is* the restart. The
   libraries (`user/src/files.rs`, `user/src/net.rs`) add
   `Error::Restarted`. A service never answers `RESTARTED` itself, since a
   fresh instance cannot know which sessions it lost.
6. **The library never retries a mutating request.** Its outcome is
   unknown. Reads, `INFO`, `LOOKUP`, `STAT`, `LIST` may be retried once,
   after the reopen; handles must be re-looked-up by path, because handle
   numbers are per session.
7. **Idempotency is the caller's, with tools from the service:** a durable
   `COMMIT` leaves a 16-byte id that names it for good
   (`docs/filesystem-service.md` 6). A client that must know whether a
   request landed makes it durable and asks for the id afterwards; a
   `COMMITTED (id)` query, if not already reachable through the history
   calls **(unverified)**, is a small addition. `CREATE` retried answers
   `EXISTS`, `REMOVE` and `RENAME` `NOT_FOUND`: the caller reads those as
   "perhaps landed". A write at an offset is idempotent by content.
8. **Sockets.** A `net` restart closes every connection. The library
   returns `Restarted` on each handle; the program reconnects. In-flight
   sends are unknown; TCP peers get an RST for the next segment they send
   to the new stack, which knows no such connection (`docs/design-network.md`
   11.x, N6 line, `x86-virtio-net-restart`).

### 6.4 Dependants of a restarted service

| Died | Dependants | First stage | Later |
|---|---|---|---|
| `block` / `nvme` | `store`, `files` | **Cascade**: restart `files` too (its range came from the dead driver, 5.1). Clients see a `files` restart | **Rewire**: the supervisor fetches a new range and gives it to the running `files` on a supervisor-badged `REWIRE`; `files` re-`OPEN`s, `FLUSH`es and reopens in place; its sessions survive with a new generation. This is 17.4's "clients see a pause", minus the re-send |
| `store` | `files` in the first start (`ROLE_DISK_SERVICE`) | Cascade | `store` is a proxy with no state but the GPT; after the first start `files` uses the driver directly (`root.rs:1084-1090`) |
| `files` | Its clients | Restart `files` only | — |
| `vnet` | `net` | Cascade (`net` restarts, re-`ATTACH`es) | — |
| `net` | Its clients | Restart `net`; `vnet` resets and waits for `ATTACH` | — |

The cascade is simple and correct; rewire is an optimisation with a protocol
of its own. Do the cascade first (decision 3).

**The driver session is bound to nobody.** `blockserve` keeps one session and
a new `OPEN` replaces it (`blockserve.rs:126-131`), and every client holds the
same `CLIENT_BADGE`. Two live instances of `files` on one driver would share a
session buffer. The supervisor prevents two live instances (6.1 step 2), but
the driver should also badge per client (`CLIENT_BADGE | instance`, minted by
the supervisor from the unbadged endpoint) and answer `NO_SESSION` to a call
whose badge is not the session's. About 40 lines; part of R3.

### 6.5 Network: N6 and re-`ATTACH`

What N6 needs beyond `docs/design-network.md` 4.7 and 11.x:

- The supervisor keeps `net`'s endpoint (today deleted at `root.rs:1295`,
  "Only the service holds the unbadged endpoint") as `E` of 6.2, and
  `to_vnet` (today deleted at `root.rs:1297`).
- `vnet`, on the unmap notice: reset, unmap windows, **wait for `ATTACH`**
  (today: end). It counts re-`ATTACH`es and retires after 3 in 60 s, as it
  does for resets. An `ATTACH` while one is live is refused.
- The new `net` gets fresh secrets from `entropy::fill` (11.x, "Secrets"),
  so ISNs and ephemeral ports differ from the old instance's. Whether a
  quiet time (RFC 793's MSL after a crash) is needed given RFC 6528 ISNs is
  open question 5.
- DHCP: the new instance asks again; with the same MAC the lease is likely
  the same address **(unverified for slirp; typical for real servers)**.
- The root grant (badge 1) survives; derived grants die with the instance
  node. Programs that held derived grants get them again from whoever gave
  them, which in practice is the supervisor's manifest. A program that
  derived its own sub-grants must derive them again.

## 7. Restart loops

| Rule | Value | Why |
|---|---|---|
| Backoff | 0 for the first restart, then 100 ms doubling to 10 s | A transient fault restarts at once; a loop costs at most one spawn per 10 s |
| Healthy | Ready and up 60 s resets the backoff | |
| Give up | 5 restarts in 10 minutes | |
| On giving up | Delete the endpoint's `RECEIVE` copy (the endpoint closes: every queued and later caller `GONE`), keep the function claimed and never attach it again this boot, print `root: <name> given up after N restarts` | One clear terminal signal for every client |
| Readiness | A start that has not signalled ready within its patience counts as a crash | A service that dies in bring-up loops like any other |
| Cascade | A dependant restarted by a cascade does not count against its own limit | |

**Hostile or buggy services.** A service that crash-loops costs one budget
split, one spawn and its own bring-up per restart, bounded by the backoff;
its budget is fixed, so it cannot grow. **Poison requests:** a client whose
request crashes the service will, if its library retried it, crash it
again. Decision 6 (no automatic retry of mutations) bounds that to the
client's own choice; a client that resends the poison by hand burns the
service's restart budget for everyone. Attribution (which session's request
was in progress at the fault) and per-client quarantine are open question 3.

## 8. The file service

- **Uncommitted data:** open transactions, handles, sessions and dirty mapped
  chunks no checkpoint read are lost (`docs/filesystem.md` 17.4, 12.4.8).
  Mapped pages are unmapped by the budget's `DESTROY` (6.1 step 3);
  accesses then fail with `PAGER_GONE`.
- **Recovery:** the new instance opens the pool as after a power cut: the
  newest complete checkpoint, nothing replayed (`docs/design-files-on-disk.md`
  4). `ATOMIC` commits younger than the checkpoint interval (5 s) may be
  lost, as statement 3 of 10.2 allows; `DURABLE` ones are not. The generation
  is new (6.2), so a client's `SYNC` of an old number answers `LOST`.
- **No re-send.** 17.4 says the file service re-sends writes not covered by a
  completed flush after a block-service restart. It does not: device errors
  become `DeviceError::Gone` (`files.rs:237`) and fail the pool (F-20). Rather
  than build a write log, reopen in place (rewire, 6.4) and accept statement 3
  for a driver crash, which is what a power cut gives. If the owner wants
  no loss of `ATOMIC` commits on a driver restart, that is the re-send
  design, larger and later (decision 4).
- **Double start.** Two live instances on one pool would each write roots.
  Prevented by: the supervisor's order (no instance *n*+1 before *n* is
  `ENDED` and its budget destroyed, 6.1); the instance node, which removes
  *n*'s driver capability; the single-threaded driver, which completes a
  call already delivered before it receives the new `OPEN`; and the
  per-client driver badge (6.4). No on-disk lock: a pool has one machine and
  one supervisor, and a lock on disk would need its own crash recovery.
- **Root grants survive** (`root.rs:1027`, `FILES_GRANT`), as 17.4 says;
  derived and exported grants are gone.

## 9. The kernel's part

Nothing is strictly required. Recommended:

| Change | Lines | Why |
|---|---|---|
| `DOMAIN_NOTIFY` | 120 + 80 tests | Event instead of poll (decision 2) |
| A `DMA_INFO`/`PCI_INFO` bit for "space broken" and "attached", if not already readable | 30 | 5.2 step 5 **(check what is reported first)** |
| Optional: `DMA_ATTACH` refuses a function whose previous space ended unless the caller passes a "reset done" flag | 40 | Documents the order; cannot verify it. Not recommended alone |

## 10. Testing

### 10.1 Host

- `supervise` policy: a pure state machine (`Event::{Ended(how), Fault,
  Ready, Missed, Tick}` → `Action::{End, Destroy, Revoke, Start(argument),
  GiveUp, Wait(ns)}`). Unit tests for backoff, the 60 s healthy reset, the
  give-up count, cascades not counted, sticky read-only for the NVMe gate.
  A property test over random event sequences: never `Start` while the last
  instance is not `Destroy`ed and `Revoke`d; never `Start` after `GiveUp`;
  never raise authority in the argument.
- `files`: badges and generations with an instance number (no two instances
  ever mint the same badge; a generation from instance *n* answers `LOST` in
  *n*+1); the library's `Restarted` path against a fake service that dies.
- `net`: grant generations with an instance base; `vnet`'s re-`ATTACH`
  counting against the fake device (`virtio/tests/net.rs`).
- Fuzz: the `net_proto` target and the files protocol target gain an
  "instance changed" event between messages.

### 10.2 Matrix (`scripts/test-matrix.py`)

**In-guest kills.** `--kills` kills QEMU; a service kill must happen inside.
Add a kernel feature `restart-test`: the root task reads `kill-seed=N` from
the boot options file (`docs/iommu.md` 12.3; parsing a new key is part of
the PR) and ends a named service at moments drawn from the seed (after
*k* durable commits it is told of, as `boot_and_kill` waits for `files:
durable` lines, `test-matrix.py:1583-1609`). New option
`--service-kills N` (default 3), reusing `--seed`.

| Line | Checks |
|---|---|
| `x86-files-restart` | `files` ended N times among commits; each time `root: files restarted (instance k)`; every `DURABLE`-answered commit present; `SYNC` of an old generation answers `LOST`; churn goes on; host `check` clean |
| `x86-files-restart-stale` | A client keeps its old session capability across a restart and calls through it: `GONE`, never another session's answer; a second client's session is untouched |
| `x86-virtio-blk-restart` | `block` ended mid-churn: reset before attach, `files` cascaded, churn goes on, host `check` clean, IOMMU faults counted 0 after the restart |
| `x86-nvme-restart` | `nvme` (write build, laptop layout) ended mid-write: the guard line once per instance, the outside-window digest unchanged (as `x86-nvme-laptop`), `SHUTDOWN` at the end reaches the last instance |
| `x86-virtio-net-restart` | As in `docs/design-network.md` 8 (N6); plus the root grant still works and a derived grant answers `GONE` |
| `x86-vnet-restart` | `vnet` ended; `net` cascaded; a transfer completes |
| `x86-restart-loop` | A service that always faults (`crash`, `user/src/bin/crash.rs`): restarts with growing gaps, gives up after 5, its clients get `GONE`, the machine goes on and prints `all programs done` |

The existing QEMU kills stay as they are; `x86-nvme-laptop` gains one
service kill between its QEMU kills once R5 is in.

## 11. Stages

| PR | What | Lines (code + tests) | Needs |
|---|---|---|---|
| R0 | This note; correct `docs/filesystem.md` 17.4 (no re-send; cascade), `docs/design-network.md` 1 ("a driver that crashes costs the network until the next boot" no longer holds once R6/R7 are in) | doc | — |
| R1 | `files`: instance number in session badge and generation, from the argument; `net`: grant generation base. No behaviour change at instance 0 | 80 + 120 | — |
| R2 | `supervise` policy crate, host-tested | 300 + 350 | — |
| R3 | Root supervises `files`: keeps budget, endpoint, instance node; restart sequence; `files` library `Restarted`; per-client driver badge; `restart-test`, `x86-files-restart`, `-stale` | 450 + 300 | R1, R2 |
| R4 | `DOMAIN_NOTIFY` | 120 + 80 | — (parallel) |
| R5 | Drivers: root claims `block`'s and `nvme`'s function, keeps it; `block` resets before attach; cascade; sticky gate; shutdown-only start; `x86-virtio-blk-restart`, `x86-nvme-restart` | 400 + 250 | R3 |
| R6 | N6: `vnet` re-`ATTACH`, supervisor keeps `net`'s endpoint and `to_vnet`; `x86-virtio-net-restart` | 300 + 400 (N6's own estimate, `docs/design-network.md:835`) | R3 |
| R7 | `vnet` restart; `x86-vnet-restart` | 150 + 100 | R6 |
| R8 | Watchdog `PING` | 200 + 150 | R3 |
| R9 | Rewire: `files` survives a driver restart with its sessions | 350 + 250 | R5 |

R1, R2 and R4 can start now and in parallel. R1 is worth merging alone: it
costs nothing and removes the bug class before any restart exists. The
critical path is R1 → R3 → R5 (storage) or R1 → R3 → R6 (network), about
2 300 lines.

## 12. Decisions for the owner

1. **The root task is the supervisor** until a separate program is needed.
   *Recommended.*
2. **Crash detection first, `DOMAIN_NOTIFY` soon, watchdog opt-in later.**
   *Recommended.*
3. **Cascade first, rewire later.** *Recommended.*
4. **Correct 17.4: no re-send; a driver restart loses non-durable commits as
   a power cut does.** *Recommended.* The alternative keeps unflushed writes
   in `files` and re-sends them.
5. **Same-image restarts of a driver keep the claimed function and rely on a
   class reset**, not FLR; "once a boot" holds for anything else.
   *Recommended.*
6. **On giving up on `nvme`, one shutdown-only start.** *Recommended.*
7. **No new wire status; `Restarted` is a library error.** *Recommended.*

## 13. Open questions

1. Is a class reset enough on real NVMe, or must the laptop's driver get a
   function-level reset first? Whether a controller reset keeps or drops the
   volatile write cache is **(unverified)**; the design assumes "unknown".
2. Should `files` keep sessions across its **own** restart (a session table
   the supervisor holds)? This note says no: everything of a session is
   in-memory state of the instance.
3. Poison requests: should the supervisor learn which session's request was
   being served at a fault, and refuse that client for a time?
4. Restart limits per service, or one policy for all? (`files` on a 20 GiB
   pool takes far longer to come up than `vnet`.)
5. TCP quiet time after a `net` restart (RFC 793, one MSL) given RFC 6528
   ISNs with a fresh key: needed, and how long?
6. Should a program learn *why* a service restarted (fault, hang, cascade)?
   This note gives it only the fact and the generation.
7. Where the restart count and "given up" are reported: the console only,
   or `docs/metrics.md` counters?

## 14. What is unverified

- That a held PCI function, once its DMA space has gone, can be attached to
  a new space and armed with a new message interrupt by another domain. Read
  from `docs/iommu.md` 11.4 ("the device object stays, blocked") and the
  `DMA_ATTACH` doc, not run.
- That `DESTROY` of a budget holding a DMA space but not its device turns bus
  mastering off before or after unmapping windows; either is safe under
  `docs/iommu.md` 5, but the order is not read from the code here.
- That QEMU's virtio-blk and virtio-net drop cached ring addresses on a
  status-0 reset with `iommu_platform=on`, and finish in-flight requests
  before the reset completes.
- What an NVMe controller does with in-flight writes and its volatile cache
  on `CC.EN` = 0.
- Whether a lookup of a commit by its id is reachable from a client today.
- Every line count.
