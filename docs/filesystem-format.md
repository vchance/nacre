# The file system's on-disk format, version 1

Status: **proposal**, 2026-12-16, the companion of `docs/filesystem.md` (the
"note" below). It is stage F0 of the note's plan (section 24) and item 1 of its
hardening checklist (23.3): the exact bytes that stage F1, the crate `fs`
(package `nacre-fs`), reads and writes. The crate's module `format` is this
document as code, and the two must not differ. The format carries the
`EXPERIMENTAL` flag: it may change without migration until the owner declares a
version stable.

Format version 1 covers what F1 builds: one device, one clear (unencrypted)
volume, one copy of everything. Fields that later stages need (nonces, keys,
MACs, segments, a second parent) are present and zero, so that they cost no
layout change. Section 12 lists where this document changes the note, and
section 13 what a reader must refuse.

## 1. Conventions

- A **block** is 4096 bytes. Every address and length on the device is in
  blocks unless it says bytes. A **sector** is 512 bytes, the smallest unit a
  device may tear a write at.
- Integers are **little-endian**, except inside tree keys, where they are
  **big-endian** so that comparing keys byte for byte orders them by number.
- The hash is **BLAKE3** with 32 bytes of output (algorithm id 1), the plain
  hash mode. The crate carries its own implementation (`fs/src/blake3.rs`, no
  `unsafe`, no dependency), tested against all 35 official test vectors in all
  three modes. Why not the `blake3` crate: `ARCHITECTURE.md` 14 wants
  dependencies few and audited and no unreviewed `unsafe`; that crate has
  `unsafe` SIMD code, a C build step by default and four dependencies. The
  cost is speed: the portable code is a few hundred MiB/s, not GiB/s.
- "Reserved" bytes are written as zero and **must be zero when read**: a
  reader refuses anything else, so that a later version can give them meaning
  under a feature flag.
- Sizes used below: `BLOCK` 4096, `NODE` 16384 (4 blocks), `SLOTS` 64,
  `REUSE_DELAY` 3, `INLINE_MAX` 2048, `NAME_MAX` 255, `ATTR_MAX` 4096,
  `KEY_MAX` 264, `VALUE_MAX` 4096, `LEVEL_MAX` 12, chunk sizes 2^12 to 2^20
  (default 2^17), smallest device 256 blocks (1 MiB).

## 2. The device

For a device of `N` blocks (`N` ≥ 256):

```
 block 0          label, first copy
 blocks 1..65     root ring A: 64 slots, one block each
 blocks 65..N-65  the data area: N - 130 blocks
 blocks N-65..N-1 root ring B: 64 slots, one block each
 block N-1        label, second copy
```

A **virtual address** `v` (the address in every pointer) is a block of the
data area: device block `65 + v`. This is the note's segment table (5.4, D6)
with one entry, the identity. Pool-tree table 7 is reserved for the real table;
when it exists a feature flag will say so.

### 2.1 The label

Written once, when the pool is made, to both copies. 256 bytes at the start of
its block; the rest of the block is zero.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `4e 61 63 72 65 46 53 00` ("NacreFS\0") |
| 8 | 4 | format version: 1 |
| 12 | 4 | label length: 256 |
| 16 | 8 | feature flags a reader may ignore (`compat`) |
| 24 | 8 | feature flags an unknowing reader may only read under (`ro_compat`) |
| 32 | 8 | feature flags an unknowing reader must refuse (`incompat`) |
| 40 | 16 | pool identifier (random, given by the caller) |
| 56 | 8 | device size in blocks, `N` |
| 64 | 4 | block size: 4096 |
| 68 | 4 | node size: 16384 |
| 72 | 4 | slots a ring: 64 |
| 76 | 4 | hash algorithm: 1 |
| 80 | 8 | first block of ring A: 1 |
| 88 | 8 | first block of ring B: `N - 65` |
| 96 | 8 | first block of the data area: 65 |
| 104 | 8 | blocks in the data area: `N - 130` |
| 112 | 4 | flags: bit 0 `EXPERIMENTAL` |
| 116 | 108 | reserved |
| 224 | 32 | BLAKE3 of bytes 0..224 |

A reader takes copy A if its magic and hash are right, else copy B (the last
block of the device). The geometry fields are redundant in version 1 and a
reader checks them against the rule above; the device must have at least `N`
blocks.

### 2.2 The root record

