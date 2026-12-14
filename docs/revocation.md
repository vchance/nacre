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

## 6. Metrics

Revocations, nodes deleted per revocation (histogram), preemptions.

## 7. Tests

A property test comparing the linked tree with today's search over random
derive, move, delete and revoke; loom for revoke against transfer and use; the
fuzzers as now.
