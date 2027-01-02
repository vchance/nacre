# A linked derivation tree

Status: accepted by the owner, 2026-12-14. Implements the owner's decision of 2026-12-13
(ARCHITECTURE.md section 6): the derivation tree is stored linked, so that
revocation costs the size of the subtree, is charged to the revoker and can be
preempted.

## 1. Today

Each capability records the id of its parent. `REVOKE` searches every table
for a descendant, walking each candidate's parent chain by searching every
table again, deletes it, and starts over. The cost grows with the whole
system, not with what is revoked, and runs under the global lock without a
break. `DELETE` gives a capability's children to its parent.

## 2. Structure

Every capability node has `parent`, `first child`, `next sibling` and
`previous sibling` links, each naming a node by where it is (table and slot),
not by searching for an id. Nodes are table slots, plus the few the kernel
holds for a program (fault handlers). A capability in transit in a queued
message keeps only its parent link, checked on arrival, as today.

- **Derive:** link as the parent's first child. Constant time.
- **Move** (transfer with `MOVE`): the node's neighbours are repointed.
  Constant time.
- **Delete:** its children become its parent's, as today. Cost: its number of
  children.
- **Revoke:** walk down to a leaf, delete it, repeat. Each step is constant
  time (plus what deleting that capability does: unmapping, cancelling a
  queued call).

Links live in the fixed tables, so revocation allocates nothing.

## 3. Preemption

Revoke deletes leaves one at a time, so the tree is whole after every step. It
takes a bounded number of steps, lets interrupts and other cores in, and
continues. This needs the program's call to restart where it left off, which
is also what teardown needs (docs/teardown.md).

## 4. Locks

Links cross tables. Today's slow path takes the global lock and every table;
the linked tree keeps that at first. Making revocation take only the tables it
touches is later work.

## 5. Decisions (owner, 2026-12-14)

1. **A capability works until the revocation reaches it**, as in seL4.
   `REVOKE` promises that everything derived is gone when it returns. A holder
   may derive more meanwhile; the walk removes that too.
2. **A revocation whose revoker is ended stops where it is.** What remains
   stays valid until the parent's holder calls `REVOKE` again or teardown
   removes it. No kernel background work.
3. **No new limit on deriving.** Copies live in fixed tables paid for by the
   holder's domain, so their number is bounded and the work is preemptible.
4. **`REVOKE` answers `GONE` if the capability leaves its slot mid-way**
   (deleted, moved or reached by another revocation). The walk stops and
   copies may remain; it never reports success while they do.

## 6. Metrics

Revocations, nodes deleted per revocation (histogram), preemptions.

## 7. Tests

A property test comparing the linked tree with today's search over random
derive, move, delete and revoke; loom for revoke against transfer and use; the
fuzzers as now.

## 8. As built

The tree is `core/src/tree.rs`, the walk `core/src/scheduler/revoke.rs`. `REVOKE`
is call 7 as before. It has one new answer, `GONE` (below); the ABI version is
unchanged.

### Where this differs from the design above

- **Links name nodes, not slots.** There is a fixed pool of nodes, one for each
  place a capability can be (16 tables of 64 slots, 16 domain fault handlers, 64
  thread fault handlers: 592 when this was written, with tables of 32, and 2 128 now, with tables of 64 and the
  1 024 pager places), and each node records where its capability is.
  With links that named slots, moving a capability would have to rewrite the
  parent link of each of its children. Now a move repoints one node: constant
  time.
- **A queued message holds no parent link.** It never did: it holds the sender's
  slot and the id of the capability that was in it, and the sender keeps the
  capability, which is a node in the tree like any other. The derived one is made,
  and linked, when the message is received. Ids are never reused, so when the
  slot has been emptied, or filled with something else, the ids differ and the
  sender is told `GONE` or `NO_CAPABILITY`. A queued send through a revoked
  endpoint capability, and a queued fault through a removed handler, are found
  by the same id (`Parcel::via`).
- A capability no longer records its parent's id; the tree does.

### What changes the tree