512 bytes, at the start of a slot's block. The rest of the block is zero and
is not read.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `4e 61 63 72 65 52 54 00` ("NacreRT\0") |
| 8 | 4 | format version |
| 12 | 4 | flags: bit 0 `EXPERIMENTAL` |
| 16 | 24 | `compat`, `ro_compat`, `incompat` feature flags, 8 bytes each |
| 40 | 16 | pool identifier |
| 56 | 8 | sequence number of this checkpoint (≥ 1) |
| 64 | 8 | write epoch: how many times the pool had been opened for writing |
| 72 | 88 | pointer to the pool tree's root node |
| 160 | 8 | free blocks in the data area after this checkpoint |
| 168 | 8 | blocks waiting for reuse after this checkpoint |
| 176 | 16 | boot identifier of the writer |
| 192 | 8 | the writer's monotonic clock, nanoseconds |
| 200 | 8 | wall-clock seconds, signed; `i64::MIN` when unknown |
| 208 | 240 | reserved |
| 448 | 32 | MAC under the pool key: zero in version 1 |
| 480 | 32 | BLAKE3 of bytes 0..480 |

The checkpoint with sequence number `s` is written to slot `s mod 64` of ring A
and of ring B. Version and feature flags are in the label and in every root
record; the root record's are the ones that govern (a pool gains a feature at a
checkpoint).

Feature flags defined in version 1:

| Set | Bit | Name | Meaning |
|---|---|---|---|
| `incompat` | 0 | `FILE_FLAGS` | Some object record carries `NO_HISTORY` or `NEVER_PURGE` (section 6.1) |

`FILE_FLAGS` is set in the root record from the first checkpoint that holds
a marked file, and stays set. It must be understood and not ignored: a
reader that does not know `NO_HISTORY` would take the freed blocks an older
commit still names for damage, and a writer that does not know
`NEVER_PURGE` would drop versions it must keep. A pool that has never held
a marked file has no bit set, and is byte for byte what it was before the
marks existed (the golden image did not change). Flags: `EXPERIMENTAL` is
set.

## 3. The pointer

88 bytes. Names a run of blocks, and what they must hash to.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | virtual address of the first block |
| 8 | 4 | stored length in bytes |
| 12 | 4 | logical length in bytes |
| 16 | 32 | BLAKE3 of the stored bytes (exactly `stored length` bytes) |
| 48 | 8 | birth: the sequence number of the checkpoint that wrote it |
| 56 | 24 | nonce: zero in version 1 |
| 80 | 1 | hash algorithm: 1 |
| 81 | 1 | compression: 0 (none) |
| 82 | 1 | kind: 1 tree node, 2 chunk |
| 83 | 1 | level: the node's level; 0 for a chunk |
| 84 | 1 | encryption: 0 (clear) |
| 85 | 3 | reserved |

The run is `ceil(stored length / 4096)` blocks; bytes of the last block past
the stored length are written as zero and are not hashed. In version 1
`logical length = stored length`. A node pointer has both equal to 16384. A
chunk pointer has 1 ≤ length ≤ 2^20. The run must lie inside the data area.

## 4. The tree node

16384 bytes, always stored whole. One format for the pool tree and for volume
trees.

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | magic `4e 43 52 4e` ("NCRN") |
| 4 | 1 | level: 0 for a leaf |
| 5 | 1 | tree: 1 the pool tree, 2 a volume tree |
| 6 | 2 | number of items |
| 8 | 4 | bytes used, header included |
| 12 | 4 | reserved |
| 16 | 8 | birth: equal to the birth in the pointer that names this node |
| 24 | 8 | reserved |
| 32 | | the items, then zeros to the end |

- A **leaf item**: key length (2), value length (2), key, value.
- An **interior item**: key length (2), key, pointer (88). The pointer is of
  kind node and its level is this node's level minus one.
- Keys are 1 to 264 bytes, values 0 to 4096 bytes, and keys inside a node are
  strictly increasing byte strings.
- In an interior node, item `i`'s key is a lower bound of every key below its
  pointer and item `i+1`'s key is a strict upper bound. The first item's key
  is a lower bound only when the node was made; a lookup of a smaller key
  still goes to the first child.
- An interior node has at least one item. A leaf may be empty (the writer
  does not restructure the pool tree while it settles the free table, section
  8). The root is a leaf when the tree is small; a root's level is at most 12.
- The writer splits a node that would pass 16384 bytes at the item where the
  left part first reaches half; it merges a node under a quarter full into a
  neighbour under the same parent when both fit in three quarters. A reader
  relies on neither.

