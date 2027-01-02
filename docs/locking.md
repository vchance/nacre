# Fine-grained locking

Status: accepted 2026-12-14 (section 16). Stages 0 to 2 are built (section 13); the
rest is design. Implements the
owner's decision to scale the kernel's lock use, with memory allocation first.
Numbers marked *estimate* are derived, not measured. Claims about other systems
are cited in section 12; what could not be checked is marked **(unverified)**.

## 1. Today

One lock, the global lock, guards everything that is not a plain IPC call:
address spaces, the object table, budgets, the derivation tree, slot allocators
and fault state (`Global` in `core/src/scheduler.rs`). A call that takes it also
takes every domain's capability table, 17 locks before it starts, and up to 23
in all (`core/src/sync.rs`). The IPC path already avoids it (docs/ipc.md 4.13).

What that means for memory, the owner's concern:

- `ALLOCATE` zeroes its pages **while holding the global lock**, 16 pages
  (64 KiB) a hold (docs/realtime.md section 7). Zeroing 2 MiB was measured at
  about 0.3 ms, so a hold is about 9 µs (*estimate*), during which no other core
  can allocate, map, create, derive, delete or tear down anything.
- The frame bitmap is atomic and takes no lock, but every allocation on every
  core writes the same three words (`first`, `count`, `lowest`) and starts its
  search at the same bitmap word. Two cores allocating at once pass the same
  cache lines back and forth for every frame.
- The search starts at a hint and walks the bitmap a word at a time: 32 768
  words for 8 GiB at worst, and it grows with RAM.

A parallel branch (`c581e58`, not merged) sizes the bitmaps at boot for any RAM,
with summary levels of 64 to 1, and for a while put the allocator under one
lock; it is being reworked to stay lock-free. Section 3.3 says how, and assumes
nothing about RAM size.

## 2. The design in short

1. **Nothing is zeroed under a lock.** Frames are claimed from the bitmap with
   atomic operations and zeroed by the core that claimed them, holding no lock.
2. **Things get their own locks**: one per budget, one per domain (address
   space and lifecycle), one per capability table (exists), and one per object
   for *who holds it* (its part of the derivation tree).
3. **Each core allocates from its own part of the bitmap**, a batch at a time,
   so two cores share no cache line until memory is nearly full. No per-core
   caches of pages (section 3.4 says why not).
4. **The global lock becomes a world lock with two modes.** Ordinary calls
   enter *shared*, which costs a write to the core's own flag and excludes
   nobody. A few rare operations enter *exclusive*, which waits for every core
   to leave its call and then behaves exactly as the global lock does today.
5. **Revocation and teardown are not behind the exclusive mode** in the end
   state. This is where the design departs from the option the owner was told
   about; section 6 gives the reason.

Two cores in different domains with different budgets, allocating at once, then
take no lock in common and write no cache line in common.

## 3. Memory allocation

### 3.1 The call path today and proposed

`ALLOCATE (budget slot, pages)`, up to 512 pages:

| Step | Today (all under global + 16 tables) | Proposed |
|---|---|---|
| Find the budget capability, check the table has room | caller's table | caller's table lock, then released |
| Charge `pages + 1` to the budget, one of them a kernel page; refuse if it or an ancestor is dying | walk up to 16 budgets | the budget's lock; ancestors' `dying` flags read as atomics |
| A kernel frame for the page list | kernel pool bitmap | the same, no lock |
| Per chunk of 16: claim frames | 16 searches, 16 × 3 shared words | one or two atomic operations on the core's own group |
| Per chunk: zero | **under the global lock** | no lock; through the core's window, as now |
| Between chunks | lock dropped, interrupts taken | interrupts taken; then the caller's table lock, briefly, to check the capability is still in its slot |
| Make the object in a chunk the budget paid for | object directory, global | the budget's lock |
| Insert the capability, with a tree node that has no parent | caller's table, global tree | caller's table lock; the node links to nothing, so no tree lock |

The last two rows are one nested hold, table then budget, so there is never an
object without its capability. Per call: the table lock `2 + chunks` times, the
budget lock twice, each for a few dozen instructions; no lock while zeroing.
The table in docs/realtime.md (what happens if the thread, budget or capability
goes half way) is unchanged.

### 3.2 Budgets

A charge touches one budget only: `SPLIT` moves pages from parent to child when
the child is made, so `ALLOCATE` does not charge up the tree. What goes up the
tree is the question "is any ancestor being destroyed?", at most 16 reads.

**The budget lock** guards: `left`, `total`, `dying`; the list of chunks the
budget paid for and which entries in them are used; and the allocations in
progress against it. Rules:

- At most one budget lock is held at a time, and nothing is taken under it. It
  is a leaf, so its hold is a constant: a charge, or a search of one chunk's 48
  entries.
- `dying` is also readable as an atomic. `DESTROY` sets it, then takes the
  budget's lock before it looks for what is left. A charge checks the flags
  while holding the leaf budget's lock. So a charge either finished first, and
  teardown finds what it made in the budget's chunks, or sees the flag and
  answers `GONE`. Teardown already keeps no cursor and looks at what is left.
- Reference counts on objects become atomics, as in `Arc`. The last release
  takes the owner budget's lock to remove the entry and refund it; a refund to
  a parent takes the parent's lock after the child's is let go.

**Object ids without a directory.** Today a chunk number is found through a
two-level directory, sized for 8 GiB, guarded by the global lock, whose frames
are "spent for good". Proposed: a chunk's number is its frame's number in the
kernel pool, so finding an object is arithmetic, there is no directory to lock
or to pay for, and nothing depends on RAM size. Capabilities are the only
holders of ids and are counted, and teardown rewrites them to dead ones before
an id is reused, so an id in use always names a live chunk.

Two threads charging the **same** budget on two cores do share its lock. That
is a multi-threaded program allocating on several cores at once, one short hold
a call. Linux's answer to the same problem in memory cgroups is a per-CPU stock
of pre-charged pages, 64 a batch. Not proposed here: it strands budget in
per-core stocks and complicates `left == total` at teardown. Measure first.

### 3.3 The frame bitmap: search cost, any RAM size

Keep the parallel branch's shape (extents, so holes cost nothing; summary
levels of 64 to 1, so a search is one word a level, at most 8 levels for any
address size) and make it lock-free:

- Level 0 is the bitmap, one `AtomicU64` per 64 frames. A summary bit says "the
  word below may have a free frame".
- **Free**: set the frame's bit; if the word was zero before, set the summary
  bit above, and so on upward.
- **Claim**: clear bits in a word; if that leaves it zero, clear the summary
  bit above, then read the word again; if it is no longer zero, set the bit
  back.
- The invariant: a summary bit may be set over an empty word (a search finds
  nothing, clears it and moves on) but is never left clear over a word with a
  free frame. It is the store-then-load pattern `core/src/shootdown.rs` already
  uses and loom already checks there. It replaces the versioned `first` hint.
- The extents and the shape are written once at boot and read without a lock.
- The double-free check stays: the atomic OR returns the old word.

A search is bounded by the depth plus one retry for each concurrent operation
on the same words. That is lock-free, not wait-free: a core can lose a race,
but only to another core that made progress.

**What cores share.** 8 words are one 64-byte cache line and cover 512 frames,
2 MiB. Each core keeps a private cursor to the 2 MiB group it is allocating
from, and cores start in different groups, spread over the bitmap. A core
claims from its group until it is empty, then asks the summaries for the
nearest group with room. So:

- A chunk of 16 frames is claimed with one atomic AND of 16 bits (the old value
  says which were got), not 16 searches.
- Cores write different cache lines until groups run short. Summary words are
  written only when a word goes between empty and not empty.
- Filling one group before starting another keeps other groups whole, which the
  planned 2 MiB blocks need; it is no worse for them than lowest-first.
- Frees go to wherever the frame lives, a word (up to 64 frames) at a time. A
  free into another core's group costs that core one cache miss.
- `count` and the low-water mark are updated once a batch, not once a frame:
  one shared write per 64 KiB zeroed.

The kernel pool (page tables, object chunks, page lists) is the same allocator
with its own bitmap and the same per-core cursors. Its bitmap covers all of RAM;
only the floor is free in it, and when the floor is empty `take` claims a
sandbox frame, maps it and zeroes it (`docs/limits.md` 3). Its cost is the
sandbox's `claim` plus one entry written.

### 3.4 Per-core page caches: not yet

Linux keeps per-CPU lists of free pages in front of its allocator because that
allocator is behind a lock per zone, and moves pages between the two in batches.
Zircon's allocator was, in the snapshots found, one list behind one lock.
Nacre's bitmap has no lock, so a per-core cache would save only cache-line
transfers, and the per-core cursor already keeps a core on lines it owns. Against
that, caches strand frames (64 frames on each of 64 cores is 16 MiB), make
"out of memory" need a drain of other cores' caches, which needs a lock or
another protocol, and make the free count inexact, which the teardown tests
rely on.

*Estimate*: after 3.3 a 16-page chunk costs about 9 µs of zeroing and at most a
handful of shared-line writes at roughly 0.1 µs each, a few percent. Single
kernel frames are the weaker case: 0.6 µs of zeroing against the same few
writes. So: build 3.3, measure (section 10), and add a small per-core stash for
the kernel pool only if the measurement shows it. ARCHITECTURE.md section 5
allows for a "refill path" as the allocator's only shared state; the batch claim
is that path.

### 3.5 Zeroing