Deriving (`DERIVE`, `DOMAIN_GIVE`, a copy in a message, `FAULT_HANDLER`) links a
first child. Every other new capability is a node without a parent. `MOVE`
relocates the node. Deleting, by `DELETE`, the walk, a domain's end or a
handler's removal, gives the children to the parent; a node without a parent has
no siblings, so its children become such nodes. Teardown's dead capabilities
keep their node. All of it happens under the global lock with every table, as
before; the IPC path does not look at the tree.

A mapping is not a node. It is a record on a ring whose head belongs to the
node of the capability it goes with (`docs/limits.md` 4.4, step 2): one ring
for what the holder mapped through the capability, one for what `MAP_INTO`
derived from it into other domains. A deletion hands the second ring to the
parent by a splice, without looking at the mappings.

### The walk

`REVOKE` goes down first children to a capability with none, takes what that one
has mapped and what was mapped from it (one mapping an action), deletes it, and
goes on from its parent, until the revoked capability has no children; then it
removes what `MAP_INTO` derived from that one. So a mapping goes when the walk
reaches the capability it came from, and a fault handler likewise, where before
all of the handlers went at the end.

One hold of the lock does at most 16 actions (1 under loom); a mapping of more
than 512 pages (device memory) ends it. Then the thread is left as in a
`DESTROY` (`After::Work`): its core takes its interrupts and preempts it if its
time is up, and other cores may take the lock. (Since docs/realtime.md stage 2 a
hold also ends once it has unmapped 512 pages.) The only state kept is the
thread's: the slot, the capability's id, where the walk was, and the count.

A capability the walk reaches while a `DELETE` of it is in progress (it is
*being deleted*) is treated as any other: the walk removes what is left of its
mappings and then the capability, and the `DELETE` finds its work done. A
`REVOKE` *of* a capability that is being deleted answers `GONE`.

### A domain's end

The first hold marks every capability of the ended domain *being deleted*, and
does at once what others are told by their removal: an endpoint that only this
domain receives from closes, so every queued caller and sender is told `GONE`
and later ones are too (docs/ipc.md 4.16), and a reply object that nobody else
can use is dropped, before anything looks for faults that can no longer be
answered. That is at most 64 closes and drops together and 64 threads woken.

An endpoint that pagers name is one of these: it closes in the first hold, with
no pager closed yet. The pagers are closed by the steps of freeing the domain,
within their allowance of mappings (so after the domain's own mappings are
gone), and until the last has gone the endpoint is counted as received from, as
a `DESTROY` of an endpoint leaves it closed while it works through them. A
fault at a region whose pager is still attached finds the endpoint closed, and
ends as it would with no pager (`GONE`).

Removal is what is spread. One hold removes at most 16 capabilities and hands at
most 128 capabilities derived from them to their parents (`DROP_STEP`), and
frees by those removals at most 512 pages of memory objects (larger ones are
left to the steps that free the domain). The rest is for later steps, by the
thread that frees the domain, a `DESTROY`, and, for `DOMAIN_END`, the caller.
The caller takes only what needs no step before it, so it unmaps and frees
nothing of the dead domain's on its own time, and is answered when none of
that is left. A domain that fits in one hold ends as it always did.

Between two holds of an end that takes several:

- **Nothing of the domain can be used.** No call takes a capability being
  deleted, so none is derived from, revoked through, sent or mapped; and none
  arrives in the table, as the domain takes no message and `DOMAIN_GIVE` to it
  answers `GONE`. A second `DOMAIN_END` answers `GONE`.
- **The tree is whole.** A child moves to the parent in one hold, so it is under
  the capability or already under its parent, and below the same ancestors
  either way. Nothing is derived anew from a capability being deleted, though
  one may be handed the children of another of the domain's removed below it.
  It keeps what `MAP_INTO` derived from it until it is removed. A `REVOKE` from
  above reaches it and what was handed up alike, and takes them as any other; a
  `DESTROY` makes one dead where it is.
- **What is not yet removed still holds.** The object lives and its budget is
  not refunded; an interrupt stays bound, a port and a device function claimed,
  what is mapped or attached through it stays so. (Its endpoints and reply
  objects are closed, and the devices the domain alone could reach were blocked
  before any of this.)
