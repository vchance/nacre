# The memory of a checkpoint

2026-12-31. Status: design accepted by the session that leads the
work, 2026-12-31; no format or ABI change.

## The fault

The pool's own tree is copy-on-write, and every node a checkpoint changes is
held in memory until the flush at its end. The free table has an entry for
every run of free space. Once a checkpoint's changes are a few thousand and
spread over it, they change every node of it. Measured as the most the file
service's heap used (it may map 29.5 MiB):

| runs | changed nodes held | heap used at most | at the opening |
|---|---|---|---|
| 123,000 | 413 | 15.9 MiB | 4.5 MiB |
| 249,000 | 876 | 24.0 MiB | 5.5 MiB |
| 561,000 | 2,003 | 33.2 MiB | 8.5 MiB |

Past some 300,000 runs the service ends. The bounds there are do not reach
this: #187 bounds file content not yet written, #194 how much of a dead list
is read at once and how many freed runs gather between commits.

The changes are applied in address order already, so each node is changed once;
it is that all are held. Checkpoints between pieces do not help unless a piece
has fewer changes than the table has leaves, a few hundred.

## The change

While the free and waiting entries are applied, when the pool's tree holds more
than 32 changed nodes, **the changed nodes are written to the places they
have**, and only their pointers are kept. It goes on as before, and it is one
checkpoint: the root is written after the last flush.

A node written early and changed again is read back, changed, and **written to
the same place**. Nothing points at that place but this checkpoint's own tree,
which no root names yet. So early writing takes no place that the checkpoint
would not take anyway, and frees none: the allocations, the entries touched
and the rounds are those of a checkpoint that holds everything, and **the pool
is byte for byte the same in the end** (argued here, and tested on a change of
some ten nodes and, by hand, on a pool of 561,000 runs).

One condition: a node written early must never go through `Space::release`,
which would make its place free at once. The tree is frozen for the whole of
the loop (no merging, no removing of a node, no collapse of the root), and
`write_early` asserts it.

No change of the disk format or of the kernel ABI.

## The questions

1. **Which places.** Every node, early or not, gets its place from
   `Space::alloc` (`Store::alloc_node`, called by `Tree::thaw` and
   `Tree::split`), which hands out only runs of the free map. A block is freed
   in a checkpoint by `Space::defer`, into the waiting map; it enters the free
   map in `Space::mature`, which `Fs::durable` calls after a root is on the
   medium, for roots `REUSE_DELAY` back. So nothing the last root, or one a
   fallback may still use, refers to can be handed out. The one place reused
   inside a checkpoint is a node's own, when its birth is this checkpoint's
   number (`Tree::thaw`): no root written has that number.
2. **A nearly full pool.** No place beyond today's is taken, so what is kept
   back for a checkpoint is enough as it is. What is added is writing and
   flushing. A node written early is written again if a later entry changes
   it; where the places the checkpoint takes lie all over the free table, the
   second round changes most leaves again, so **up to about twice the node
   writes**, and a flush for each 32. Measured below.
3. **A failed write or flush.** `Fs::run_change` fails the pool and discards
   what is queued, as now. What had gone out is in blocks no root refers to.
   The next opening reads the last root, and the root-in-doubt rule is as it
   was. No pointer in memory outlives the failure: the pool is opened anew.
4. **Order and the true bound.** The whole tree is written, children before
   their parents, so no node goes out while a child of it is changed in memory,
   and a parent's sums are of what was written. From the first early writing
   on, at most 32 nodes are held plus what one entry can change before it is
   looked at, a path and its splits: **32 + 2 x the tree's height**. What was
   changed before the loop (the dead list, dropped commits) is on top of the
   first 32. The check runs after each entry, in every round of the loop.
5. **Reading back.** A node is read by `Store::load`, which checks its sum, its
   level, its birth and its tree against the pointer, as for any node.
6. **The loop still ends.** A round applies the entries touched; changing a
   node for the first time allocates its place, which touches entries for the
   next round. Writing early does not add to that: the node keeps its place, so
   each node allocates once in a checkpoint, as now.
7. **Time.** The same places, written in several batches and up to twice.
   Measured below on a badly fragmented pool, longest and total checkpoint.
   A checkpoint that stays under the bound writes and flushes as before.

