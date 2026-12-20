# Region faults and region calls off the exclusive world lock

Status: **F0 to F5 built**, 2026-12-19; F6 not built. Sections 1 to 9 below are
the design as proposed, before the code. It is a slice of stages 4 and 6 of
`docs/locking.md` (section 13), taken in a different order. What it gains has
not been measured after F4 and F5 (section 6).

## 0. As built, where it differs

The code had moved since the design (region waiter lists, endpoint rings, a
B+tree region index, second holds in `REGION_CREATE` and `REGION_MAP`, batched
shootdowns).

- **The domain's memory is not moved out of `Global`.** It stays in
  `DomainState`, in a `DomainCell` that opens only with a guard of
  `Scheduler::memory_locks` (`core/src/memory.rs`, rank `DOMAIN`). The binding
  and unmap cursor of an attachment are in another. There is no copy of
  `ending`: it changes only with the world held exclusively.
- **Waiter lists** (not in the design). A retry takes its thread off its
  region's list, which was in the region object and `Global`. The heads are now
  `Scheduler::waiters`, one lock a pager place (rank `WAITERS`, after a link and
  before a thread), and the thread records its place.
- **The retry** releases the reply object's hold on the caller before it clears
  `pager`, so an expiry meanwhile cannot take the thread for an ordinary caller.
- **`REGION_MAP` charges exactly the tables the run lacks**
  (`Region::lacking_tables`), not 3 or 6, and refunds what a split run did not
  use. Its later holds are shared too.
- **F1's R1, R2 and N2** were already in the code. No fault counter is kept on
  the pager-fault path, so there was nothing to make atomic there.
- **Arming inside `deliver`** is also covered by the reply object's lock, which
  is held across the wake: the model fails only if the deadline is armed after
  that lock is let go.
- **Fallbacks** are counted for faults in a region only:
  `CoreCounters::region_fallbacks`, metrics layout 12.
- **Not built:** the `DOMAIN` lock's per-class counters (section 6), the fuzzer
  window of F4, and F6.
- **Loom** (section 5): models 1 to 6 are in `core/src/loom_tests.rs`. A budget's
  counts are plain atomics that loom does not interleave, so model 5 checks the
  accounting, not the budget lock. Model 1 races the retry with the deadline and,
  in a second model, with the end of the client.

## 1. The problem

A region fault (`Scheduler::fault`, `core/src/scheduler/faults.rs`),
`REGION_MAP`, `REGION_UNMAP` (`core/src/scheduler/mapping/regions.rs`) and a
pager's reply to a fault (`answer_caller`, which calls `held.slow()`) each take
the world lock exclusively and all 16 capability tables (`lock_slow_for`).
With demand paging these are per-page operations: a page-in is at least a
fault, a `REGION_MAP` and a reply, so three exclusive holds a page, each of
which waits for every core to leave its shared section and stops every
non-IPC call on every core. That is against ARCHITECTURE.md goal 3
("near-linear scaling across cores") and its target of 0.9 of linear for
independent domains.

Two independent clients, each with its own pager, should take no lock in
common on a page-in. Today they take all of them.

## 2. What each path touches today

