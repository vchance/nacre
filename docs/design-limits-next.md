# Fixed limits: what is left, and the next stage

Status: design, 2026-12-19, against the working tree of `virtio-local`
(demand paging uncommitted). Builds on `docs/limits.md`, which stays the plan;
this note does not rewrite it. It checks that plan against the code, adds what
the region work (`docs/pager.md`) brought that the plan did not foresee, and
specifies the next stage. Nothing here has been measured. Fault-path locking is
being designed separately (`docs/design-fault-locking.md`); where this note
depends on it, it says so and does not choose locks.

The capability table and the boot image list: `docs/design-cap-table.md`.

Built 2026-12-19: 3.1, 3.2, 3.4 and section 5's region index. 3.3 waits for
the fault-locking design (owner). Where the code differs from the text below:
the rings' heads and links are tables in `Global`, by endpoint slot and by
place, not fields of the object and of what holds the capability; there is a
ring for handlers and one for pagers; an attachment's list is headed in
`Object::Region`; the count of `CONTROL` capabilities is in the object's
entry with the other; and pager places are one pool of 1 024, of which one
domain may hold 128 (`abi::region::MAX_ATTACHED`, owner 2026-12-19).

## 1. limits.md against the code

| Stage | limits.md says | Code says |
|---|---|---|
| L1 kernel memory | built | built: no fixed kernel pool, one account |
| L2 memory (4.1 to 4.4) | built | built: trees, records on rings, counted tables, stepped ends |
| L3 IPC takes the world mark; exclusive drops the tables | "part of locking stage 2" | **not built.** `lock_slow_for` (`scheduler.rs` ~1102) still takes `tables: [Guard; MAX_DOMAINS]`; `Locked.tables` is indexed by domain everywhere |
| L4 IPC state in objects, thread records, queues, lists | follows locking stage 3 | **not built**, though locking stage 3 is. `MAX_THREADS` = 64, `assert!(MAX_THREADS <= 64)` (`scheduler.rs:581`), `RunQueues`/`Timers<MAX_THREADS>` (`kernel/src/process.rs:66`), pools of 1 024 (`scheduler.rs:724`) |
| L5 domain records, TLB tags, shootdown sets | locking stage 4 | not built; locking is paused after stage 3 (ARCHITECTURE.md section 5, owner 2026-12-15) |
| L6 capability spaces, tree in the slots | locking stage 5 | not built: `abi::SLOTS` = 32, `cap::Table::deleting: u64`, tree nodes are `AtomicU16` |
| L7 devices, boot info | L6 | not built: `DEVICE_SLOTS` = 32, x86 `DOMAINS` port array |

So the only stages whose prerequisites are met are L3 (if it counts as outside
the locking pause, decision O1) and L4.

## 2. What the region work added

Each row is a cost that grows with domains or threads, or a new fixed size.
None is in limits.md section 1.2 or 6.

| What | Where | Cost or limit | Grows with |
|---|---|---|---|
| Pager places: 64 tree nodes a domain for the endpoint capability a region holds | `PAGER_BASE`, `PLACES = PAGER_BASE + MAX_DOMAINS * 64` (`scheduler.rs:497`) | `PLACES` went from 592 to 1 616; with `u16` nodes the tree caps domains at about 670 (D x (32 + 1 + 64) + T < 65 536) | D |
| 64 regions a domain | `pager::Regions { entries: [_; 64], places: [_; 64] }`, one page; `Refusal::Full` | a fixed table limit, and also a bound the requirement states (`docs/filesystem.md` 12.4.4, quoted in pager.md: "at most 64 regions in one frame") | — |
| `close_endpoint_pagers` | `faults.rs:179`; called by the last `RECEIVE`'s deletion (`scheduler.rs:4392`) and by `DESTROY` (`teardown.rs:670`) | reads D x 64 places, in one hold | D |
| `cancel_pager_waits` | `faults.rs:168`; called on detach, reattach and close | walks every faulted thread | T |
| Region faults join `g.faulted` | `faults.rs:155` | every page-in sets a bit in the `u64` and runs `hopeful` (a fixpoint, each pass calling `answerable`, which sweeps every table and every thread) when no receiver waits (`deliver`, `faults.rs:262`) and in `settle` | F x (D x 32 + T) a pass, up to F passes |
| `held_elsewhere` gains callers | `mapping.rs:603`, for the last capability to region-source memory (`mapping.rs:622`) and DMA (`dma.rs:389`); review R5 would add a third (other `CONTROL` holders of a region) | a sweep of every table on a `DELETE` | D x 32 |
| Timed waits become common | each region fault arms a deadline | `Timers<MAX_THREADS>` a core | T (L4 already plans the tree) |