- **It finishes, once.** There is no cursor: each step takes what is left, under
  the exclusive lock. If the caller of the `DOMAIN_END` is ended, the domain's
  own thread does the rest. That thread is paid for by the dead domain's budget
  and runs at the best-effort priority, so busier cores can put it off, as they
  can the freeing of its page tables; a `DESTROY` of the budget does not wait
  for it. The domain's slot is free only when the table is empty, and a caller's
  next step knows it from the domain that took the slot since.

So a `DOMAIN_END` can be answered while capabilities that something is mapped or
attached through are still in the table, for the domain's own thread to take, as
when a core still holds one of its threads.

### `GONE`

The walk goes on only while the slot it was given still holds the same
capability. If another thread of the domain deletes or moves it, or another
revocation reaches it, the call answers `GONE` and stops: what was derived from a
deleted capability now belongs to its parent, and is no longer this holder's to
take. A revocation by an ancestor's holder removes all below before the
capability itself, so `GONE` then means only that the work was done by another.

### Cost of each step

| Step | Bounded by |
|---|---|
| Finding a leaf | 2 128 links at worst; over a walk, about one a capability |
| Deleting it | no children; nothing mapped (the walk removed it first); 64 threads and their wake-ups, at most one endpoint closed (64 queued), one object released (513 frames, if the last reference; `REVOKE` never drops the last reference to memory, which the capability revoked through holds) |
| Removing a mapping | the head of a ring; one shootdown, and at most what the hold has left of its 512 pages: a larger mapping, of memory or of a device, is unmapped in part and is the head again for the next hold (docs/limits.md 4.4 step 3) |
| `DELETE` | its mappings 16 a hold (docs/realtime.md section 7), then the above, and one link for each child (at most 2 127) |
| A domain's end, one hold | 64 capabilities marked; at most 16 deleted and at most 128 of their children handed up (below); their mappings in the steps that free the domain |

A hold is at most 16 of the middle two rows, so at worst 16 shootdowns, and
512 pages unmapped in all whatever the mappings' sizes (docs/limits.md 4.4
step 3; before it, under 1 024, or a device mapping of 16 384). No time
bound is measured.

A holder of a descendant may go on deriving, or mapping, while the walk runs, on
other cores, and it works until reached. The lock is taken in turn, so each other
core gets about one call in while a hold waits, fewer than the 16 actions of one,
and the walk gains on them. That is an argument, not a proof.

### Metrics

`revocations` (calls that named a capability), `capabilities_revoked` (table
capabilities the walk deleted) and `revocation_preemptions` (holds that left work
to do). The histogram of section 6 is not built: the metrics have none. The
kernel prints the three at its end.

### Tests