## 5. The pool tree

Its root is named by the root record. Its keys start with a table byte.

| Key | Value | Table |
|---|---|---|
| `01`, volume id (8, BE) | volume record | Volumes |
| `02`, volume id, sequence (8, BE) | commit record | Commits |
| `03`, volume id, name (1..255 bytes) | sequence (8) | Pins |
| `04`, volume id, death `k` (8, BE), birth `b` (8, BE), virtual address (8, BE) | blocks (4) | Dead list |
| `05`, first block (8, BE) | blocks (8) | Free space |
| `06`, sequence (8, BE), first block (8, BE) | blocks (8) | Blocks waiting for reuse |
| `07`, `08`, `09` | | Reserved: segments, keys, boots |

Version 1 has exactly one volume, id 1. The pool tree has no history: a node
of it that a checkpoint replaces goes to table 6.

### 5.1 The volume record

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | flags: none defined |
| 4 | 4 | reserved |
| 8 | 8 | object id of the root directory: 1 |
| 16 | 8 | next object id |
| 24 | 8 | sequence of the head commit; 0 before the first |
| 32 | 8 | blocks the head commit reaches |
| 40 | 8 | blocks in the dead list (held only by older commits) |
| 48 | 64 | retention: four tiers of (age limit in seconds (8), interval in seconds (8)); unused tiers are zero |
| 112 | 16 | reserved |
| 128 | | the volume's name, UTF-8, 0..255 bytes |

Retention (note 6.3): a commit younger than a tier's age limit, and not
younger than the tier before, is kept if it is the newest in its interval
(`floor(wall seconds / interval)`); an interval of 0 keeps every commit. A
commit older than the last tier is dropped. All four tiers zero means *no
history*: only the head commit and pins are kept. A commit with no wall-clock
time is never dropped by age. The default is the note's table: (1 h, 0),
(2 d, 1 h), (30 d, 1 d), (365 d, 7 d).

When the policy is applied (owner's decisions 12q and 12r of
`docs/review-2026-12-15.md`; rules of the writer, not of the bytes):

- **Only on a confirmed clock.** The store reads no clock. The caller says
  either "the wall clock service reports this time as confirmed" or
  "unconfirmed" (`WallClock`). Unconfirmed: nothing is dropped by age. A
  confirmed time earlier than the newest wall stamp of any kept commit is
  treated as unconfirmed: the clock went backwards, or the stamps came from
  a clock that was ahead.
- **A share a pass.** One pass (`Fs::apply_retention`) drops at most a set
  share of the commits that are not the head, rounded up; the share, 1 to
  100 percent, and how often a pass runs are the caller's settings. A clock
  that is confirmed and wrong then costs a part of the history each pass and
  not all of it at once.
- **Oldest first**, never the head commit, never a pinned commit, never a
  commit that alone holds a version of a never-purge file (section 6.1).
- A policy of no tiers ("no history") has no age in it: it asks no clock and
  has no share.

### 5.2 The commit record

| Offset | Size | Field |
|---|---|---|
| 0 | 88 | pointer to the volume tree's root node |
| 88 | 8 | sequence (as in the key) |
| 96 | 8 | sequence of the parent commit; 0 for the first |
| 104 | 32 | id of the parent commit; zero for the first |
| 136 | 32 | id of a second parent: zero in version 1 |
| 168 | 16 | boot identifier |
| 184 | 8 | monotonic clock, nanoseconds |
| 192 | 8 | wall-clock seconds, signed; `i64::MIN` when unknown |
| 200 | 8 | next object id at this commit |
| 208 | 32 | MAC under the volume key: zero in version 1 |
| 240 | 2 | length of the note |
| 242 | | the committer's note, UTF-8, 0..255 bytes |

A commit's **id** is the BLAKE3 hash of its record. The parent is the commit
that was the head when this one was made; retention may since have dropped it,
and the id then names a record that is gone (as in a shallow git clone).

## 6. A volume tree

Its root is named by a commit record. Keys are an object id (8, BE), a kind
byte, and the rest:

| Key | Value | |
|---|---|---|
| id, `01` | object record (64 bytes) | Every object has one |
| id, `02`, name (1..255 bytes) | bytes (0..4096) | An attribute |
| id, `03`, name (1..255 bytes) | object id (8), kind (1) | A directory entry |
| id, `04`, offset in bytes (8, BE) | pointer of kind chunk | A piece of a file |
| id, `05` | bytes (0..2048) | The whole content of a small file |