Also not in limits.md, older than the regions: the real-time per-thread arrays
(`thread_share`, `placements`, `accounts`, `overruns`, `scheduler.rs:774-888`).
They go with the thread record in L4.

The scans in `close_endpoint` (`teardown.rs:675`: every thread's wait, every
domain's and thread's handler) are the same shape as `close_endpoint_pagers`
and are fixed together in 3.1.

## 3. Next stage, LR: region and fault scans by object

Goal: every scan of section 2 becomes a walk of what the object itself names,
under the exclusive world lock as today. No lock, no ABI and no constant
changes. It is worth doing before L4 because L4 would otherwise carry these
scans into unlimited threads, and because each piece is the data structure the
fault-locking design will need a lock for (section 4).

### 3.1 An endpoint's handler ring

Every capability that the kernel holds as a fault or pager handler for an
endpoint is on one ring headed in the endpoint object.

- Head: `Object::Endpoint { slot, handlers: Option<Place> }` (`object.rs:181`;
  check that `Object` does not grow; `DeviceMemory` is already larger).
- Links: `next`, `prev: Place` stored where the capability lives:
  `DomainState` (domain handler), the thread record (thread handler),
  `pager::Attachment` (pager child). `Place` is today's place number, so a
  link resolves through `capability_at` with no new indexing.
- Linked where the handler is set (`FAULT_HANDLER` for both kinds,
  `REGION_ATTACH`), unlinked in `drop_handler` and `close_pager`. Constant each.
- `close_endpoint_pagers` and the two handler loops of `close_endpoint` become
  one walk of the ring. `bits(self.g.handled)` in `close_endpoint` goes.

Bound: the handlers naming that endpoint. That is unbounded once domains are,
so the walk is written resumable from the start (pop the head, handle it,
repeat; a hold stops after `HANDLER_BATCH` = 16 and the caller continues as a
`Work` step), which is the "closing an endpoint ... resumable" row of limits.md
section 6, done early for this one list.

### 3.2 An attachment's waiters