Stays at allocation, by the allocating core, through its own window slot, 16
pages between interrupt checks. The bound is now for interrupt latency only; no
other core waits for it. The object does not exist until the last page is
zeroed, as now. Considered and not proposed: zeroing on free (moves the cost
into teardown, already the longest path) and zeroing in idle time (needs a
second bitmap and its own races). AArch64's `DC ZVA` zeroes a cache block
without reading it first and is worth trying in the window **(unverified here,
from the Arm manual by memory)**.

### 3.6 Mapping and TLB shootdown

`MAP` writes page tables of one domain and charges that domain's budget for new
table frames. It takes the caller's table, then the target **domain's lock**
(address space, mappings, lifecycle), then that domain's budget lock for the
charge. Mapping new pages needs no shootdown.

Unmapping does. `Shootdown` already works without the global lock: it sets the
domain's flush bits, interrupts the cores running the domain, and waits only for
each to **leave the program**, not to answer. A core that then spins on the
domain's lock has already left, so holding the domain's lock across a shootdown
cannot deadlock. The wait is one interrupt a core. Two changes:

- One shootdown a hold for each domain, after all its unmapping, before any
  frame is freed (today: one a mapping, up to 16 a hold). Linux gathers its
  flushes the same way **(unverified, from memory)**.
- The masks of cores become sets sized at boot (section 9).

The other side of that argument is a rule (review 2026-12-19, item 1): **a core
marked as in a program waits for no lock a shooter may hold across its
shootdown**: the world lock, in either way, or a domain's memory lock. From
`Shootdown::enter` to `leave` the core is in the program as far as a shootdown
is concerned, even while it is still in the kernel, and interrupts are masked
there, so a shooter that waits for it and holds a lock it spins on never
returns. The one place the run loop did this was the caller of a direct switch:
the core enters the partner's domain, then parks the caller, and a caller found
ending was ended there, which takes the world lock exclusively.
`Scheduler::let_go_switched` now leaves the program around that end and enters
again, flushing if a shootdown came meanwhile; the host test
`a_core_that_ends_its_switched_caller_does_not_wait_for_a_shootdown_that_waits_for_it`
deadlocks without it. Everything else between `enter` and `leave` takes a
thread's or an account's lock at most, which no shooter holds while it waits.

### 3.7 What two cores allocating at once still share

| Shared | When | Cost |
|---|---|---|
| The world lock's shared mark | never: a core writes its own flag and reads one read-mostly word | none between shared calls |
| A capability table's lock | only threads of one domain | 2 + chunks short holds a call |
| A budget's lock | only threads charged to one budget | 2 short holds a call |
| Ancestors' `dying` flags | budgets split from one parent | read-only, but they sit beside the parent's `left`, which its own charges write: false sharing to measure |
| Bitmap and summary lines | groups running short; frees across cores | one line an event |
| `count`, low-water | always | one write a batch |
| Capability ids (`last_id`) | today always | none: each core numbers from its own range |
| `working` (threads mid-call, one word) | today always | none: moves into the thread's record |
| IPC slot pools (a scan of 1 024 under the global lock) | `CREATE` | atomic bitmaps, claimed as frames are |
| Metrics | no | already per core |

**Ticket locks and cache lines.** A ticket lock is two words in one line.
Taking it writes the line; every waiter reads it; each hand-over invalidates it
in every waiter, so a release costs in proportion to the waiters. The lock
words sit in front of the data they guard, so a holder's writes to the first
fields also disturb the waiters, and locks in an array (1 024 endpoints) share
lines with their neighbours. With a lock a thing, waiters are few, and this is
cheap. Where section 10 shows a lock with waiters, give that class its own
cache line first. Linux replaced its ticket locks with queue locks, where each
waiter spins on its own line, for this reason. `sync.rs` rejects MCS because a
core holds up to 23 locks behind guards that move; after this design the most
held at once outside the exclusive mode is about 9 (section 5), so a queue lock
with a small per-core array of nodes becomes possible. Keep ticket locks until a
measurement asks for more.

### 3.8 Built in stage 1

**The window.** An `ALLOCATE` step is two parts (`core/src/scheduler/allocate.rs`).
The first takes no lock but the thread's own `half_made` slot (rank above every
other), which holds the frames between steps; it takes and zeroes 16 pages.
The second takes the global lock and records. The first step also has a part
before them, under the global lock, that checks the call and charges the whole
cost. So a call of `n` chunks holds the lock `n + 1` times, none of them with
anything to zero.

Whether the frames are in the slot says who may free them. In the slot, a
`DESTROY` step or the thread's end frees them at once. Taken out by the thread's
core, it can only mark the allocation; the charge and the reference to the
budget stay until that core takes the lock, sees the mark, and frees
everything, and the `DESTROY` waits (`Step::Wait`) until then, at most one
chunk. So no frame is free while it is being zeroed, and no page is given back
while its frame is held.

| What happens while the core zeroes | What the record does |
|---|---|
| the thread is stopped, or its domain ends (another core can only mark it: the thread is held) | frees; the call is never answered |
| every domain is ended (`end_all`), which retires even a held thread | the entry outlives the thread; frees |
| the budget, or one above it, is marked dying | frees; `GONE`; the `DESTROY` was waiting |
| the capability leaves its slot (`REVOKE`, `DELETE`, a move by another thread) | frees; `GONE` |
| another thread allocates from the same budget | nothing: each was charged in full before it began |
| the caller's table fills | frees; `FULL` |
| memory runs out | frees; `NO_MEMORY` |

**The bitmap.** The levels stayed counts, not the summary bits of 3.3: a
reservation is taken off the total, moved down as one for a whole batch, and
ends in one atomic AND of the bits of a word. No lock. A free of a list sets
one word's bits with one write (`give_back_all`). Each core's cursor is a word
of the bitmap, on its own cache line, the cores started `words / cores` apart;
it takes from the 2 MiB group its cursor is in until that is empty, then from
the next with room. Without cursors (the host tests, and the kernel before the
cores are up) the lowest free frame is taken, as before. The count and the
low-water mark are written once a batch.