`core/src/tests/tree.rs` (the tree against a search for parents),
`core/src/tests/revoke.rs` (random derive, move, copy, delete, give, handler,
teardown and revoke calls, with a revocation's steps among them, against the same
search, the tree's links checked after each; and the cases above), four loom
models (copy, move, use and teardown against a revocation), and `root` in the
test matrix, which revokes 20 copies of a notification. `check_waits`, which the
tests and the system-call fuzzer run after every call, checks the tree.

### Measured

Static memory, AArch64 release: `SCHEDULER` 476 096 bytes before, 475 840 after
(the nodes and each thread's place in a walk cost slightly less than the parent
id each capability no longer holds). The IPC
round trip (`core/benches/ipc_round_trip.rs`, the old and new binaries run turn
about, 20 times each, on a loaded machine): 390.1 ns and 390.4 ns.

### Not done

Revocation still takes every table (section 4).

## 9. A walk that always ends (proposed 2027-01-02, not built)

**What is wrong.** Section 8 argues that the walk gains because a hold does 16
actions and each other core gets one call in. It need not. A hold also ends after
512 unmapped pages, and one `MAP` adds 512, so one call undoes one hold. A message
copies up to four capabilities, so a few cores can derive more than 16 in a gap.
Two tests show a `REVOKE` that does not end (branch `revoke-ends`, run
53258722306). The kernel goes on and no hold is longer, but the caller's `REVOKE`
does not return.

**The idea.** Two passes. The first goes from the top down and only *closes*:
nothing can be added to a closed capability. It unmaps nothing, so it is fast. The
second is today's walk, from the leaves. Nothing can be added any more, so what is
left only shrinks. A `REVOKE` that fits in its first hold, as most do, closes
nothing and is as today.

### The mark

- **On a node:** one word of 64 bits: the slot of the revoking thread (16) and a
  number (48) that goes up with every `REVOKE` that needs a second hold, from any
  thread. 0 is no mark; a new node has 0.
- **For each thread slot:** the number of the `REVOKE` it is in, or 0, and that
  one's root.
- **A node is closed** if its mark is not 0 and the number in it is the one its
  thread slot has now (the mark is *live*): one look at the node, and a second only if
  there is a mark.
- **When the revoker stops half way** (its thread is ended, or it answers `GONE`) or
  is done, its slot's number becomes 0. Every mark of it is void in that moment, with
  no walk. So point 2 of section 5 stays whole: what remains works as before,
  mapping and deriving included.
- **Where the number is given and taken back:** given in the second hold, after the look
  at whether the thread is dying, as a thread can be marked so while it waits for its
  first. Taken back where a thread is marked as dying (six places today), in `clear_work`
  (a normal end and `GONE`), and in `retire_thread`.
- **Wrapping:** 2^48 numbers at one a microsecond last about nine years. With a word of 32
  bits (23 for the number) an old mark could come alive again after 8 million
  `REVOKE`s, minutes of work for a program that wants it. Hence 64.
- **Memory:** 8 bytes a node, now 2 128 nodes, so 17 KB, and 16 bytes a thread
  slot. It grows with the places for capabilities, as the tree does.

### What a closed capability refuses

What would put something under it or on its rings: `DERIVE`, `DOMAIN_GIVE`, a copy
in a message (looked at in `can_take`, before anything changes hands),
`FAULT_HANDLER`, `REGION_ATTACH` (endpoint and memory, before the old attachment is
touched), `MAP`, `MAP_INTO`, the next hold of either, and `DMA_MAP` (the capability to
the memory). The answer is `GONE`, for a message what it is today when the
capability is revoked while the message waits. All of these hold the world lock
exclusively, so a mark needs no ordering of its own.

Everything else works until the second pass takes the capability: sending through
it, reading through its mappings, `DELETE`, and `MOVE`. A move keeps the node, so
the mark goes along, and the capability stays below the same root. `DMA_ATTACH`
need not refuse: a device stands in the way only of the last holder of a space, and
the root is another. `REGION_MAP` and a region's faults add no node and no record.

The revoked capability itself is not closed: it is the caller's. If other threads
of the caller's own domain go on giving out from it, they can keep their own
`REVOKE` going.

### The first pass misses nothing

It visits the nodes below the root in order, each before its children. Between
holds it keeps its *place*: a node, and whether that node's children are still to
come or done. Between two holds the tree changes in these ways only:

| Change | Why nothing is missed |
|---|---|
| A child of a closed node | Refused |
| A child of a node not yet closed | It is below a node still to come, so it is still to come |
| `MOVE` | Changes no link |
| A capability is deleted and its children go to its parent | Today they become the parent's *first* children, which the pass may be past. They must take the deleted node's place in the list instead. `remove` walks these children already |
| The same, a part at a time, at a domain's end (`shed_children`) | The moved ones go directly before the node. A place on the node with its children to come steps back to before the moved ones |
| The node of the place is deleted, its children to come | The place becomes the sibling before, done, or with none the parent, to come |
| The same, its children done | The place becomes the last of the children, done; with no children, as above |

The last three rows are constant time: the mark on the node names the thread whose place
may be there, and only that one is looked at.

A place can also be on a node with *another's* live mark: one this pass left alone,
or one written over later. Then no repair finds it. So a place also keeps the capability's
id, the mark the node had and the node's first child. If one of them has changed, and
it was not repaired, the pass begins again at its root. It cannot do that for ever:

- Written over: only by a `REVOKE` further out, whose own first pass ends.
- Deleted, or its children moved, by a holder below: of two or more passes in one part
  of the tree, the one furthest on stands on a node it has just marked itself, so
  its place is repaired. It reaches the end, and then everything is closed: nothing
  is added any more, and deletions run out.

### Two `REVOKE`s in one tree

Let a pass meet a node with a live mark of another `REVOKE`.

- **Its own root is closed by any live mark, or the other has the same root:** it leaves
  the mark. The node is closed already.
- **Else** the other is further in: it writes its own mark over it, and so depends on
  nobody below its root.

If one is broken off, its marks are void, and those it wrote over are lost to the
one further in. So the second pass **looks at every node on its way down**, before it
takes the first child: from the root at the start, and from the parent each time it
comes back to one. It is not enough to look at the leaf: the holder of an open node
further up can keep it from ever becoming one. If a node is open, the first
pass runs once more **from the root**, not only below that node: a holder could
otherwise open one sibling while another is being closed, as a deleted
capability's children become its siblings.

Who can make that happen again and again:

- A holder of a capability *above* the root, by breaking off one `REVOKE` after
  another. Nobody has a promise against that holder today either: it can revoke the
  root itself.
- A holder *below*, in the same way, but only while a `REVOKE` from above the root is
  in progress and has not come by yet. When that one has closed its part, or is broken
  off, this ends.

### The bound

- **Added in a gap:** the lock is a ticket lock, so about one call from each other
  core; section 8 has the same argument. One call adds at most 8 nodes: four
  copies in an answer and four in the message it then receives (`REPLY_RECEIVE`).
- **Closed in a hold:** 16 for each core the kernel runs, and 64 more, so 160 on 6
  cores. That is twice what the other cores can add in one call each, so it still gains
  at least 64 if each of them gets two calls in.
- **Links in a hold:** at most four for each node it may close, so that climbing out
  of a deep branch, or passing nodes that are closed already, is bounded too.
- **Holds of a first pass:** 2 128 / 64, or 34, on any number of cores; and some that
  reach the limit of links instead. There are at most about three links a node, so at
  most 20 such holds, and what others add in those costs up to some 20 more. So
  fewer than 80 in all, if it does not begin again.
- **Passes:** one, and one more for each `REVOKE` broken off as above.
- **If the revoker is preempted**, others get a whole slice, but there are never more
  than 2 128 nodes, and what it needs is fewer than 80 holds in a row in its own slice of 10 ms.
- **The second pass** has a fixed amount to do, and every hold does some of it.
- **Work of a hold of the first pass:** for 6 cores at most 160 marks and 640 links; no
  shootdown, no thread looked at, nothing freed. It does not grow with domains or
  threads. A row in the table of holds (docs/realtime.md section 7) is to show it.

### What a program sees

The call, its answers and the version stay. Point 2 of section 5 stays whole. Point
1 does not stay whole in one sentence: "a holder may derive more meanwhile; the walk removes that
too". From when the first pass reaches a capability, deriving and mapping answer `GONE`,
while the rest of it still works. If the revoker then stops half way, they work again:
a program can see `GONE` from a capability that is good afterwards.

### Tests to come with the code

- The two above, and the same with copies in messages, from as many callers as a gap
  allows.
- A revoker ended, one answered `GONE`, and one stopped while it waits for its first
  hold, in each pass: deriving and mapping work afterwards.
- Three nested `REVOKE`s in each order, each of them broken off; among them: two above Y,
  the outer one broken off after it wrote over Y's mark, and Y deriving in every gap.
- Two `REVOKE`s of one root in a tree of more than one hold.
- `remove` and `shed_children` under a place, one repaired and one with another's mark;
  the order of children against a plain list.
- After every random call: what is before a first pass's place is closed.
- Loom: a `REVOKE` against `MAP`, `DERIVE`, a second `REVOKE` and the end of its
  thread. The fuzzer as now.

### Not shown

One call a core in a gap is an argument from the ticket lock, not a measurement;
the boot that revokes is to count the holds of the first pass. The same for the time
of a hold: only its work is counted.
