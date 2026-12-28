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