**Audit: what else zeroes or frees many frames under the global lock.** Freeing
a memory object or an allocation (up to 512 pages, in `DELETE`, a `DESTROY`
step or a domain's end) stays under the lock, as a few writes a word now. An
address space's end was up to 128 frames in one hold; since L2 step 1
(docs/limits.md 4.3) it is stepped, 131 tables a hold at most. `CREATE`, `SPLIT`,
`THREAD_CREATE`, `DOMAIN_CREATE` and `MAP` zero a few kernel frames under the
lock; this note moves them with those calls (stages 3 to 6). Zeroing of the
boot images is at boot only.

### 3.8a Slots are the caller's (ABI 2.0, 2026-12-15)

Owner decision 2026-12-15 (review 2.1, 12a items 2 and 3): the caller names the
slot of every capability a call makes (`docs/ipc.md` 4.4a). What this removes
from the locking story, and what it does not:

- **The search for a free slot is gone**, from the hold of the caller's table
  by `CREATE`, `ALLOCATE`, `SPLIT`, `DERIVE`, `THREAD_CREATE`,
  `DOMAIN_CREATE`, the device calls, and from the delivery of a message with
  capabilities (`can_take` looked for room in a table, and `transfer` took the
  lowest slot). Each is now a check of named slots, constant, and the table's
  "longest hold" row of section 4 ("a search of the table") becomes a few
  loads. There is no "lowest free" order for two creations in one table to
  disagree on, so they commute (the scalable commutativity rule's test): two threads of one domain
  creating objects in different slots depend on each other through nothing but
  the table's own lock, which is what a per-slot or per-table-page lock could
  later replace (stage 4 and after). Free-slot hints per core were not needed
  and were not built.
- **What stays:** the table lock itself. A destination is checked free under
  it and written under it in one hold, so another thread cannot take it
  between; `ALLOCATE`, whose hold is in steps, checks it at the first step
  (to refuse early, charging nothing) and again at the last (a slot taken
  meanwhile gives back every page, `OCCUPIED`). Delivery of a message checks
  the receiver's window under the global lock, as before: a message with
  capabilities is still an exclusive call (stage 5).
- **Not changed:** the pools of endpoint, notification and reply slots
  (`core/src/slots.rs`) are kernel tables and still hand out the lowest free
  slot; they are not what a program names.
- **Proof obligations that got simpler:** "the table is not full (checked
  above), so the insertion cannot fail" is now "the destination is free
  (checked above, table held since)": no argument about counting free slots, and
  `Table::insert` (the search) no longer exists, so no caller can use it.

### 3.8b Handles and generations (2026-12-15, owner decision D4)

`core/src/object.rs` has the full account ("References" in its module comment);
this is what it means for the locks.

- **`ObjectId` is weak and carries a generation.** It is `Copy`, counts nothing,
  and is what capabilities, mappings and records store. Each place in a chunk
  has the generation of the object in it, from one counter that is bumped
  (relaxed `fetch_add`) when an object is made, under the owning budget's lock,
  and is written before the place's `occupied` bit is set (Release). Every
  lookup compares it, so an id that outlived its object finds nothing even when
  the place has another object by then. The check adds one load of a line the
  lookup reads anyway. IPC calls never look an object up (they find the lock
  from the capability's `Kind` and slot), so the check is not on the fast path.
- **`Handle` is the owned count**, not `Copy`, `#[must_use]`. Making an object
  returns the handle that holds its one count; `Objects::release(handle)`
  consumes it, and `keep()` hands it to whatever stores the id. `retain(id)`
  makes another from a counted id, and `reclaim(id)` turns a holder's stored count
  back into a handle to give back. So the hand-kept `acquire` and `release(id)`
  of the old API, which could be called with any id and any number of times, do
  not exist outside tests, and every count now enters and leaves through a
  typed value. `view(&handle)` is the lookup whose soundness the borrow checker
  states: the object cannot be destroyed while the handle is borrowed.
- **Release is explicit, not `Drop`.** Giving a count back can destroy the
  object, which takes the budget's lock, the highest rank. A `Drop` runs at the
  end of whatever scope holds the handle, with whatever is held there, so the
  rank order would depend on every such scope; `release` is called where the
  held locks are known (the same places that called `release_counted` before:
  `release` in the scheduler, `release_budget`). A handle dropped unreleased
  fires a debug assertion (not under another panic).
- **What it does not do.** A capability still stores a weak id and an unwritten
  promise of one count, so a holder that gives it back twice while other holders
  keep the object alive is not seen until the object goes (then the generation
  check and the count assertion see it). And a lookup through a weak id with no
  count behind it is as unsafe against a concurrent last release as it was: the
  generation turns the stale-id case, which used to read the next object in the
  place, into a refusal, but nothing short of never reusing the memory covers
  the other. The kernel's lookups are of ids that a held table or an owned
  handle counts, as before.
- **Stage 3 stays sound.** The shared calls' orderings are those of
  3.9: the generation is written under the budget's lock before the place is
  published, read after the Acquire of the bit. `loom_a_stale_id_finds_nothing_while_its_place_is_filled_again`
  runs a lookup of a destroyed object's id against the same place being
  filled; the existing loom tests of the last release against a sibling's lookup
  and of `CREATE` against `DESTROY` pass unchanged.

### 3.9 Built in stage 3

`core/src/object.rs`, `core/src/scheduler/shared.rs`, `allocate.rs`.
`ALLOCATE`, `CREATE` and `SPLIT` hold the world lock **shared** and their
caller's table, and nothing else is global. `Scheduler::set_shared_calls(false)`
runs the same bodies under the exclusive lock, which the property test compares.

**Budget locks.** A budget's `left`, `kernel_left` and `total`s are atomics; its
lock (`Entry::lock`, rank `BUDGET`, the highest, with no index so that no core
can hold two) guards what changes together: the charge, the list of chunks it
paid for, which of their places are taken and where there is room. The kernel's
own chunks have one lock of their own. A hold is constant: a charge, a place in
a chunk, one new chunk's frame, or a removal. Frames of an object are never
zeroed or freed under it. `dying` is read under the lock for the budget and each
ancestor (at most 16 reads); it is set only by an exclusive holder, so a charge
is wholly before a `DESTROY` or sees the flag.

**Reference counts** are atomic, as in `Arc` (decrement `Release`, fence
`Acquire` before destroying). The last release takes the owner's lock to remove
the entry; the owner is held by a reference of its own until the refund is done,
and the entry's object (and with it the memory's frames) is dropped, and an
emptied chunk's frame freed, **before** the refund. That ordering keeps the
guarantee of section 3.2 exact (since stage L1 of docs/limits.md the count is
pages only): no core is told it has pages that are not yet free, and a grown
kernel frame goes back to the sandbox before the refund. A refund to a parent is a new hold after the child's
is let go.

**Ids.** A chunk's number is the number of its frame in the kernel pool; a bit a
frame (`FrameAllocator::tag`, words after the bitmap's levels) says it is a
chunk, so a number that names none finds nothing. The directory, its lock and
its pages ("spent for good") are gone, so `kernel_reserve` is the device claims
alone, and a budget's first object costs one page, not two, once in 512 chunks.

**What each shared call touches** (the table of `shared.rs`, with the reasons):

| Call | Takes | Why it is safe against other shared calls and against IPC |
|---|---|---|
| `CREATE` | own table; the budget's lock once (charge for the chunk if new, place the object); the pool for a new chunk; an endpoint, notification or reply slot (atomic bitmap); one tree node (atomic bitmap); its own counter of ids | the slot and the node are claimed by an atomic and are nobody's until the capability is in the table; the IPC path reaches a slot only through a capability, and the new one is not yet anywhere; a count of receivers is raised while the table is held, for a new endpoint only; exclusive calls are kept out by the world lock |
| `SPLIT` | own table; the parent's lock once (charge, child placed with its depth); tree node | one charge under the parent's lock; no share is computed (stage L1 of docs/limits.md removed the kernel pages) |
| `ALLOCATE`, first step | own table; the budget's lock once for the whole cost; a reference to the budget; the thread's `making` lock | two allocations from one budget are separate by what each charged; the reference stops the budget being freed under the record |
| later steps and the record | the thread's `making` lock alone; then (shared, own table) the budget's lock once to place the object (`place_charged`, the pages already charged), tree node | no frame is free while zeroed (stage 1's rule); the object appears with all its pages or not at all |
| `ALLOCATE` cancelled (`REVOKE`, `DESTROY`, the thread's end) | exclusive: the `making` lock, then frames freed, then refund; since L2 step 3 of docs/limits.md a tree of more than one level is not freed there but linked on its budget's list of memory being freed, under the budget's lock, and freed in steps | as stage 1 |

None of it is read by the IPC path without capabilities, which holds only a
table and the locks of IPC objects. A call with capabilities holds the
exclusive lock still (stage 5). `receivers` and `closed` of the endpoints, and
the tree's nodes and `of` table, are atomics for this stage; the tree's links
are still changed only exclusively (`&mut Tree`), which the type enforces, and
`insert_root` is the one `&self` change. A tree node is claimed from a bitmap in
place of the free list that threaded through them, which the note's "a root
capability links to nothing, so no tree lock" did not allow for.

**Where the note and the code disagree.**

- The note ranks the budget lock 4, under the domain's. It is the highest rank
  here (11, above the stage-1 `PAGES` lock): nothing is taken under it, and the
  checker shows that by rank alone; "one at a time" is by having no index.
- The note says an id in use "always names a live chunk" because teardown
  rewrites capabilities to dead ones before an id is reused. That still holds
  and is what `a_stale_capability_never_names_what_takes_its_number` tests, but
  the number of a freed chunk is now reused by the very next chunk of any budget
  (the lowest free frame goes first), as a directory slot was. The tag bit only
  rejects numbers of frames that are not chunks at all.
- The note has `DESTROY` set `dying`, then take the budget's lock. `DESTROY`
  holds the world exclusively, so no charge is in progress when it sets the flag;
  it does not need the lock.
- The note says `ALLOCATE` is "a table search" under its lock. Its hold of the
  table is that, and the budget's lock is held for less.

**What is not shared yet.** `working`, the word of threads in the middle of a
call (a bit per thread), is still one cache line that all shared calls write.
`Objects::children`, `chunk_count` and the like are for exclusive holders.
`THREAD_CREATE`, `DOMAIN_CREATE` and `MAP` still zero a few kernel frames
under the exclusive lock.

**Metrics.** Each core counts shared entries by kind (`shared_lock`: waits are
for an exclusive holder) and budget locks (`budget_lock`); layout version 7.
`slow_calls` and `global_lock` count only exclusive entries. The kernel prints
`global lock shared, ...` and `budget locks` lines beside `global lock, ...`.

**Checked.** Loom (each with threads on cores of their own, the machine's
`core()` now a thread-local): two `SPLIT`s from one budget; a `SPLIT` and a
`CREATE` against the `DESTROY` of their budget; an `ALLOCATE` against a
`CREATE` from one budget (reference count against lookup); two `ALLOCATE`s into
one domain; the last reference dropped against the lookup of a sibling in the
same chunk. Host threads (`Machine::attach`): four threads charging, refunding,
making and releasing against one budget, and splitting it; roots put by four
threads at once. A property test runs random `SPLIT`, `CREATE`, `ALLOCATE`,
`DELETE`, `DESTROY` sequences in both forms and compares answers and books. The
system-call fuzzer's window runs the other core's non-IPC calls, now shared,
beside an `ALLOCATE` step, and its accounts read the budgets' atomics.

## 4. The world lock

What replaces `lock_global`:

- **Shared**: the core sets its own flag, then checks that no exclusive holder
  is waiting (the store-then-load pattern again). It holds the mark for one
  step of a call, never across a step boundary or while zeroing.
- **Exclusive**: take a ticket (so exclusive holders queue fairly), raise the
  stop flag, wait until every core's mark is clear, then take every capability
  table. From there it is today's `lock_slow`, and code under it is unchanged.
- Fairness, for real time: when an exclusive hold ends, the shared calls that
  were already waiting go before the next exclusive one. A shared call waits at
  most one exclusive hold; an exclusive one at most one step of each core and
  the exclusive holds queued before it.

The exclusive mode costs a read of one flag a core, so it is for rare things.
Its value is in the build order: on the first day every non-IPC call is
exclusive, which is exactly today's behaviour, and calls move to shared one
family at a time. An unconverted call always sees a stopped world, so it stays
correct without being read again.

What stays exclusive in the end state: boot, `clear`, `end_all`,
`end_if_stuck`; device, interrupt and port claims; and the search for faults
nothing can answer when a local check cannot decide (section 7).

### 4.1 Built in stage 2

`core/src/world.rs`. Every call that is not plain IPC enters exclusively, so
behaviour is unchanged; nothing enters shared yet.

**State.** `phase`, a word on its own line that only the holder of the ticket
lock writes: it counts up, even when no exclusive holder is there, odd from the
moment one raises it until it lets go. A mark a core, on a line of the core's
own: idle, in, or the odd phase the core saw and is waiting out. The marks come
with the cores' other blocks at boot (`install_cores`), so there is no limit on
cores in the code.

**Entry.**

- Shared: store "in" to the own mark; fence; load `phase`. Even: in. Odd, `p`:
  store `p` in the mark, wait until `phase` is not `p`, and go in without
  looking again. Leaving stores "idle".
- Exclusive: take the ticket; store the next odd `p` to `phase`; fence; wait
  until every mark is idle or `p`. Leaving stores `p + 1`, then passes the
  ticket on.

**Order.** The first two steps of each side are a store then a load, all
sequentially consistent with a fence between: either the shared side reads the
odd phase, or the exclusive side reads its mark (or a later one). So they are
never both in. A shared section's writes reach the next exclusive holder
through the release store of "idle" (or of `p`, by the core's next entry) that
its drain reads. An exclusive hold's writes reach a shared section through the
acquire load of a phase stored at or after the hold's end. `phase` may wrap: a
core waiting out `p` holds back the holder of `p + 2`, so the phase cannot come
round to `p` while it waits.

**Fairness.** After the raise no core enters, so an exclusive entry waits for at
most the section each core is in, and for the holders queued before it (each of
which may let in one section a core). A shared entry waits for at most one
exclusive hold: the next holder sees a mark that is not its own phase and waits
for that core, whether or not the core has noticed that it is in. Neither side
starves.

**What else moved.**

- Capability ids: each core counts its own, `count * cores + core`, so no two
  cores share a counter and no id is zero. Ids are only compared for equality.
- The caller of the current call is carried with the hold (`SlowLock`), not in
  `Global`.
- The endpoint, notification and reply slot pools are atomic bitmaps
  (`core/src/slots.rs`), outside `Global`.
- `working` (threads mid-call) is still one shared word; it goes with the call
  that stops needing the exclusive mode.

**Counting.** Shared entries are counted from stage 3 (3.9). The global-lock
counters count exclusive holds, their waits including the wait for shared
sections.

**Checked.** Loom: a writer against one reader (3 preemptions) and against two
(1 preemption, or the model takes minutes), a second writer against a reader
waiting out the first, each side's bound on waiting, and the slot pools.

## 5. Lock order

Outermost first. "One" means never two of the class at once.

| Rank | Lock | Guards | Held together |
|---|---|---|---|
| 0 | World | shared mark, or exclusive | exclusive also holds every table |
| 1 | Table, by domain | the domain's capability slots | two, ascending (source and destination) |
| 1a | Interrupt line | as now | one |
| 2 | Holders, per object | the object's derivation tree, its count of receivers, its dying mark | one |
| 3 | Domain | address space, mappings, lifecycle, default fault handler, ceiling | one |
| 4 | Budget (built: rank 11, above every other, no index) | section 3.2 | one; nothing under it |
| 5–11 | Endpoint or notification, reply, link, thread, timer, run queue, console | as now (docs/ipc.md 4.13) | as now |

The console lock also guards the state of the serial port's open line
(`core/src/serial.rs`). A panic takes it no more than before: it writes past
it, and signals nothing.

`CONSOLE_WRITE` only tries the console lock, so that nothing is waited for with
the caller's table held, and a refused call is owed a signal on the serial
port's interrupt. No wake-up is lost: the caller records that it waits and then
tries the lock again; a holder releases and then reads the record; each has a
sequentially consistent fence between its two steps. If the holder's fence is
first, the second try sees the release; if the caller's is, the holder sees the
record. A second try that finds a new holder is the same case with that one
(`loom_services.rs`, `loom_a_refused_console_call_*`).

The holder does not signal. The log is written with the world lock, table
locks and an interrupt line's lock held, and the signal takes a line's lock,
rank 1a, then a notification's: below the console's. So the holder only notes
that a signal is owed, and `Scheduler::console_signal` makes it with nothing
held. Every core calls it at the top of each turn of its loop, which every
system call, interrupt and step of a teardown returns through before the core
runs a program; and once more before it sleeps, for what it logged since, as
when it ends a stuck program. So the signal waits at most for the rest of the
call that held the lock. Whichever core takes the note up may make the signal.

Of row 3, the memory half is built: each domain's address space, regions and
charge have their own lock, rank `DOMAIN`, which `REGION_MAP`, `REGION_UNMAP`
and most region faults take with the world shared
(`docs/design-fault-locking.md`). The list of threads waiting for a region's
pager has a lock of rank `WAITERS`, after a link and before a thread.

Most held at once by a shared call: two tables, holders, domain, budget (5); on
the IPC path with capabilities, two tables, then object, reply, link, thread,
timer and run queue (about 9). The exclusive mode still holds a table for each
domain; when the 16-domain limit goes, it should stop the IPC path through the
world mark instead of through the tables. The rank checker in `sync.rs` gains
the new classes, enforces "one", and its depth of 32 can come down.

## 6. The derivation tree, revocation and teardown

### 6.1 Why not leave them behind one lock

The option put to the owner: split budgets, address spaces and tables, and keep
one lock for rare far-reaching operations, revocation and teardown. Two
objections:

- **Teardown is not rare.** It is how every sandbox ends (ARCHITECTURE.md
  section 6: "the common case"), and the workload is many short-lived
  sandboxes. Session revocation happens at every disconnect. If these are the
  exclusive operations, sandbox churn on one core stops allocation on all of
  them, and the 64-core scaling target is lost to the one remaining lock.
- **It has to exclude the ordinary calls somehow.** Either they all take it
  shared, which is the world lock above, or they do not, and it protects
  nothing.

So the world lock is the owner's option in its workable form, and the proposal
is to use it as the way there, not as the end.

### 6.2 Holders: the tree, one object at a time

Every capability in a derivation tree names the same object as its parent
(`check_tree` asserts it). So the tree is a forest with no link from one
object's capabilities to another's, and it can be locked an object at a time.

- Each object gets a **holders lock** and a root. Capabilities with no parent
  hang from the object's root, so every capability to an object is reachable
  from the object: no sweep of every table to find them.
- Every mapping becomes a node under the capability it was mapped through.
  (Built another way in docs/limits.md 4.4 step 2, under the world lock: a
  mapping is a record on a ring whose head belongs to the capability's node,
  and nothing scans. The rings are what a per-domain lock would guard.)
- The count of capabilities with `RECEIVE` on an endpoint moves under the
  endpoint's holders lock.
- Nodes are claimed from their pool with an atomic bitmap, like frames.

| Operation | Takes |
|---|---|
| A new capability to a new object (`ALLOCATE`, `CREATE`, `SPLIT`) | own table; the node hangs from a root nobody else can reach yet |
| `DERIVE`, `DELETE` | own table, then holders of the object. `DELETE` relinks children in the tree only, 128 a hold; it touches no other table |
| Transfer in a message, `DOMAIN_GIVE` | both tables ascending, then holders, one object at a time |
| `REVOKE`, per leaf | below |

Barrelfish, which shares nothing between cores, marks each capability with
whether it has relations on other cores, so that operations on a capability
without any stay local. The rule above is the same idea: an operation is as
wide as the capability's relations, not as the system.

**`REVOKE`** finds a leaf under the holders lock, but must take the leaf's table
first. So: under the holders lock, mark the leaf *condemned* and read where it
is; let go; take that table, then the holders lock; delete the leaf if it is
still the one marked. A condemned capability cannot be moved, derived from, sent
or mapped (`GONE`), which is "reached by the revocation" in the owner's decision
1 of docs/revocation.md, a moment earlier. One retry at most, so a holder that
keeps moving a capability cannot outrun the walk; today that is "an argument,
not a proof". Deleting the leaf then takes its domain's lock to unmap, and the
shootdown, with the holders lock held: only users of that one object wait.

**An IPC call with capabilities** learns the receiver only under the endpoint's
lock, after the tables in rank order. It uses the path's existing `RETRY`: let
go before changing anything, take both tables, check the same receiver still
waits. After two failures it goes exclusive.

### 6.3 Teardown

A `DESTROY` step, shared:

1. The budget's lock: pick what is left (deepest budget first), let go.
2. For an object: its holders lock, mark it dying (no new capability or
   mapping: `GONE`). Then for each node, as `REVOKE` does: the holder's table,
   then holders; rewrite the capability to a dead one and unlink the node; for
   a mapping node, the domain's lock, unmap, one shootdown.
3. When no node is left, the last reference goes, and the budget's lock refunds
   it.

A domain's end is local in the same way: its threads (the thread locks, as
now), its table, each capability's object through holders, its domain lock.
Other domains' calls that reach into it (`MAP_INTO`, `DOMAIN_GIVE`,
`THREAD_CREATE`) take its table or domain lock and see that it is ending.

One visible change: today a dead capability keeps its place in the tree. With
the tree owned by the object, which is gone, a dead capability stands alone, so
`REVOKE` of a dead capability no longer deletes dead copies made from it; their
holders delete them (question 3).

## 7. Faults

Delivery is an IPC send by the kernel: the thread's own handler (thread lock)
or its domain's (domain lock), then the endpoint, in rank order. What an answer
asks for (end a thread or domain) is noted per core, not in `Global`, and done
after the object locks are let go, as now.

"Can anyone still answer this fault?" becomes local: the holders of the
handler's endpoint with `RECEIVE`, read under its holders lock, and the state of
their threads. The remaining case, a ring of faulted handlers waiting on each
other, crosses objects; it is found by the search as it is today, in the
exclusive mode, and only when a faulted thread exists and the local check could
not decide.

## 8. Real time

Kernel code runs with interrupts masked, so a lock holder is never preempted by
another thread and there is no unbounded priority inversion. What exists is a
bounded one: ticket locks serve in order of arrival, whatever the priority, so
an acquisition waits at most *(contenders − 1) × the longest hold of that lock*,
and interrupts stay masked meanwhile. Today the contenders are every core and
the hold is the longest slow call. After:

| Lock | Contenders | Longest hold |
|---|---|---|
| Table | cores running the domain, and those sending it capabilities or revoking from it | a search of the table (64 slots) |
| Holders | cores using that object's capabilities | one leaf: at most 512 pages unmapped and a shootdown, at any size of mapping (docs/limits.md 4.4 step 3) |
| Domain | cores mapping into, or unmapping from, that domain | 512 pages, at any size of mapping |
| Budget | cores charging that budget | constant |
| World, shared | exclusive holders | one exclusive hold: the rows of docs/realtime.md that stay exclusive |

So a real-time domain with its own budget, mapped into by nobody, shares
nothing with the rest but the world lock, whose exclusive users are few and
listed. The admission test (stage 4 of docs/realtime.md) gains a blocking term
from this table. The long holds of docs/realtime.md marked "remains" (a
domain's end, large mappings, the console) are not shortened by this design,
but they stop holding up cores that do not touch the same domain.

Under a hypervisor a preempted virtual core stalls a ticket lock's queue
(`sync.rs` says so). Fewer contenders a lock makes that rarer, not impossible;
pinning virtual cores is the remedy.

## 9. No core limit

The cap is a constant, 8 (`MAX_CORES` in each architecture), with 64-bit masks
behind it. What has to change:

| Today | Becomes |
|---|---|
| `MAX_CORES = 8`; static arrays a core (stacks, GDT and TSS, GIC tables, pending interrupts, run queues, timers, metrics) | one block a core, allocated from the kernel pool at boot from the count the device tree or ACPI gives, cache-line aligned, found through the core's register (`TPIDR_EL1`, `GS`) |
| `u64` masks of cores (`Shootdown`, idle, the rank checker's 64) | a set of cores: an array of words sized at boot; loops visit set bits only |
| The window table: one page, 2 slots a core, so 256 cores | a table page for each 256 cores |
| `Context.core: u8`; metrics `CORES = 8` | wider; sized at boot |

Costs that grow with cores and are accepted: an exclusive entry reads a flag a
core; a shootdown interrupts the cores running one domain. The per-core bitmap
cursors want at least one 2 MiB group a core, true of any machine with that many
cores.

**Built in stage 0.** What there is one of per core is made at boot from the
kernel pool (`kernel/src/percore.rs`: a region of the kernel's addresses of its
own, with an unmapped page below each stack), and the pool is made larger by
256 KiB a core. A core finds its number in `TPIDR_EL1` on Arm, and as the limit
of a descriptor of its own GDT (`lsl`) on x86-64. A core set is a slice of words.
The limits that remain are the hardware's:

- **GICv2** reaches 8 cores; the kernel runs 8 and says so. GICv3 (already
  supported) has no such limit, but its software interrupts name a core by 4
  bits within a cluster, so a core with affinity level 0 of 16 or more is not
  started. QEMU's `virt` allows 123 cores with one redistributor region and 512
  with two.
- **x86-64**: APIC ids past 254 need x2APIC, which the kernel turns on. Device
  interrupts are routed with 8-bit destinations (no interrupt remapping), so a
  core with a larger id takes none. Untested: QEMU needs an emulated IOMMU past
  255 cores.
- Without ACPI the cores are counted as they arrive, and the pool is not made
  larger for them.
- **Still fixed**: 16 domains, 64 threads and 64 slots a domain (32 until ABI 4.5), which limit
  what can be run on many cores; `Shootdown` and the run queues no longer
  assume one word of cores.

## 10. Measuring, before and after

docs/metrics.md lists "global-lock hold time and waits" as not built. Build it
first, for every lock class:

- **Counters, per core, per class**: acquisitions; contended ones (the ticket
  was not being served when taken); and log2 histograms of wait and hold time.
  Written to the core's own slots, as the counters are now. For the world lock,
  also by call number.
- **A `scale` program in the matrix**, run on 1, 2, 4, 8 and more cores,
  reporting operations a second a core against one core:
  1. each core in its own domain and budget: `ALLOCATE` 16 and 512 pages,
     `MAP`, `DELETE`;
  2. the same with all threads in one domain and budget;
  3. churn: create a domain, give it a budget and memory, start it, `DESTROY`
     it;
  4. sessions: derive, send, revoke;
  5. the IPC round trip and the latency test of docs/realtime.md beside each,
     which must not get worse.
- **Cache-line sharing** cannot be seen directly in a guest. Compare instead:
  a build switch for shared against per-core cursors, and for padded against
  unpadded locks, on the same runs.

**Built in stage 0**: the counters for the global lock only (there is no other
lock that all cores share), by call, fault and step of teardown, and printed by
the kernel at the end; `user/src/bin/scale.rs`, in a kernel built with the
`scale` feature, which runs each case on 1, 2, 4 and 8 cores in one boot, a
worker pinned to each, with the latency and round-trip observer on core 0. The
`ALLOCATE` cases are also in the matrix (`*-scale`). Churn stops at 6 cores,
for the 16 domains.

The "before" run is also the test of whether to go on. If, on the target
workloads at the core counts that matter, the global lock is held a small part
of the time, the later stages buy little; seL4's authors measured exactly that
for their kernel and kept one lock. Nacre's slow calls are much longer than
seL4's (zeroing, mapping, teardown), which is why the same result is not
expected, but it is a measurement, not an assumption. Apple hosts give at most
the host's cores and noisy timing (docs/realtime.md "Latency"); the 64-core
figure in ARCHITECTURE.md section 15 needs a KVM host (question 5).

### Before (stage 0, 2026-12-14)

Debug kernel, `scale` on QEMU 11.1.4 with HVF (`arm-hvf-8-scale`: GICv3, 8
virtual cores, 512 MiB) on an Apple M4 (4 performance and 6 efficiency cores),
macOS. The host was not idle: load average 8 to 10, three other `node`
processes taking about 320% of a core between them. Medians of three runs of
200 ms a case. Operations a second **a core**, and what that is of one core's:

| Case | 1 core | 2 | 4 | 8 |
|---|---|---|---|---|
| `ALLOCATE` 16 pages and `DELETE`, own domain | 11294 | 5738 (50%) | 2605 (23%) | 567 (5%) |
| `ALLOCATE` 512 pages and `DELETE`, own domain | 726 | 392 (53%) | 168 (23%) | 27 (3%) |
| `DERIVE`, `MAP`, `DELETE`, own domain | 11984 | 6700 (55%) | 2674 (22%) | 353 (2%) |
| `ALLOCATE` 16 pages, one domain and budget | 11658 | 5751 (49%) | 2513 (21%) | 657 (5%) |
| `ALLOCATE` 512 pages, one domain | 699 | 382 (54%) | 169 (24%) | 26 (3%) |
| `DERIVE`, `MAP`, `DELETE`, one domain | 12056 | 6213 (51%) | 2571 (21%) | 342 (2%) |
| Split a budget, start a domain, `DESTROY` | 689 | 326 (47%) | 131 (19%) | 47 at 6 cores (6%) |
| `DERIVE`, `SEND`, `REVOKE` a session | 6653 | 3833 (57%) | 1594 (23%) | 229 (3%) |
| IPC round trip (same core, no global lock) | 58118 | 52765 (90%) | 47017 (80%) | 32087 (55%) |

The observer on core 0, above the workers (median of the runs' averages):
woken late 35 to 40 us with one worker and 1.3 to 1.8 ms with eight (at worst
25 ms; 1.3 ms and 19 ms in the churn case's six), and its round trip 14 to 17 us
with one worker, 100 to 145 us with eight in every case that takes the global
lock, against 43 us when the workers only do IPC.

The global lock, summed over one whole run (about 8 s of measurement): held
about 5.7 s in all, of which `DELETE` 2.2 s, a step of teardown or revocation
1.5 s, `ALLOCATE` 0.7 s, `MAP`, `DERIVE`, `DESTROY` and `REVOKE` about 0.25 to
0.3 s each; waits for it summed over the cores, about 17 s, of which teardown
4.8 s, `DELETE` 4.6 s, `ALLOCATE` 2.3 s and `DERIVE` 2.2 s. 99th percentiles:
holds under 262 us (`DESTROY` 4 ms), waits under 2 ms (`DESTROY` and faults
under 8 ms).

So the lock is held most of the time under these loads, and every case but IPC
does less work in total on eight cores than on one. The figures at eight cores
are the least reliable: the machine has four fast cores, other programs ran, and
a preempted virtual core stalls the ticket lock's queue (section 8). The
stages that follow are compared against this table, on the same machine.

### After stage 1 (2026-12-14)

The same machine, host and build as above, with the kernels before and after
stage 1 run alternately, five runs each, medians. The host's load average was 5
to 8 throughout, from other programs. The figures differ from the stage 0 table
(the host was quieter), so compare the two columns here, not the tables.
Operations a second a core, before / after:

| Case | 1 core | 2 | 4 | 8 |
|---|---|---|---|---|
| `ALLOCATE` 16 pages and `DELETE`, own domain | 19350 / 18217 | 10489 / 11759 | 4658 / 5365 | 1491 / 1638 |
| `ALLOCATE` 512 pages and `DELETE`, own domain | 1385 / 1586 | 732 / 1442 | 303 / 833 | 85 / 233 |
| `DERIVE`, `MAP`, `DELETE`, own domain | 20113 / 20154 | 11477 / 11539 | 5531 / 5319 | 1584 / 1613 |
| `ALLOCATE` 16 pages, one domain and budget | 19470 / 18019 | 10552 / 11655 | 4949 / 5405 | 1378 / 1575 |
| `ALLOCATE` 512 pages, one domain | 1348 / 1602 | 735 / 1474 | 308 / 806 | 90 / 222 |
| `DERIVE`, `MAP`, `DELETE`, one domain | 20220 / 20065 | 11134 / 11045 | 4954 / 4787 | 1297 / 1244 |
| Split a budget, start a domain, `DESTROY` | 1117 / 981 | 584 / 586 | 254 / 251 | 123 / 121 at 6 cores |
| `DERIVE`, `SEND`, `REVOKE` a session | 11415 / 11421 | 6614 / 6478 | 2981 / 3070 | 868 / 899 |
| IPC round trip (same core) | 94326 / 93912 | 93366 / 93401 | 87169 / 88296 | 54347 / 54463 |

The observer on core 0: its round trip beside the `ALLOCATE` cases at 2, 4 and
8 workers went from 37, 69 and 82 us to 20, 44 and 56 us (16 pages) and from 34,
65 and 91 us to 12, 24 and 34 us (512 pages); beside IPC workers it is 9.2 to
19 us before and after. How late it wakes did not change beyond the noise,
except beside 512-page allocations on 8 workers (223 to 92 us).

- 512 pages: about twice the work on 2 cores, 2.6 times on 4 and 8, and more
  on one core too. Still 13% of one core's rate on 8: each chunk takes the
  global lock once to record.
- 16 pages: 10% more on 2 to 8 cores, and **6 to 7% less on one**, the cost of
  a second hold of the lock (with its 16 table locks) for a call that had one.
  The lock is still the bound; stage 3 takes `ALLOCATE` off it ("After stage 3").
- The churn case on one core is noisy (one run in five far lower in each
  kernel); its other figures are unchanged.
- The global lock, summed over a run: held 6.3 s before and 5.9 s after, waited
  for 16.4 s and 15.2 s. `ALLOCATE`'s holds are more and shorter (p50 under
  32 us before, under 8 us after); its later steps were counted as "teardown
  work" before and as `ALLOCATE` now.

### After stage 2 (2026-12-14)

The same machine and build as above, the kernels of 99e5cb4 (stage 1) and of
stage 2 run alternately, five runs each, medians. The "after" kernel also has
what master had gained since (none of it on these paths). Other work kept the
host busy, more at the start (load average 3 to 5 while these ran, after a spell
above 30). Operations a second a core, before / after:

| Case | 1 core | 2 | 4 | 8 |
|---|---|---|---|---|
| `ALLOCATE` 16 pages and `DELETE`, own domain | 18010 / 18573 | 11493 / 12112 | 4613 / 6058 | 1677 / 1651 |
| `ALLOCATE` 512 pages and `DELETE`, own domain | 1534 / 1678 | 1466 / 1517 | 744 / 863 | 223 / 223 |
| `DERIVE`, `MAP`, `DELETE`, own domain | 20022 / 20246 | 11622 / 11606 | 4436 / 4556 | 1556 / 1577 |
| `ALLOCATE` 16 pages, one domain and budget | 17938 / 18666 | 11643 / 11886 | 4764 / 5863 | 1525 / 1616 |
| `ALLOCATE` 512 pages, one domain | 1602 / 1692 | 1472 / 1534 | 684 / 766 | 216 / 234 |
| `DERIVE`, `MAP`, `DELETE`, one domain | 19885 / 20163 | 10870 / 11160 | 3853 / 4819 | 1101 / 1247 |
| Split a budget, start a domain, `DESTROY` | 1078 / 1094 | 582 / 593 | 221 / 243 | 110 / 122 at 6 cores |
| `DERIVE`, `SEND`, `REVOKE` a session | 11519 / 11557 | 6604 / 6554 | 3232 / 3156 | 907 / 877 |
| IPC round trip (same core) | 94247 / 94784 | 94178 / 95522 | 91094 / 93400 | 56828 / 56977 |

No change that can be told from the host's noise, which is what the stage
promised: every call still enters exclusively. An entry now also reads each
core's mark, eight lines here that nobody writes. Where "after" looks better
(4 cores) some "before" runs were far below their own median; it is not claimed
as a gain. The observer's round trip on core 0 (9.1 to 9.4 us beside one
worker, 9.1 to 19 us beside IPC workers) and how late it woke are unchanged
within the noise. The global lock over a run: held 5.9 s before and after,
waited for 15.2 s before and after.

### After stage 3 (2026-12-15)

The same machine (QEMU with HVF, 8 cores, debug kernels, 200 ms a case), the
kernel of master (5934a27, stage 2 and what followed it) and the kernel of this
stage run alternately, five runs each, medians; the host's load average was 2 to
5 from other programs. Operations a second a core, before / after:

| Case | 1 core | 2 | 4 | 8 |
|---|---|---|---|---|
| `ALLOCATE` 16 pages and `DELETE`, own domain | 18687 / 22704 | 12088 / 14813 | 5977 / 8086 | 1694 / 2256 |
| `ALLOCATE` 512 pages and `DELETE`, own domain | 1676 / 2584 | 1527 / 2278 | 867 / 1755 | 226 / 694 |
| `DERIVE`, `MAP`, `DELETE`, own domain | 20518 / 19826 | 11885 / 11432 | 5491 / 5669 | 1633 / 1570 |
| `ALLOCATE` 16 pages, one domain and budget | 18417 / 22527 | 11989 / 14683 | 5895 / 7576 | 1623 / 2003 |
| `ALLOCATE` 512 pages, one domain | 1710 / 2560 | 1532 / 2262 | 886 / 1649 | 238 / 677 |
| `DERIVE`, `MAP`, `DELETE`, one domain | 20540 / 20112 | 11358 / 11007 | 5007 / 4976 | 1295 / 1263 |
| Split a budget, start a domain, `DESTROY` | 1113 / 1054 | 600 / 561 | 269 / 247 | 124 / 115 at 6 cores |
| `DERIVE`, `SEND`, `REVOKE` a session | 11713 / 11600 | 6661 / 6520 | 3257 / 2944 | 899 / 909 |
| IPC round trip (same core) | 97661 / 95656 | 95825 / 94656 | 91963 / 92095 | 57173 / 57410 |

The ranges of the five runs do not overlap for the `ALLOCATE` cases, except 16
pages in an own domain on 4 and 8 cores (4949 to 6187 before and 5133 to 8390
after; 1450 to 1716 and 1215 to 2301).

- **`ALLOCATE`, 512 pages**: 1.5 times the work on one core, 1.5 on 2, 1.9 to
  2.0 on 4, and 2.8 to 2.9 on 8. At 8 cores that is 30% of one core's rate (it was
  13%): the chunks' records no longer queue for the exclusive lock.
- **`ALLOCATE`, 16 pages**: 21 to 23% more on one and two cores, 29 to 35% on
  four, 23 to 33% on eight. More on one core than the lock's waits explain; a
  call no longer takes the 16 tables, only its own, which is the likely reason
  (not separated).
- **The calls that still enter exclusively**: `DERIVE`, `MAP`, `DELETE` is 2 to
  4% lower at 1 and 2 cores, within the runs' spread at 4 and 8; the churn case
  (`SPLIT`, `DOMAIN_CREATE`, `DESTROY`) 5 to 8% lower at every core count, with the
  runs' ranges apart; the session case 1 to 2% lower at 1 and 2 cores, noisier
  above. None of these calls was converted. What changed on their paths is an
  atomic reference count and an atomic tree node for a plain count, a lock
  taken on every object removal, and a pool frame number for a directory lookup;
  the exclusive call's own hold also waits for shared sections now. I have not
  separated these; the cost is a few per cent, and it is what stage 3 charges the
  calls it did not convert.
- **IPC round trip**: unchanged within the runs' spread (-2.1% to +0.4%). It
  takes no world lock and no budget lock.
- The observer on core 0 (docs/realtime.md): its round trip beside `ALLOCATE`
  of 512 pages at 4 workers went from 23 to 12 us, and beside 16 pages at 8
  workers it went from 52 to 76 us (it was 50 to 71 in the one-domain case):
  the workers are doing a third more `ALLOCATE`s, and the lock they leave is one
  that the observer's own calls, which go through it exclusively when they
  `DELETE`, wait for. How late it wakes did not get worse beyond the noise
  (8 workers: 192 to 248 us beside 16-page allocations, 117 to 53 us beside
  512-page ones).
- The global lock, exclusive, summed over a run: held 5.9 s before and 4.8 s
  after, waited for 15.2 s and 10.4 s. Shared entries over a run (median of the
  five): 340 thousand, of which 75 thousand waited for an exclusive holder, 2.7
  s waiting in all, held 0.62 s in all (p50 under 2 us, p99 under 16 us);
  103 thousand budget-lock holds, none of which waited, 37 ms in all (p99
  under 2 us).

### After ABI 2.0 and handles (2026-12-15)

The same machine and method (QEMU with HVF, 8 cores, debug kernels, 200 ms a
case), the kernel of e656857 (master when this work began) and the kernel of
the two commits (caller-named slots, handles and generations) run alternately,
five runs each, medians; the host's load average was 3 to 9 while these ran (an
earlier set of runs at 17 to 21 is not used: its 8-core cases swung by a factor
of thirty in the same kernel). Operations a second a core, before / after:

| Case | 1 core | 2 | 4 | 8 |
|---|---|---|---|---|
| `ALLOCATE` 16 pages and `DELETE`, own domain | 23253 / 22841 | 15640 / 14939 | 8468 / 8223 | 2239 / 2210 |
| `ALLOCATE` 512 pages and `DELETE`, own domain | 2719 / 2608 | 2408 / 2238 | 1806 / 1580 | 720 / 703 |
| `DERIVE`, `MAP`, `DELETE`, own domain | 20089 / 19530 | 11599 / 11318 | 5711 / 5607 | 1572 / 1560 |
| `ALLOCATE` 16 pages, one domain and budget | 22690 / 22607 | 14821 / 14540 | 7820 / 7645 | 2018 / 2007 |
| `ALLOCATE` 512 pages, one domain | 2643 / 2688 | 2357 / 2367 | 1786 / 1789 | 688 / 676 |
| `DERIVE`, `MAP`, `DELETE`, one domain | 20244 / 19719 | 11025 / 10817 | 5067 / 4934 | 1251 / 1226 |
| Split a budget, start a domain, `DESTROY` | 1038 / 938 | 567 / 503 | 248 / 226 | 116 / 103 at 6 cores |
| `DERIVE`, `SEND`, `REVOKE` a session | 11716 / 10520 | 6603 / 6063 | 3264 / 3001 | 906 / 818 |
| IPC round trip (same core) | 96088 / 97253 | 95422 / 95106 | 94350 / 93602 | 58237 / 58345 |

- **IPC round trip**: unchanged, +1.2% to -0.8% across the core counts, inside
  the runs' spread. The scheduler's own cost of one round trip, with no
  machine around it (`cargo bench -p nacre-core --features fake --bench
  ipc_round_trip`, six runs each alternately, best of seven samples each): 229.3
  ns before (227.4 to 239.2) and 231.9 ns after (228.8 to 233.4), +1.1%. The
  fast path takes no table search before or after and looks no object up, so
  the generation check is not on it. What a program now does around a call (the
  library names a receive window and gives back the slots nothing landed in)
  is in the QEMU figure, and does not show.
- **`ALLOCATE`, `DERIVE`/`MAP`/`DELETE`**: 0 to 5% lower in the medians, except
  `ALLOCATE` of 512 pages in an own domain at 2 and 4 cores (7% and 12% lower in
  the median, 1% and 2% lower in the best of five, so mostly the spread of a
  case whose medians differ between runs by that much). Each now has the
  destination slot to check, and `DELETE` and the release path look an id up
  once more (`reclaim`, then the release itself) with a generation compare.
- **The calls that were not converted** and the programs that call them cost
  more: the churn case (`SPLIT`, `DOMAIN_CREATE`, `DESTROY`) is 9 to 11% lower
  at every core count, and the session case 9 to 10% (a send that carries a
  capability now also has the receiver name the slot, and the benchmark's
  server gives the slot back with a `DELETE`, one more call a round, which the
  old one did not make). Neither is separated between the kernel's added
  checks, the library's work around the calls (`user::slots`), and the
  programs' extra calls; I have not run the kernel of the first commit alone
  with the old program, which does not exist (the ABI changed).
- The first set of runs of this comparison, taken under the load average of 17
  to 21, put the IPC round trip at 3 to 4% lower on one and two cores, with a server
  that named a receive window on every call; the benchmark's server now names
  one only in the sessions case. The likely cause is the library work per
  call (not isolated) (a bitmap compare-and-swap in each of `take_run` and
  `release`), and a program that wants no capabilities passes 0 and pays none.

## 11. Verifying

- **Rank checker**: the new classes, "one at a time", and a lower depth. Every
  host test and the debug kernel then check every path they run.
- **Loom**, small models, one mechanism each: the summary-bit protocol (free
  against the claim that empties a word); the batch claim; the world lock
  (shared entry against exclusive, and fairness); charge against `DESTROY`
  (the dying flag and the budget lock); condemn against move, derive and send;
  teardown of an object against `DELETE` by a holder; two `ALLOCATE`s on one
  budget (nothing lost or charged twice). `blocking_locks` keeps models of code
  under locks small.
- **Property tests**: each converted call keeps its exclusive form behind a
  test switch, as the fast path has `set_fast_path`. Random call sequences run
  both ways must give the same answers and state. On several fake cores, random
  schedules at step boundaries must keep the invariants: `check_waits`, the
  tree check, `left == total` after teardown, the free-frame count.
- **Fuzzers**: the system-call fuzzer's input also picks which core steps next,
  so interleavings are found, kept in the corpus and replayed.
- **Miri**: the unsafe parts (the bitmap, the lock, the per-core blocks), and
  host tests with real threads under many seeds for data races. It is slow, so
  small configurations only.
- **Kani** on the bitmap's index and summary arithmetic (ARCHITECTURE.md
  section 14).
- **The matrix**: `scale` on a debug kernel, which checks ranks on hardware.

## 12. What others do

| System | What it does | Taken or not |
|---|---|---|
| **seL4** | One big kernel lock for its multicore kernel (a CLH queue lock). Its authors argue a big lock is fine for a microkernel with short calls on closely coupled cores, and found fine-grained locking ahead only under extreme load. The project says the big-lock kernel "is not meant to scale to many cores" and plans a multikernel, one kernel image a core, whose verification is in progress. Long operations poll for interrupts at preemption points and restart. | Preemption points: already here (`After::Work`). The big lock: not taken, because Nacre's slow calls are long and its target is 64 cores; section 10 tests that reasoning. |
| **QNX 8** | Its vendor says 7.1 had a "single kernel lock" and 8.0 has "finer grain locking", scaling "near linear" on 2 to 64 cores. The migration notes say the 8.0 kernel "is now superlocked by default". How the locking works is not published **(unverified beyond the vendor's pages)**. | Evidence that a real-time microkernel made this move at this core count; no mechanism to copy. |
| **Linux** | Per-CPU page lists in front of a lock per zone, refilled in batches. Memory cgroups charge from a per-CPU stock, 64 pages a batch. Page faults take a lock per mapping (VMA) where they once took the whole address space's. Queue spin locks replaced ticket locks. The real-time kernel turns most spin locks into sleeping locks with priority inheritance and keeps a "raw" spinning kind. | Batching and per-core starting points (3.3). Not per-CPU lists (3.4), not the stock (3.2), not sleeping locks: the kernel never sleeps. Queue locks: later if measured (3.7). |
| **Zircon** | Its physical allocator kept free pages in lists under one lock in the source snapshots found; a per-CPU page cache library exists, details not read **(unverified)**. A lock validator tracks the order of lock classes at run time, off by default. Per-process handle-table locking was not checked **(unverified)**. | The validator is what the rank checker already is. |
| **Barrelfish** | A kernel a core, sharing nothing; capabilities are partitioned by core and flagged with whether they have copies, ancestors or descendants on other cores, so local operations stay local; operations across cores lock the capability and run a protocol through user-level monitors (whether that is a two-phase commit was not confirmed in what was read **(unverified)**). | "As wide as its relations" (6.2). Not the multikernel: ARCHITECTURE.md section 5 already weighed it. |

Sources, read 2026-12-14:

- seL4: <https://sel4.systems/About/FAQ.html>; Peters et al., "For a
  microkernel, a big lock is fine", APSys 2015 (abstract only),
  <https://www.trustworthy.systems/publications/nictaabstracts/Peters_DEH_15.abstract>;
  Elphinstone et al., "An Evaluation of Coarse-Grained Locking for Multicore
  Microkernels", <https://arxiv.org/abs/1609.08372>; the CLH lock,
  <https://arxiv.org/abs/2407.20559> (search summary only); preemption points,
  <https://lists.sel4.systems/hyperkitty/list/devel@sel4.systems/thread/SLX75KFHL2MONFNLUFWOKJT6J25I4ISF>.
- QNX: <https://qnx.software/en/software/products-and-solutions/qnx-software-development-platform>;
  <https://qnx.com/developers/docs/8.0/com.qnx.doc.qnxsdp.migration/topic/kernel.html>.
- Linux: <https://docs.kernel.org/mm/physical_memory.html>;
  <https://docs.kernel.org/mm/process_addrs.html>;
  <https://docs.kernel.org/locking/locktypes.html>; queue spin locks,
  <https://lwn.net/Articles/590243/>; the cgroup stock, from kernel mailing-list
  posts, <https://lore.kernel.org/lkml/20220822001737.4120417-1-shakeelb@google.com/>
  (search summary only).
- Zircon: <https://fuchsia.dev/fuchsia-src/concepts/kernel/lockdep>;
  `zircon/kernel/vm/pmm_node.cc` and `zircon/kernel/lib/page_cache` at
  <https://fuchsia.googlesource.com/fuchsia/> (search snippets and a directory
  listing only; the files would not load).
- Barrelfish: Technical Note 013, "Capability Management in Barrelfish",
  <https://barrelfish.org/publications/TN-013-CapabilityManagement.pdf>
  (chapters 2 to 5 read).

## 13. Build order

Every stage ends with the matrix passing and can ship alone. Stop after any
stage whose "after" numbers say the next is not worth it.

| Stage | What | Calls that leave the exclusive mode |
|---|---|---|
| 0 | Lock metrics, the `scale` program, the "before" numbers. No core limit: per-core blocks and core sets sized at boot (section 9). | none |
| 1 | **Built** (3.8, "After stage 1"). Zeroing outside the lock: an `ALLOCATE` step lets go of the global lock, claims and zeroes, takes it again to record. The lock-free bitmap with counts, per-core cursors and batch claims. | none; `ALLOCATE` holds the lock for microseconds less a chunk |
| 2 | **Built** (4.1, "After stage 2"). The world lock, every non-IPC call exclusive. Per-core capability ids and "current" call; atomic slot pools. | none: same behaviour, new mechanism |
| 3 | **Built** (3.9, "After stage 3"). Budget locks, atomic reference counts, object ids from frame numbers. | `ALLOCATE`, `CREATE`, `SPLIT` |
| 4 | Domain locks; one shootdown a hold. | `MAP`, `WRITE`'s copy, `DOMAIN_INFO`, `CONTEXT_SET`, `CONTEXT_BIND`, `DOMAIN_CEILING`, `THREAD_CREATE`, `THREAD_START`, `THREAD_STOP` |
| 5 | Holders locks, object roots, mappings as nodes, condemned capabilities. | `DERIVE`, `DELETE`, `MAP_INTO`, `DOMAIN_GIVE`, `FAULT_HANDLER`, IPC with capabilities, `REVOKE` |
| 6 | Teardown, domain end and fault delivery as shared steps. | `DESTROY`, `EXIT`, `DOMAIN_END`, `THREAD_EXIT`, `DOMAIN_CREATE`, faults |
| 7 | (moved to stage 0) | |

Stage 1 alone removes the largest single hold on the allocation path, and is a
small change. Stages 3 and 4 give the owner's option. Stages 5 and 6 are the
hard ones and are where section 6.1's argument has to be borne out by the churn
numbers. Stage 7 is independent of 3 to 6 and can go at any point after 2.

## 14. What each call takes, at the end

Every row also holds the world lock shared, except the last two. Locks are
listed in the order taken; "then" means nested.

| Call | Locks | Longest hold |
|---|---|---|
| `SEND`, `CALL`, `RECEIVE`, `REPLY`, `REPLY_RECEIVE`, `SIGNAL`, `WAIT`, no capabilities | as now: own table, then object, reply, link, thread, timer, run queue; no world mark | one message |
| The same with capabilities | both tables, then holders an object, then as above | one message and 4 capabilities |
| `CLOCK`, `VERSION`, `INTERRUPT_ACK` | as now | constant |
| `ALLOCATE` | own table; budget; nothing while zeroing; own table then budget | a table search |
| `CREATE`, `SPLIT` | own table then budget | a table search |
| `MAP` | own table, then holders, then own domain, then its budget | 512 pages |
| `MAP_INTO` | own table, then holders, then the target's domain, then its budget | 512 pages |
| `DERIVE` | own table, then holders | constant |
| `DELETE` | own table, then holders, then own domain (unmap, shootdown); the last reference: the owner's budget | 128 children relinked; 512 pages |
| `REVOKE`, per leaf | holders; then the leaf's table, holders, its domain | 512 pages, a shootdown |
| `DESTROY`, per step | budget; then as `REVOKE` for a node, or a domain's end | as today's step, for one domain |
| `EXIT`, `DOMAIN_END`, a fault that ends a domain | thread locks; the domain's table, then holders a capability, then its domain | as today (docs/realtime.md, "remains") |
| `DOMAIN_CREATE`, `THREAD_CREATE` | own table then budget; the new or target domain | a few pages zeroed, outside locks |
| `DOMAIN_GIVE` | both tables, then holders | constant |
| `THREAD_START`, `THREAD_STOP`, `THREAD_EXIT`, `CONTEXT_SET`, `CONTEXT_BIND`, `DOMAIN_CEILING`, `DOMAIN_INFO` | own table, then the domain, then thread and run queue as now | 64 threads |
| `FAULT_HANDLER` | own table, then holders of the endpoint, then the domain or thread | constant |
| A fault delivered | the thread or its domain, then the endpoint as a send | one message |
| `WRITE` | own domain for the copy; console alone for the output | 256 bytes copied; the port as now |
| `CONSOLE_WRITE` | own table, then console if free; no world | 16 bytes into the FIFO; neither the port nor the console lock is waited for. The table is held so that nothing goes out once a `REVOKE` has answered |
| `DEVICE_MEMORY`, `INTERRUPT_CREATE`, `PORTS_CREATE`, `INTERRUPT_BIND` | world, exclusive | as today |
| Boot, `end_all`, `end_if_stuck`, the stuck-fault search | world, exclusive | as today |

## 15. Not in this design

- A lock-free read path for a capability table. A server with threads on many
  cores takes its one table lock on every IPC call; that is today's behaviour
  and the first thing `scale` case 2 will show.
- NUMA. The per-core cursor is where a node preference would go.
- Shortening the holds docs/realtime.md marks "remains".
- Growing the fixed tables (16 domains, 64 slots, 64 threads). Section 5 notes
  the one place this design depends on them.

## 16. Decisions (owner, 2026-12-14)

These settle the questions of this note and override the text above where they
differ.

1. **The whole plan, stage by stage**, revocation and teardown included; each
   stage is decided on its measurements.
2. **Per-core page caches only if measured**: start with per-core cursors and
   batch claims.
3. **`REVOKE` of a dead capability no longer removes dead copies** in other
   programs; holders delete their own.
4. **No core limit at once**, not 64 first: per-core blocks and core sets are
   sized at boot in stage 0 (the work of stage 7). ARM beyond 8 cores still
   needs a GICv3 driver.
5. **Measure on the development machine now**, and on a rented many-core Arm
   server once before stage 5.

### L2 step 3 of docs/limits.md: what it adds to the locks (2026-12-15)

No lock is added and no rank changes. Stages 4 and later of this plan are
still not built (owner decision 5).

- **The budget's lock** now also guards the budget's list of memory **being
  freed**: one word in the budget (the last tree) and three words in each
  listed tree's root. Linking a tree in is constant, allocates nothing, and
  is done by whoever drops the last reference to a large memory object or
  gives up a half-made one, in a shared section (`ALLOCATE`) or an exclusive
  hold. The kernel's own lock guards the same list for memory no budget paid
  for.
- **Freeing from a list** (`Objects::free_step`) is done only under the world
  lock held exclusively. It reads the first tree under the budget's lock,
  frees at most 512 pages from the tree's end with no budget lock held, and
  takes the lock again to unlink an emptied tree; then it refunds. Frames are
  free before the budget is told so, as for every refund (3.9).
- **`MAP`, `MAP_INTO`, `DELETE` and the rest stay exclusive**, and are now
  several holds for a large object, the thread a `Work` between them as a
  `DESTROY` is. What is kept between holds is in the mapping's record (how
  many pages are mapped, and the thread that is mapping), in the list, and
  in the thread: nothing a later stage's per-domain or per-object lock would
  have to hold across a preemption. When `MAP` moves under a domain lock
  (stage 4) each hold of that lock is one of these steps, 512 pages.
- **`ALLOCATE` that reclaims.** A shared `ALLOCATE` that its budget cannot
  pay, when the budget has a list, leaves the shared section, frees the
  list in exclusive holds (`Work::Reclaim`), and tries once more, shared.
- Loom models of the new pairs: `loom_a_map_in_steps_racing_*`,
  `loom_a_map_into_in_steps_racing_*`, `loom_the_steps_that_free_an_object_*`
  (`core/src/loom_tests.rs`).

### After stage L1 of docs/limits.md (2026-12-15)

Kernel memory grows from sandbox memory and budgets count pages only; the
measurement is in `docs/limits.md` section 3 ("Measured at L1"): the host IPC
bench 230.2 against 231.4 ns a round trip (medians of 5, alternating), and
`scale` runs on a busy host too noisy to show any difference (every case,
IPC included, moved the same way at one core).

## 17. Open items

### 17.1 An emptied leaf table is freed while other cores may still have the domain's root loaded (review 2026-12-19, item 3; recorded, not fixed)

`AddressSpace` frees a leaf table that an unmap emptied (`space.rs`, the
region unmap of `REGION_UNMAP` through `regions.rs` 664-670, and
`free_empty_tables`) once its parent entry is cleared and the domain has been
shot down: "no core can reach them now". The shootdown waits only for cores
**in a program** of the domain (`Shootdown::shootdown`). A core that came into
the kernel from that domain keeps its root loaded (`Core::loaded`) until it
runs another domain or sleeps, and forgets the domain's translations only at
its next `enter` (the flush bit). Only the core making the call drops the root
it is freeing under (`H::deactivate_paging` when `current == Some(target)`).

So while such a core is in the kernel, its walk caches may still hold the
cleared parent entry, and a speculative walk of a user address through them
can read the freed frame, which may already be someone else's table or data.
What that costs: at least translations formed from another object's bytes,
used only speculatively, and flushed before the core returns to the program
(an exposure for `docs/speculation.md`). Whether a walk may also set an
accessed bit in what it takes for an entry, a write to the reused frame, is
**unverified** for both architectures and is the question to settle first.

Ways out, none chosen: wait in the shootdown also for cores in the kernel
with the domain loaded (`running_set` already says which; they would have to
leave the root at a point where they hold nothing a shooter can hold, as in
3.6); or defer freeing an emptied table until every core in the domain's
running set has passed an `enter` or a switch of root (an epoch, as the
kernel's own unmaps keep with `KernelUnmaps`).