The object record:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | kind: 1 file, 2 directory |
| 1 | 1 | chunk shift, 12..20, for a file; 0 for a directory |
| 2 | 2 | flags: bit 0 `INLINE`, bit 1 `NO_HISTORY`, bit 2 `NEVER_PURGE` (section 6.1) |
| 4 | 4 | link count: names that hold a file; 1 for a directory |
| 8 | 8 | size in bytes; 0 for a directory |
| 16 | 8 | sequence of the commit that created it |
| 24 | 8 | sequence of the commit that last changed its content, attributes or link count |
| 32 | 8 | parent directory's id, for a directory; 0 for a file and for the root |
| 40 | 8 | key id: 0 in version 1 |
| 48 | 16 | reserved |

Rules:

- Object ids start at 1 (the root directory) and are never reused.
- A name is valid UTF-8, 1 to 255 bytes, with no `/` and no NUL, and is not
  `.` or `..`. Names are compared byte for byte.
- A file is **inline** (flag set, item `05` present, no chunk items, size =
  the item's length ≤ 2048) or **chunked** (flag clear, no item `05`).
- A chunk's offset is a multiple of the file's chunk size and less than the
  file's size. Its stored length is at most the chunk size and at most
  `size - offset`. Bytes of the file that no stored byte covers read as zero:
  a missing chunk, and the tail of a chunk stored short.
- A directory entry names an object whose record exists and has the kind the
  entry says. A file's link count is the number of entries that name it. A
  directory other than the root is named by exactly one entry, in the
  directory its record calls its parent.
- A directory's changed-at sequence moves when its attributes change, not when
  an entry is added or removed (so that two transactions adding different
  names do not conflict, note 10.3).

### 6.1 Marked files

A file's record carries two marks (owner's decisions 12p and 12q). They are
the file's own: every name of the file has them, and a directory has
neither. A file with neither mark has history like everything else and can
be purged when purging exists (the note's stage F2); that is the default.
A pool that holds a marked file has the feature flag `FILE_FLAGS` (2.2).

**`NO_HISTORY`** (a log, a cache, a temporary file): only the file's
current content exists.

- The mark is given when the file is made and never changes. So every
  commit that holds the file says so in its record, which is how a reader
  of an older commit knows.
- A chunk of such a file that the head replaces or deletes is **freed**
  while making that checkpoint (table 6, under its sequence number),
  whatever older commits still name it. It never enters the dead list
  (section 9).
- Such a file is **never inline**: content in a tree node would stay in the
  nodes of older commits. Its smallest stored form is one chunk.
- An older commit keeps the file's record, attributes and names: a folder
  listed as it was still shows the file, with the size it had. Its chunk
  items there name blocks that may hold anything by now. A reader **must
  not follow them**: reading the file's content through any commit but the
  head answers `NO_HISTORY`, never damage and never bytes. The checker and
  the scrub count a `NO_HISTORY` file's chunks for the head alone.
- What is *not* gone: the file's attributes, size and names in older
  commits, and for as long as the reuse delay, the bytes on the device.
  This is a way to spend no space on history, not a way to erase.

**`NEVER_PURGE`** (data that must survive the dropping of history, and
later a purge of its folder or volume): a commit that **alone holds a
version** of such a file is never dropped, neither to make room (section 8)
nor by retention (5.1), and `drop` of it by name answers `NEVER_PURGE`.

- Commit `r`, with `p` the kept commit before it (0 if none) and `n` the
  kept commit after it, alone holds a version when some file's record in
  `r` has the mark, has a changed-at sequence greater than `p`, and is not
  the record `n` has for that file (which includes `n` not having the
  file). A record's changed-at moves with content, attributes, link count
  and the mark itself, so this is the file's version in every sense the
  store has.
- The mark can be set (with the right to write) and cleared (with `ADMIN`)
  after the file is made. Either is a change to the file. Versions made
  before keep, in their commits, the mark they had: clearing the mark does
  not release the versions made under it, and setting it does not reach
  back.
- Cost, stated plainly: a commit is the whole volume. A commit kept for one
  marked file keeps every other file's blocks that only it reaches. Marking
  a file that changes often pins much of the history; the mark is for data
  that changes rarely. Per-file version lists that would avoid this are a
  different format.
- Nothing in version 1 drops such a commit. The purge of F2 is where the
  mark gets its second meaning ("survives a purge"), and where an
  administrator's way to give a marked version up belongs.

Both marks together are allowed: no history, and exempt from a later purge.

## 7. A checkpoint

Sequence number `k` = the last durable one plus one.

1. Write every dirty chunk, then every dirty node of the volume tree, children
   before parents, in any order on the device. Each goes to blocks that were
   free. Every pointer made has birth `k`.
2. In the pool tree: put the commit record `(1, k)` and the volume record;
   apply the dead-list rule (section 9) to every block the volume replaced;
   then settle tables 5 and 6 (section 8) and write the pool tree's dirty
   nodes.
3. `FLUSH`.
4. Write the root record to slot `k mod 64` of ring A and of ring B, with
   `FUA` where the device has it; otherwise write both and `FLUSH`.

A checkpoint in which the volume did not change (only pins, retention or
policy) writes no commit record; the sequence number still advances. A
checkpoint with nothing at all to write does nothing.

The writer never issues two writes to the same block without a completed
flush between them: every block it has written is reused only through table 6
(section 8). So between two flushes the writes are a set, and the device may
keep any subset of it, whole or torn, in any order.

**Opening.** Read the label. Read all 128 slots. A slot holds a candidate if
its magic, hash, version, pool identifier and slot position
(`sequence mod 64`) are right. Take candidates by falling sequence number;
the first whose pool tree root reads and verifies, and whose volume, commit,
free and waiting tables load, is the pool. The two rings hold the same record
for the same sequence number; either will do. Nothing is replayed and nothing
is written by opening (one exception, below). A pool with no candidate is not
a pool.

**An older root is used for reading only, unless someone says otherwise**
(owner's decision, `docs/review-2026-12-15.md` 12o.1). When the pool that
opens is not the newest candidate (that one's trees did not read):

- a read-only open uses it, writes nothing, and reports the newest
  candidate's sequence number beside its own (`PoolInfo::rolled_back_from`);
- an open for writing is refused (`Error::OlderRoot`, naming both sequence
  numbers) and writes nothing. Going on from the older root gives up every
  checkpoint after it, and the newest root may be unreadable only for now (a
  cable, a read error that passes); that choice is a person's;
- an open for writing with the override (`OpenOptions::allow_rollback`; the
  host tool's `rollback <image> --allow-rollback`; the salvage tool of F2)
  goes on from the older root. Before it returns it **writes zeros over the
  slot, in both rings, of every candidate newer than the one it uses, and
  flushes.** This is the one write an opening makes. Without it the next
  checkpoint would have a lower sequence number than a root record still in
  the rings, and that record would be the newest candidate again at the next
  opening, over blocks used again since. Every record erased failed to load,
  so a power cut part of the way leaves the same older root and the same
  refusal.

A power cut never causes the refusal: a root record is written only after the
flush that covers its trees (the power-cut tests open every disk for
writing without the override). A root record that is itself torn or damaged
is not a candidate and is stepped over as before; so is the loss of the
newest record from both rings, which cannot be told from a power cut during
its write.

A root record of an unknown version, or the newest candidate carrying an
`incompat` bit the reader does not know, ends the search with a refusal: an
older root does not say what the pool uses now (section 13).

A root record that only one ring holds is not an error: a power cut between
the two writes leaves it, and so does damage to one copy. The checker notes
it; the checkpoints that follow write over it.

**Formatting.** Three steps, each flushed before the next: write zeros over
both labels; write zeros over both rings; write the labels. Then the first
checkpoint, number 1, with an empty root directory. A power cut during it
leaves the pool that was there before, whole (the first step did not land),
or a device that does not open, or the new pool. It never leaves the earlier
pool opening at an older root, which zeroing the rings first would (found by
the power-cut tests).

## 8. Free space, and blocks waiting for reuse

Table 5 holds the free runs of the data area: sorted, not overlapping, not
touching (touching runs are merged). Table 6 holds runs that were freed at
checkpoint `s` and may not be reused yet.

- A block freed while making checkpoint `s` enters table 6 under `s`.
- After checkpoint `k` is durable, and when a pool is opened at root `k`, the
  runs of table 6 with `s ≤ k - 3` are free. The tables on disk say so from
  checkpoint `k + 1` on. So a block freed at `s` is first written again while
  making checkpoint `s + 4`, and the roots `s` to `s + 3` are whole whatever
  the device did with the last flushes (note 5.5).
- A block that was allocated and given up before anything was written to it
  goes straight back to table 5.
- **The tables are exact.** At every root, each block of the data area is in
  exactly one of: a free run; a waiting run; a node of the pool tree; a block
  a kept commit reaches. The pool tree's own nodes are allocated while tables
  5 and 6 are being written into it, so the writer repeats (allocate for the
  nodes it dirtied, record the change, which may dirty more) until nothing
  changes. During that it does not merge or remove nodes, which is why a leaf
  may be empty.

A reserve of `max(64, data blocks / 64)` blocks is kept from transactions
that add data, so that removal and retention can always run (note 13). It is
a rule of the writer, not of the format. When a transaction does not fit, the
writer drops commits, **the oldest first**, and makes the checkpoints that
let their blocks be reused, before it answers `NO_SPACE`. It never drops the
head commit (the current revision), a pinned commit, or a commit that alone
holds a version of a never-purge file (6.1). There is no protected recent
window and no clock in this rule. When nothing that may be dropped is left,
the write fails with `NO_SPACE` and the pool goes on (owner's decision
12q).

A chunk and a node are each one run of blocks, so free blocks in pieces
shorter than a chunk are of no use to it. The writer admits a commit only if
the free runs hold places for the longest run it must write, enough for that
commit and for what earlier commits have not yet written; a pool is never
failed by a checkpoint that finds blocks but no run (found by the
measurement, not by a test). Nothing in version 1 moves data to join free
space: a pool whose pinned history is scattered can refuse a large chunk
while it has blocks. Moving segments is the note's stage F2.

## 9. The dead list

For one volume with a line of commits (version 1 has no branches). `K` is the
set of kept commits' sequence numbers. When the volume replaces or deletes a
block whose pointer has birth `b`, while making checkpoint `k`:

- if no member of `K` lies in `[b, k)`, the block is freed (table 6 under `k`);
- if the block is a chunk of a file marked `NO_HISTORY` (6.1), it is freed
  the same way, whatever `K` holds;
- otherwise the item `04, volume, k, b, address → blocks` is added.

When commit `r` is dropped, with `p` the kept commit before it (0 if none) and
`n` the kept commit after it (there always is one: the head commit is never
dropped): every dead-list item with `r < k ≤ n` and `p < b ≤ r` is removed and
its block freed.

Why it is right: a block born at `b` and killed at `k` is reached by exactly
the commits in `[b, k)`. It is needed while `K ∩ [b, k)` is not empty.
Dropping `r` empties that set exactly when `r` was in it (`b ≤ r < k`) and no
other member is (`p < b` and `k ≤ n`).

What it rests on, and what must therefore never happen: **a pointer is never
copied.** A block is reached by one line of commits from its birth to its
death. Copying an old pointer into the head (the note's first description of
`restore`, a file clone, a branch) would make the block live again after it
was listed dead, and the rule above would free it under the head. Version 1
has no operation that does this; a later version needs a count for shared
blocks (note D9) or a feature flag for branches (the note's rule for them).

Invariants the checker verifies at a root, for every block run a kept commit
reaches, with `first` and `last` the oldest and newest kept commits that reach
it:

- the commits that reach it are all the kept commits from `first` to `last`;
- its birth `b` is at most `first`, and no kept commit lies in `[b, first)`;
- if `last` is the head commit it has no dead-list item; otherwise it has
  exactly one, with its `b` and its length, and `last < k ≤` the kept commit
  after `last`;
- there is no other dead-list item.

"Reaches" leaves out the chunk items of `NO_HISTORY` files in every commit
but the head (6.1): those are reached by the head alone, have no dead-list
item, and the second invariant (no kept commit between birth and first
reach) is not asked of them, since the commits between are exactly the ones
that no longer count.

## 10. What is kept in memory only

Nothing a reader needs. Handles, rights, open transactions and the conflict
log are not stored. A transaction that was not part of a completed checkpoint
is not on the disk in any form.

## 11. The reference model

The specification the property tests and the crash tests compare the store
with (`fs/src/model.rs`, a few hundred lines, no disk).

```
 Model   = { objects: id → Object, next id, seq, commits: seq → Snapshot,
             pins: name → seq }
 Object  = File { bytes, attributes, links, created, changed, marks }
         | Dir  { entries: name → id, attributes, parent, created, changed }
 Snapshot = the objects map as it was at that checkpoint
```

- **An operation** (`create`, `mkdir`, `remove`, `rename`, `link`, `write`,
  `truncate`, `set attribute`, and the reads) is a function on the objects
  map with the store's rules of section 6 and its errors, and nothing about
  blocks: a file is a byte vector, a hole is zeros.
- **A transaction** is a list of operations applied to a copy of the head; at
  commit the copy replaces the head. Each operation must answer what the
  store answered when the transaction ran it; a store that reports `CONFLICT`
  leaves the model's head alone.
- **A checkpoint** that the store numbers `k` stores the head as `commits[k]`
  and sets `seq = k`. An object changed after that carries `changed = k + 1`.
- **A crash** (and a reopen without a checkpoint) sets the head back to the
  newest commit.
- **History**: `open_at k` reads `commits[k]`; dropping a commit removes it
  from the map; a pin is a name for a member of the map.
- **Marks** (6.1): in `commits[k]` read as history, a `NO_HISTORY` file has
  its facts and attributes and no bytes, and a read of it answers
  `NO_HISTORY`. A commit that alone holds a version of a `NEVER_PURGE` file
  (`Model::holds_never_purge`, the rule of 6.1 on the snapshots) is never
  dropped: a `drop` of it answers `NEVER_PURGE`, and the store's own drops
  to make room are checked against it.

The oracles:

1. *Refinement.* After every operation the store's answer equals the model's;
   after every transaction, checkpoint and reopen the store's whole tree
   (names, kinds, bytes, attributes, link counts, sequence numbers) equals the
   model's head, and the tree as of every kept commit equals that snapshot.
2. *Crash refinement.* For a run that made checkpoints `c1 … cn`, and a crash
   after the `i`-th device request: the device, with any subset of the writes
   since the last completed flush kept (whole, or torn at a sector), opens;
   the checker passes; and the store equals the model as it was at `cj`, with
   all of `cj`'s history, for `j` = the last checkpoint acknowledged before
   request `i`, or `j + 1`. Nothing else is allowed.
3. *Reachability.* Section 8's partition and section 9's invariants, after
   every checkpoint.
4. *Damage.* With any bytes of the device changed: nothing panics or runs
   without end; whatever is read is what the model says or an error; a pool
   opened read-only writes nothing; and the scrub names every damaged run
   that the root in use reaches.

Where they are run (`fs/tests`): 1 and 3 in `model.rs` (random transactions,
races, checkpoints, pins, drops, reopenings, on an empty volume and on one
with trees of several levels); 2 in `crash.rs`, for every prefix of the
request log of each scenario, with the pending writes all kept, all lost,
each lost alone, each kept alone, every subset when few and random subsets
otherwise, and the write in flight torn at sector boundaries from either end
or turned partly to noise, with and without `FUA`, and with a second power
cut during the writes that follow recovery (the scenario `marked_files`
rewrites, removes and remakes a `NO_HISTORY` file and holds commits with a
`NEVER_PURGE` one, with freed blocks written again); 4 in `corrupt.rs` and in the fuzz
target `fuzz/fuzz_targets/fs.rs`, which can also tell the store not to
compare hashes (`cfg(fuzzing)` only) so that changed nodes reach the code
that reads them. `tests/data/golden-v1.txt` is the byte-exact image of a
small pool; a change to it is a format change.

## 12. Where this document changes the note

Each is also recorded in the note at the place it changes.

1. **A root slot is a 4096-byte block, not a 512-byte sector** (note 5.5).
   The note has all addresses in 4 KiB units and a 512-byte root record. On a
   device whose logical block is 4096 bytes, eight records in one block would
   be rewritten together, and a torn write of the newest would destroy the
   seven before it, in both rings, since both are in flight together. One
   record a block costs 512 KiB of rings and removes the case. The record is
   still the first 512 bytes, so on a 512-byte-sector device it is written in
   one sector.
2. **`restore` cannot share old chunks** (note 6.2, 6.4): section 9.
3. **Pointer addresses are an identity map in version 1** (note 5.4):
   section 2.
4. **One copy of metadata** in version 1 (the note puts two copies in F2).
5. **The write epoch is only counted** in the root record. The note's "made
   durable before any other write of that opening" is needed by the nonce and
   comes with encryption.
6. **A second table for blocks waiting for reuse** (table 6). The note's
   reuse delay needs it on disk: a pool reopened at root `k` must not reuse
   what `k` freed.
7. **A directory's record does not change when its entries do**, and a
   directory record names its parent (needed to refuse moving a directory
   into itself without a search).

8. **Two transactions that write the same file conflict**, whichever bytes
   they write. The record (size, change stamp) is one item and both change
   it. Entries of one directory under different names do commute (7).
9. **`link` refuses to give a directory's holders more than the caller
   holds**: the file handle's rights must include the directory handle's.
   Otherwise a holder of a read-only file handle and a writable directory
   could look the file up again with the directory's rights.
10. **The block device is a synchronous trait** (`read`, `write` with `FUA`,
    `flush`, `info`) in F1, not the note's request state machine. The store
    is driven by one caller and has no thread of its own; the ring protocol
    of F4 goes behind the same four calls or replaces them then.
11. **Not in F1**: `restore` and hole punching as operations (a file is
    truncated and written again); `diff` scoped to a directory (it is of two
    whole commits, and skips shared subtrees); branches, encryption, mirrors,
    repair, quotas (all F2, as the note has them).
12. **The free and waiting tables are read whole at opening**, and the
    checker walks every kept commit in full. Both are linear in what the pool
    holds and will want to be lazy before pools are large.
13. **An object identifier is never used again**, and one handed to a
    transaction that aborts is skipped while the pool stays open (the volume
    record's counter moves only at a commit that created something).
14. **A writable open refuses an older root** when the newest root's trees
    do not read, unless it is told to go on; a read-only open uses the older
    root (section 7). The note's 5.5 said only "the previous one is tried".
    Decided by the owner (`docs/review-2026-12-15.md` 12o.1); as first built,
    a writable open stepped back and wrote on, and left the newer root
    records in the rings.

15. **Two per-file marks, `NO_HISTORY` and `NEVER_PURGE`** (6.1), which the
    note does not have: it has history per volume only (5.3, 6.3). Decided
    by the owner (12p). They are bits of the object record, not attribute
    items, so that every reader of a record has them without a second
    lookup; "the file's attributes" in 12p is read as "what the file's
    record says of it". They come with the `incompat` feature flag
    `FILE_FLAGS` and no change of format version: a pool without marked
    files is unchanged.
16. **`NO_HISTORY` is fixed when the file is made.** 12p says a file "can
    be marked"; marking an existing file later would leave older commits
    whose records lack the mark naming blocks that are then freed, and a
    reader of those commits could not tell freed from damaged without a
    list of such objects on disk. To change the mark, make a new file.
17. **`NEVER_PURGE` keeps whole commits**, because a version exists only
    inside a commit (6.1, "Cost"). 12q's "never-purge files are skipped" is
    built as "a commit that alone holds a version of one is skipped".
18. **Retention asks a confirmed clock and takes a share a pass** (5.1,
    owner's decision 12r); the disk-full rule is oldest first with no
    protected window (section 8, 12q). The note's 6.3 has neither; the F3
    review's F-16 (a floor of recent commits) and F-17 (age counted on time
    in use) are answered by these two decisions instead.
19. **`rename` across two directory handles needs the source handle's
    rights to include the target's**, as `link` does (item 9; F3 review
    F-9).

## 13. What a reader must refuse

- A label or root record whose magic, hash or length is wrong; a format
  version other than 1; a pool identifier in a root record that is not the
  label's.
- Any `incompat` bit it does not know: refuse. Any `ro_compat` bit it does
  not know: open read-only or refuse. Unknown `compat` bits are ignored.
  Version 1 knows one bit, `incompat` 0 (`FILE_FLAGS`, 2.2); every other
  set bit is unknown.
- A device smaller than the label says, or a label whose geometry is not
  section 2's.
- A pointer with an unknown hash algorithm, compression, kind or encryption;
  with non-zero reserved bytes or, in version 1, a non-zero nonce; with a
  length its kind does not allow; or whose run leaves the data area.
- A block whose BLAKE3 is not its pointer's. Never returned to a caller.
- A node whose magic, level (against its pointer), birth (against its
  pointer), tree byte, used length, item bounds or key order is wrong, whose
  bytes after `used` are not zero, whose level is above 12, or whose child
  pointers are not of the level below or are born after the node.
- A record (volume, commit, object, entry) of the wrong length or with
  non-zero reserved bytes, an unknown object kind, a chunk shift outside
  12..20; an object record with a flag bit above 2, with any flag on a
  directory, or with `INLINE` and `NO_HISTORY` together.
- The content of a `NO_HISTORY` file through any commit but the head: the
  answer is `NO_HISTORY`, and the chunk items are not followed (6.1).
- Free or waiting runs that overlap, touch a neighbour of the same table
  (free runs only), or leave the data area.

A reader that refuses says so with an error. It does not guess, repair, or
fall back to a different interpretation; opening falls back only to an older
root, and for writing only when told to (section 7).