| Path | State | Where it lives now |
|---|---|---|
| Region fault | the faulting thread's record (`fault`, `pager`, `fault_cause`, `state`, `timed`) | thread lock |
| | `g.faulted` bitmap; `g.pending` on failure | `Global` |
| | the domain's region index (`DomainState::regions`), the region object's `Attachment.binding` (endpoint, badge, `draining`, bounds) | `Global` (domains, objects) |
| | the endpoint, reply object, links, receiver's thread, run queue | their own locks (IPC ranks) |
| | `deliver`'s answerability check: `hopeful()` and `answerable()`, which scan **every table** and every faulted thread | `Global` plus all tables: the reason faults need all tables |
| | the deadline: `set_deadline` (thread lock, timer) | timer |
| | per-domain fault counters, `slow_call` counter (single writer by exclusivity) | metrics |
| `REGION_MAP` | caller's table (region capability, `PAGE`); `g.objects` (region object, source memory objects' pages); `g.records` (the region's record, for its domain and start); the binding (`present`, `cursor`); the domain's `space`, `charged`; budget charge via `set_limit(before + left(budget))` then `assert!(charge(..))`; shootdown on replace | `Global`, all exclusive |
| `REGION_UNMAP` | as `REGION_MAP` less the source; `Attachment.unmap` progress | `Global` |
| Pager reply, retry | the client thread's record; `g.faulted`; the run queue | thread lock, `Global` |
| Pager reply, fail or badly formed | `g.pending`, then `settle` (recover or `raise`, which may end a domain) | `Global` |
| Deadline expiry | `cancel`, `g.pending`, `settle` | `Global` (`timeout` takes `lock_slow`) |

Two latent problems a shared path would expose (harmless while exclusive):

- **Charging.** `REGION_MAP` sets the space's table limit from `left(budget)`
  and asserts the charge afterwards. With `ALLOCATE`, `CREATE` and `SPLIT` on
  the same budget running shared on other cores, the charge can fail after the
  tables are taken.
- **Arming the deadline.** `route_pager` calls `set_deadline` (which sets
  `timed` and arms the timer with the link's epoch) *after* `deliver` has made
  the wait visible. Once a reply can run without the exclusive lock, a pager on
  another core can resume the thread in between, leaving `timed` set on a
  running thread and a timer armed with an epoch read after the wait ended.

## 3. The design

1. **A domain memory lock** (stage 4's domain lock, its memory half first): one
   `SpinLock<DomainMemory>` per domain slot, in `Scheduler` beside the
   endpoints, not in `Global`. It guards the address space, the region index,
   `charged`, a copy of `ending`, and every region attachment's mutable part
   (`binding`, `unmap`). The attachment stays where it is stored; it is opened
   only with a guard of its domain's lock (a cell type that takes `&Guard`),
   so the type system enforces it. `links` and `place` stay exclusive-only.
2. **The pager's retry reply runs on the IPC path.** Label 1 with zero words
   is handled under the reply object's and the thread's locks, with the
   replier's table held, as an ordinary reply is. Fail replies, badly formed
   ones, and everything that ends a thread or domain still take `held.slow()`.
3. **`REGION_MAP` and `REGION_UNMAP` hold the world lock shared**, the caller's
   table, then the target domain's memory lock, then the budget lock for the
   charge.
4. **A region fault holds the world lock shared** when it can decide locally
   that it will succeed (section 3.2), else it lets go before changing
   anything and runs today's exclusive path, as the IPC path uses `RETRY`.
5. **Stay exclusive:** `REGION_CREATE`, `REGION_ATTACH` (pager replacement),
   region teardown (`detach_step`, `DELETE`, `REVOKE`, `DESTROY`, domain end),
   `close_endpoint_pagers`, deadline expiry, a failed fault, and the stuck-fault
   search. All are rare or failure paths. They take the domain memory lock too
   (uncontended), so there is one rule for the state it guards.

### 3.1 Lock order

New class `DOMAIN` between `TABLE` and `OBJECT` in `core/src/sync.rs` (the
code's ranks; `docs/locking.md` section 5 calls it rank 3). One at a time:
no path holds two domains' memory locks.

| Path | Order, outermost first | Longest hold of the domain lock |
|---|---|---|
| Region fault, shared | world shared; faulting domain's table; its `DOMAIN`; endpoint; reply; link; thread; timer; run queue | the region index searched (at most three frames), one walk of the entry, one message queued or handed over |
| `REGION_MAP`, `REGION_UNMAP` | world shared; caller's table; target's `DOMAIN`; `BUDGET` (charge or refund; nothing under it) | 512 pages, at most 3 tables (6 after R4), one shootdown, code cache maintenance once a batch (D1) |
| Pager retry reply | as an IPC reply: replier's table; reply; link; thread; run queue. No world mark, no `DOMAIN` | constant |
| Exclusive paths | world exclusive (all tables); `DOMAIN` as needed; then as today | as `docs/realtime.md` section 7 |

No cycle: the IPC path never takes `DOMAIN`; `DOMAIN` is taken after at most
one table and before any IPC object. The fault path takes its own domain's
table, the map path the pager's table and the client's `DOMAIN`, never the
client's table. A shootdown inside `DOMAIN` waits only for cores *in user
mode* in that domain (`Shootdown::shootdown`); a core spinning on `DOMAIN` is
in the kernel and is not waited for, so it cannot deadlock.

**Kernel copies.** Any path that reads or writes a domain's memory through its
tables must hold that domain's `DOMAIN` lock or the world exclusively, since
`REGION_UNMAP` can now clear entries and free leaf tables (D2) under `DOMAIN`
alone. Today the only such copy (`WRITE`) is exclusive. A check of every
other kernel access to program memory is part of stage F2.

### 3.2 When a fault may stay shared

`deliver` today asks "can anyone ever answer this endpoint?" by a fixpoint
over every table. The shared path replaces it with two local tests, decided
before anything changes:

- **This fault is answerable**: the endpoint is not closed and a receiver waits
  on it (a waiting receiver is a thread that is not faulted, in a domain that
  holds `RECEIVE`). Closing happens only in exclusive `DELETE`, so it cannot
  change during the shared section.
- **This fault cannot strand another.** `answerable` counts a domain as able to
  answer while any of its live threads is not faulted. So the new fault changes
  no other fault's answer unless the faulting thread is its domain's last
  unfaulted thread **and** its domain holds a `RECEIVE` endpoint or a reply
  capability. The thread checks its own domain's 32 slots under its table lock
  and its siblings' faulted bits under its `DOMAIN` lock. Every shared path that
  sets a faulted bit holds its domain's `DOMAIN`, and every other one is
  exclusive, so two sibling threads cannot both pass the check and both
  fault.

It also falls back if the thread is `dying`, the domain is `ending`, the
binding is draining or has no endpoint, or the address is past the region
(N2). Otherwise, under `DOMAIN`: if the entry already allows the access (R2),
resume without delivering; else mark the thread, set its `faulted` bit
(`g.faulted` becomes an `AtomicU64`, as `working` is), and deliver. **The
deadline is armed inside `deliver`, under the endpoint lock, with the epoch
of the wait that `deliver` starts, before the receiver is woken or the
thread is queued.** That closes the arming race in section 2. Nothing goes to
`g.pending` and `settle` does not run on the success path: no answer shrank.

`DOMAIN` is held across delivery. The binding's endpoint changes only under
exclusive holds today, so this is not yet needed, but it makes the check and
the delivery one step against any later shared `REGION_ATTACH` (decision 3).

A fault that finds no waiting receiver (the pager is busy) falls back to the
exclusive path. Stage F5 adds a counter by reason. If that fallback is common,
stage F6 adds a **vouch**: the endpoint records the epoch at which it was last
shown answerable. A waiting receiver shows it, and so does a search that judged
the endpoint answerable. The fault may then queue without a waiting receiver
while the epoch is unchanged. Every path that can shrink the set of answerers
is exclusive under this design, so the world lock's `phase` serves as that
epoch with no new invariant. A narrower epoch, bumped only by thread ends,
capability deletes or moves, and last-thread faults, would be invalidated
less often (decision 2).

### 3.3 Races

| Race | Outcome, and why |
|---|---|
| Shared fault against teardown of the region, its sources, or its domain | Teardown is exclusive, so it waits for the fault's shared section. It then meets a thread with `pager` set and cancels it (`cancel_pager_waits`), as today |
| Shared fault against endpoint closure or revocation of the derived child | Both are exclusive (`delete_finish`, `close_pager`), so the same applies |
| Shared fault against pager replacement (`REGION_ATTACH`) | Exclusive, so the same. R3's redelivery, when built, runs there |
| Shared fault against `REGION_MAP` of the same page | Serialized by `DOMAIN`. The fault either sees the entry and resumes (R2), or is delivered before the map and the pager's reply (retry) resumes it. A second fault on an entry mapped meanwhile resumes on R2 |
| Two threads of one client faulting on one page | Serialized by `DOMAIN`. Both may be delivered (as today) or the second resumes by R2 |
| Pager retry (IPC) against deadline expiry | One of them wins at the reply object or link, and the epoch check discards the other. Expiry checks `pager.is_some() && timed` again under the thread lock, as it does now. `loom_pager_reply_deadline_and_teardown` already models this with the reply exclusive. Its shared form is new (section 5) |
| Pager retry against exclusive teardown | The reply holds the pager's table, and exclusive holds every table, so they cannot overlap |
| Deadline arming against a retry on another core | Closed by arming inside `deliver` (section 3.2) |
| `REGION_MAP` against `ALLOCATE`, `CREATE` or `SPLIT` on the same budget | `REGION_MAP` charges the most tables it can take (3, or 6 after R4) under the budget lock before it starts, and refunds what it did not use. It never asserts a charge after the fact |
| `REGION_MAP` or `REGION_UNMAP` against domain end | `ending` is read under `DOMAIN`, and `GONE` is answered. The end itself is exclusive and sets the copy under `DOMAIN` |
| `REGION_UNMAP` against an exclusive `REVOKE` or domain end that continues the cursor | The cursor is in the binding under `DOMAIN`. Exclusive holders take `DOMAIN` too, and the existing `Occupied` checks stand |
| A source's frames freed during a shared `REGION_MAP` | Only exclusive holds drop a source's last reference (the links hold one until the final shootdown), so a shared section cannot see the frames freed |
| A shared `REGION_UNMAP` shootdown against a core entering the domain | Unchanged `Shootdown` protocol, inside `DOMAIN` in place of the world lock |

## 4. Stages

Each stage ends with the matrix passing. Each converted path keeps its
exclusive form behind a switch, as `set_shared_calls` does, and the property
test compares the two. Stop after any stage whose numbers say the next is not
worth it.

| Stage | Change | Mode changes | Test alone by |
|---|---|---|---|
| F0 | Measure (section 6). Give region calls, `RECOVER` and the pager reply their own lock-metric buckets. `metrics::bucket` stops at `DOMAIN_CEILING` (38), so calls 61 to 64 are counted as "unknown" today | none | metrics output; `scale` cases |
| F1 | Preparations, still exclusive: `g.faulted` atomic; the region object keeps its domain and start, so no `g.records` read; `REGION_MAP` charges up front and refunds; the deadline armed inside `deliver`; R1, R2 and N2 from the review; fault and region metrics made per-core or atomic (no single-writer assumption) | none | existing host tests, region property tests |
| F2 | The `DOMAIN` lock and `DomainMemory` moved out of `Global`, with a guard-only cell for attachments. Every existing user, all exclusive, takes it. Audit kernel copies (section 3.1) | none | rank checker on every host test and the debug kernel; no measurable change expected |
| F3 | Pager retry reply on the IPC path | reply, label 1 | loom (section 5); `lazy`, `filetest` |
| F4 | `REGION_MAP` and `REGION_UNMAP` shared | 63, 64 | loom; property test both ways; fuzzer window |
| F5 | Region fault shared, with fallback and a counter of fallbacks by reason | region faults that pass section 3.2 | loom; fault property test both ways |
| F6 | Only if F5's fallback counter says so: the vouch | queued region faults | loom |

F2 is stage 4's first step whatever is decided. `MAP`, `MAP_INTO`, `WRITE`'s
copy and the rest of stage 4 then move onto the same lock. They are not
needed here, because `MAP` stays exclusive and so excludes every shared
region path.

## 5. Loom models

Small models with one mechanism each, in `core/src/loom_tests.rs`'s style:

1. A pager retry on the IPC path against the deadline and against an exclusive
   teardown. This is the shared form of `loom_pager_reply_deadline_and_teardown`,
   and it checks that the thread resumes once and the reply slot is reusable.
2. A shared fault's delivery (arming inside `deliver`) against a retry on
   another core: no `timed` left on a running thread, and no stale timeout of
   the next wait.
3. Two sibling threads faulting at once in a domain that holds `RECEIVE`: at
   least one takes the exclusive path, and the search runs.
4. A shared fault against a shared `REGION_MAP` of the same page: the thread
   is resumed (by R2 or by the reply) and not left waiting.
5. A shared `REGION_MAP` against a shared `ALLOCATE` on one budget: nothing
   is charged twice or lost, and no assertion fails.
6. A shared fault against an exclusive close of the endpoint and against
   detach: drained, then cancelled, with no fault on a freed binding.
7. (F6) A vouch against a shrink: a fault queued under a stale vouch is
   impossible.

The world lock itself (shared against exclusive) is already modelled
(stage 2).

## 6. What to measure

The "before" is F0 on the current tree. The "after" is F4 and F5.

- **Existing counters:** exclusive holds and their hold and wait histograms by
  kind (`fault`, the new region and pager-reply buckets, `teardown work`);
  `slow_calls`; `shared_lock` by kind; `budget_lock`; the shootdown count. After
  F5, the fault, region and retry buckets should be close to zero exclusive
  holds on the success path.
- **New:** the `DOMAIN` lock's per-class counters (acquisitions, contended,
  wait and hold histograms, as `docs/locking.md` section 10 asks of every
  class), and fault fallbacks by reason.
- **`scale` cases** (`user/src/bin/scale.rs`) at 1, 2, 4 and 8 cores:
  (a) one client and its own pager a core, faulting on fresh pages, page-ins
  a second a core against one core; (b) N clients and one pager; (c) case (a)
  beside the `ALLOCATE` case, to see whether paging still slows allocation on
  other cores; (d) the IPC round trip and the `docs/realtime.md` latency test
  beside each, which must not get worse.
- **Page-in latency**, from fault to resume, median and 99th percentile. This
  needs a timestamp in the `lazy` client, or a kernel counter from fault entry
  to `run_again`.

HVF on the development host is noisy (`docs/locking.md` "After stage L1").
Use runs that alternate the two kernels and report medians of 5. The many-core
figure needs the rented server (owner decision 5 of `docs/locking.md`).

## 7. Costs

- Exclusive region paths take one more lock (uncontended).
- A shared fault takes its own table and `DOMAIN`, and scans 32 slots and up
  to 64 thread bits. That is a few hundred nanoseconds (*estimate*), against
  16 table locks and a world drain today.
- `DOMAIN` serializes faults and region calls within one domain. A
  many-threaded client faulting on many cores contends there. This is
  accepted, as per-region locks are not proposed.
- One pager endpoint serializes its clients' page-ins whatever the kernel does.
  Case (b) shows that limit, which this design does not remove.

## 8. Assumed, not measured

- That fault, region and pager-reply holds are a large part of exclusive time
  under paging. Nothing has measured it, and F0 decides whether to go on.
- That two-core paging is held back by the world lock rather than by
  shootdowns (`shootdown.enter` on every return to user mode, phase 3 of the
  review) or by the pager's own serialization.
- That a waiting receiver is the common case at fault time. If it is not, F5
  alone gains little and F6 is needed.
- That the `DOMAIN` lock is uncontended across domains (it is per domain, so
  this is by construction) and cheap within one.
- That the region faults that fall back (failures, last-thread faults in
  receiving domains) are rare.

## 9. Decisions for the owner

1. **Order.** Take this slice (F0 to F5) ahead of the rest of stage 4, or
   follow `docs/locking.md` and convert `MAP` first. *Recommend:* F0 now; F1 and
   F2 in either case; then region paths before `MAP` if F0 shows faults and
   region calls are the larger share of exclusive time, since they touch no
   record rings and are smaller.
2. **A fault with no waiting receiver.** Fall back to exclusive (F5), or vouch
   (F6), and if vouching, by world phase or by a dedicated shrink epoch.
   *Recommend:* fall back first, count the fallbacks, and add the vouch by world
   phase only if more than about 10% of faults fall back in case (a) or (b).
3. **Hold `DOMAIN` across delivery.** *Recommend:* yes, because it is short and
   keeps the check and the delivery one step if `REGION_ATTACH` ever goes
   shared. The alternative is to copy the delivery and let go, relying on the
   endpoint only changing while exclusive.
4. **Whether exclusive holders take `DOMAIN` or reach the state by a token.**
   *Recommend:* take it, so that the rank checker sees one rule. It costs an
   uncontended lock.
5. **Page-table frames zeroed under `DOMAIN`.** Up to 3 frames, or 6 after R4,
   would be zeroed for one hold. *Recommend:* accept this for now, as it is
   within `docs/realtime.md`'s bound. Claim and zero them before taking the
   lock only if the hold histogram shows it.
6. **Expiry and failed faults stay exclusive.** *Recommend:* yes. They are
   failure paths and end in `settle`, which needs the world.
7. **Go/no-go after F0.** *Recommend:* continue past F2 only if, in case (a) at
   2 cores, these holds are at least 10% of exclusive hold time, or page-ins
   scale below 0.9 of linear.