**The device is flushed after each early writing**, so no block is written
twice between two flushes (the format's rule, and what `FaultDevice` counts).
That is a flush for each half MiB of changed nodes, as written, and none in a checkpoint that
stays under the bound.

## Measured

The most the file service's heap used through thinning and the giving up of a
commit (it may map 30,208 KiB), with no client's data held in transactions.
The commit given up freed nearly 32,768 runs, in a build that allowed one so
large; the service keeps one of more than 16,384.

| runs at the opening | before | after |
|---|---|---|
| 123,000 | 15.9 MiB | 15.9 MiB |
| 249,000 | 24.0 MiB | 17.0 MiB |
| 561,000 | 33.2 MiB (over) | 20.8 MiB |

What is used decides whether the service lives, not what is mapped: the heap
grows by doubling and, where that does not fit, by just what is needed. Given
less to map for the 561,000 runs, it lived with 23 MiB and died with 22.

No more than 258 changed nodes are held (256 and what one entry adds). At
123,000 runs the peak is reached during thinning and did not move: the changed
nodes were not what made it. What still grows with the runs
is the free map itself (2.6 to 7.4 MiB live).

A pool made of 1.1 million 4 KiB chunks, six checkpoints of scattered changes,
on a file: longest 1.6 s without early writing and 1.7 s with it, total 8.5 s
both, five flushes more, the same node bytes written; at most 258 nodes held
and not 994. (The first run of each pair reads a cold copy and is left out.)

## Why 32 nodes and not 256

The bound was 256 nodes until 2026-12-31: 4 MiB as they go to the drive. In
memory a node of the free table is several hundred small items, each in blocks
of its own, and takes about 65 KiB as read and 100 KiB after an insert
(calculated), so 256 of them took 12 MiB or more and 32 take 2 to 3 MiB. With
clients holding what their transactions may, the checkpoints between two
commits given up then passed what the service may map and ended it: at 591,000
runs, a commit of 16,384 runs given up. `files/tests/bound_commit.rs` is that
case, with the daily run. With 32 the service used 23,004 KiB of the 30,208 it
may map (before: allocation failed). The measurements above were made with 256.

What 32 costs, in the same six checkpoints as above on a file (run
52957904058, the cold first of each left out):

| nodes held | longest | total | flushes | node bytes |
|---|---|---|---|---|
| all | 1.61 s | 9.08 s | 15 | 31 MiB |
| 256 | 1.66 s | 9.01 s | 20 | 31 MiB |
| 32 | 1.67 s | 9.11 s | 68 | 34 MiB |

No slower there. 48 flushes more than with 256, about 8 a checkpoint, cost what
the drive takes for a flush: on one that is slow to flush, more than this says.
At most 97 nodes were held after an entry, of those changed before the loop.

## What is still not bounded

The map of free space grows with the runs, and nothing limits their number. So
memory is not bounded in every case. With everything held at once
(transactions, mappings, the conflict log, content not yet written) and 591,000
runs, the service used 30,840 KiB of the 46,592 it may map in a budget of
48 MiB (measured, `files/tests/bound_full.rs`): more than a budget of 32 MiB
may map. A machine with more memory gives the service more
(`docs/filesystem-service.md`, "The budget, by the machine's memory", which
also says from about how many runs each budget no longer fits, calculated). A
limit on the runs is separate work.

## The other trees

The volume's tree and the object tree change only by a transaction's items,
which are bounded. So are the nodes of the pool's tree that giving up a commit changes before the
checkpoint (the dead list, whose keys lie together).

## Tests

`fs/tests/checkpoint_memory.rs`:

- The same change with 1, 4, 8, 256 and no bound leaves the same bytes; the
  nodes held stay under the bound; under it there is no extra flush.
- A failing write, flush and read at points through the checkpoint: the pool
  opens at the last root, checks clean, and takes the change again.
- A power cut at points through it, with what was not flushed lost, kept, cut
  short and mixed.
- A node read back damaged fails the checkpoint, and the last root opens.
- The crash and model suites writing early after every entry (cargo feature
  `small-spill`), with the daily run.