`Attachment` gets the head of the threads in flight on it: those whose
`thread.pager == Some(region)`. Link fields in the thread record. Linked where
`pager` is set (`faults.rs:153`), unlinked where it is cleared
(`failed_pager`, a reply that resumes, a deadline, the thread's end).
`cancel_pager_waits(id)` walks this list. Bound: that region's faults in
flight.

### 3.3 Faulted threads as lists, with counts a domain

`g.faulted: u64` and the scan of `g.pending` go.

- `DomainState` gets a list of its faulted threads (link in the thread record)
  and two counts: `live` (alive and not dying) and `faulted`. Every place that
  sets or clears a bit of `g.faulted` today (six sites in `faults.rs`, one in
  `scheduler.rs:3585`) links or unlinks instead. `Global` keeps a list of the
  domains whose `faulted` is non-zero, for `settle`.
- `answerable`'s thread loop becomes counts: domain `d` can answer if
  `live == 0`, or `live - faulted + good[d] > 0`, where `good[d]` is how many
  of `d`'s faulted threads the current `hopeful` pass has found answerable,
  kept in a scratch count beside `faulted` and zeroed when the pass ends.
- `hopeful` iterates the faulted lists in place of the mask; `good` becomes a
  mark on the thread (a bit in the record, cleared by the same pass).
- `pending` stays a per-thread field (into the record at L4); the threads that
  have one are on a FIFO, so `settle` pops instead of searching.

The table side of `answerable` (who holds `RECEIVE`) stays a sweep. It is
locking.md section 7's "local check" and belongs to holders (locking stage 5)
or to the fault-locking design; LR does not touch it. Review R1 (try
`answerable` with no hopeful threads first) composes with this unchanged.

### 3.4 A count of usable capabilities

Each object entry gets `held: u32`: capabilities to it in tables that are not
being deleted and not dead. `Object::Region` also gets `controls: u16`, the
same restricted to `CONTROL`. Changed where a capability enters or leaves a
table, is marked being deleted (`cap::Table::deleting`), or is made dead in
place by `DESTROY`. `held_elsewhere(d, slot, o)` becomes `held(o) > 1`
(the caller's capability is counted). R5 uses `controls > 1`.

This is not the object's reference count, which mappings and the being-freed
list also hold. Under locking stage 5 it moves under the object's holders lock.

### 3.5 Bounds, tests, files

| Path | Before | After LR |
|---|---|---|
| last `RECEIVE` deleted, endpoint `DESTROY` | D x 64 places + T + D | handlers of that endpoint, 16 a hold |
| detach, reattach, pager closed | every faulted thread | that region's faults in flight |
| `deliver` with no receiver, `settle` | F passes of (D x 32 + T) | F passes of (D x 32 + F); thread side constant a domain |
| `DELETE` of region-source or DMA memory, R5 | D x 32 | constant |

Tests. The existing invariant check (`scheduler.rs:2571-2640`, run after every
host test call) recomputes each list and count by the old sweep and asserts
equality: rings against `capability_at`, attachment waiters against
`thread.pager`, `faulted` lists and counts against `thread.fault`, `held`
against the tables. A proptest of handler set, attach, close, reattach and
domain end against a model. The loom pager models
(`loom_pager_reply_deadline_and_teardown`, the bad-reply one) unchanged and
passing; one new model of endpoint close racing a region fault reply, with
`HANDLER_BATCH` = 1 so the walk is cut. Fuzzer as it is.

Files: `core/src/object.rs`, `core/src/pager.rs`, `core/src/scheduler.rs`,
`core/src/scheduler/faults.rs`, `core/src/scheduler/mapping.rs`,
`core/src/scheduler/mapping/regions.rs`, `core/src/scheduler/teardown.rs`,
`core/src/scheduler/dma.rs`, `core/src/tests/`.

Order inside LR: 3.4 (independent, smallest), 3.2, 3.1, 3.3 (touches the most
fault code; do it after the fault-locking design is settled, see section 4).

## 4. Dependencies on the fault-locking design

- 3.3's per-domain lists and counts are written so that a domain lock can own
  them. If that design keeps fault state global, they still work under the
  exclusive lock; if it makes faults shared, it must say which lock guards
  `DomainState.faulted` and the global list of faulted domains.
- 3.2's list must be guarded by whatever guards `Attachment` on the fault path
  (pager.md section 9 has the world lock today).
- 3.1's ring is written by `FAULT_HANDLER` and `REGION_ATTACH` and walked by
  endpoint close. If the endpoint's lock is to guard it, its rank must sit
  below the thread and domain state it unlinks from.
- If that design moves faults off the exclusive mode, the table side of
  `answerable` can no longer sweep tables it does not hold; that is its
  problem to solve, and LR leaves that sweep where it is so as not to
  pre-empt it.

## 5. After LR

1. **L4, split.** L4a: `awaited_by`, `handled` and the remaining masks become
   lists through the thread records, still in a fixed array; the 64 assert
   goes. L4b: thread records in pages, run queues a priority, the timer tree
   (with queue entries, limits.md 6), endpoint/notification state in objects.
   L4a is small and removes the last reason for 64 apart from the arrays.
2. **The region index.** Replace `Regions` (64 entries) with a B-tree of
   kernel pages charged to the domain, about 100 regions a leaf, lookup at
   most three reads; insertion allocates at `REGION_CREATE`, never on the
   fault. `places[64]` goes too: the pager child's tree node moves into its
   `Attachment` when L6 puts nodes in the slots, and until then pager places
   come from a pool claimed by bitmap rather than `domain x 64`. Needs O2.
3. **L3**, when O1 allows.

## 6. Decisions for the owner

**O1. Is L3 inside the locking pause?** L3 changes what exclusive means (the
world alone, not every table) and adds a store and a load to the IPC path.
(a) Yes: wait for the many-core measurement. (b) No: build it now, as limits.md
lists it under locking stage 2. **Recommend (a)**: it is lock work with an IPC
cost to measure, and nothing in LR or L4a needs it.

**O2. The 64-region bound.** pager.md says a 12.4.4 bound "may not be
weakened", and 64 regions in one frame is one. (a) Keep 64 a domain, refuse
`FULL`: a fixed table limit the owner's rule forbids. (b) Amend 12.4.4 to "at
most three index frames read, no allocation on the fault": regions limited by
the budget only. (c) Raise the frame count to a small fixed number. **Recommend
(b)**, built after LR (section 5.2); the fault-path bound stays constant.

**O3. Next stage.** (a) LR, then L4a. (b) L4 whole first, carrying the region
scans into it. (c) Raise `MAX_DOMAINS` and `MAX_THREADS` now as a stopgap
(limits.md question 4(c), declined then). **Recommend (a)**: LR is local to
code already being edited, adds no lock, and each piece is the structure L4
and the fault-locking design need anyway.

**O4. Batch size for the endpoint close walk.** A fixed 16 a hold (as
`UNMAP_BATCH`) or a count tied to docs/realtime.md section 7's longest hold.
**Recommend 16**, with the row added to realtime.md section 7.
