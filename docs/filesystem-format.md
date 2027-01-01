# The file system's on-disk format, version 1

Status: **accepted**, 2026-12-18, the companion of `docs/filesystem.md` (the
"note" below). The `EXPERIMENTAL` flag stays until a version is declared
stable. It is stage F0 of the note's plan (section 24) and item 1 of its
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
  commit that alone holds a version of a never-purge (kept) file (section 6.1).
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

### 5.3 What a note says of the time

The wall-clock seconds of a commit are what its writer's clock read, right or
wrong. Where the writer knows what that clock rested on, and the commit has
no note of its own, the note may say it (the first commit of a new pool, and
the host tool's, do not):

| Note | The clock |
|---|---|
| `time=hw` | the machine's own, its zone not known |
| `time=hw-zone` | the machine's own, read with a zone that was given |
| `time=hand` | typed by a person |
| `time=net-unproven` | from the network, with no proof of who sent it |
| `time=net` | from the network, authenticated |

After the word may stand `,±Ns`, a bound on the error: `N` is 1 to 10 decimal
digits, in seconds (`time=net,±1s`; `±` is U+00B1). Nothing else may. The disk's
file service writes it where the clock's reading has a bound (rounded up to a
second, and no more than 9999999999); a reader checks its form and today does
not use it. A source of time that the writer does not know gets no note.

- The note is a claim by whoever wrote the commit, not proof. No decision that
  drops or keeps data rests on it.
- A reader takes exactly these forms. Any other note, the empty one included,
  means that nothing is known of the clock; it is never an error. Notes that
  people or other writers set stay as they are and are such notes, unless one
  has exactly one of these forms: it is then read as the claim it makes.
- A commit with no wall-clock time (`i64::MIN`) gets none of them.
- The record's layout is as before, and no feature flag goes with this: a
  build that does not know the forms opens the pool and shows the times bare.

The **boot identifier** of the record is 16 bytes. Commits with the same
identifier, not zero, are meant to be of one boot of the machine and to share
its monotonic clock. Zero says nothing: it is what the host tool writes, and a
file service that was given no identifier. The disk's file service of Nacre is
given one that the root task draws once a boot, random where the generator was
seeded. Builds before this convention wrote the times of the service's start.
Nothing reads it today.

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

**`NEVER_PURGE`** (a *kept* file): it is not removed, and a commit that
**alone holds a version** of it is never dropped, neither to make room
(section 8) nor by retention (5.1); `drop` of it by name answers `NEVER_PURGE`.

- Commit `r`, with `p` the kept commit before it (0 if none) and `n` the
  kept commit after it, alone holds a version when some file's record in
  `r` has a changed-at sequence greater than `p`, is not the record `n` has
  for that file (which includes `n` not having the file), and the file is
  kept. A record's changed-at moves with content, attributes, link count and
  the mark itself, so this is the file's version in every sense the store
  has.
- **The file as it is now says whether it is kept**, not the version: the
  versions from before the mark are held too, and clearing the mark releases
  all of them. A file that is gone holds nothing: a kept one is not removed,
  so its mark was cleared first.
- **Removing** the last name of a kept file is refused (`NEVER_PURGE`), inside
  a transaction too; `RENAME` replaces nothing, so nothing takes its name. It
  can be written, truncated, renamed and given another name. `NO_HISTORY` is
  not set on it.
- (Owner, 2026-12-31, in place of `ADMIN`: the shell holds both and is not
  given `ADMIN`.) The mark is set with the right to write and cleared with the rights to write
  **and to the history**, after the file is made too. Either is a change to
  the file.
- Cost, stated plainly: a commit is the whole volume. A commit kept for one
  marked file keeps every other file's blocks that only it reaches. Marking
  a file that changes often pins much of the history; the mark is for data
  that changes rarely. Per-file version lists that would avoid this are a
  different format. Section 14 is that format. It is accepted, and version
  1 is unchanged.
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
checkpoint with nothing at all to write does nothing, except the first after
an opening (below, "The root an opening reads is in doubt").

A checkpoint may write pool-tree nodes and `FLUSH` before step 2 is done, so as
not to hold them all, and write one of them again **at the same place**: no root
names that place yet (`design-checkpoint-memory.md`).

The writer never issues two writes to the same block without a completed
flush between them: every block it has written is reused only through table 6
(section 8), but for a pool-tree node of the checkpoint being made, above. So between two flushes the writes are a set, and the device may
keep any subset of it, whole or torn, in any order.

**Opening.** Read the label. (When neither block 0 nor the device's last
block holds one, the pool may end before the device does. A host tool, never
the file service, then searches for the second copy from the end down: the
label that names the block it lies in as the pool's last, carries the pool
identifier of ring A's roots, and has behind it a ring B holding one of them
in the same slot. It gives up where the device is gone or 128 blocks in a row
do not read, and a label or a ring A root of a newer version is reported and
nothing older taken. Two limits: where ring A is gone too, as with the start
of the partition wiped, nothing is searched; and `nacre-fs put` does not
search, so `info` may open a pool that `put` calls not formatted. The tool's
`rollback --allow-rollback` does search, and so writes to such a pool.) Read all 128 slots. A slot holds a candidate if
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

**The root an opening reads is in doubt.** It may be in the drive's volatile
cache and nowhere else: its writer was reset before the flush after it, or
that flush failed and gave the write up while reads go on showing it (a later
flush then succeeds and says nothing of it). No flush by the opener can tell.
So until it has written a root of its own and had it flushed, nothing is said
to be durable (`Fs::durable_pending`) and no waiting run is made free (section
8).

**An instance's first root** is as a rule a checkpoint like any other (steps 1
to 4), written at the first one asked for, also when nothing changed: the pool
tree is then written again, so the root has a tree of its own and damage to it
leaves an older tree to step back to. It takes blocks only from what the
tables of the root read call free, which the argument below shows to be safe.
Two things differ. A `FLUSH` comes **before its first write**, since an
instance before it may have written the same blocks and never flushed them.
And the root record is written **ring A first, then `FLUSH`, then ring B and
`FLUSH`** (with `FUA`: A, then B), not both at once as in step 4: its slot may
be the one that holds the newest root on the medium, 64 sequence numbers back,
after that many roots were lost, and one copy of that record must stay whole
until the new one is durable. No later root of the instance has the same need:
the one before it is its own and durable.

**Before the first change** the writer does more where the pool needs it: where
a transaction does not fit without the runs that wait, where little room is
left without them, or where so many are past their time (more than 64 runs, or
more blocks than the tables call free) that the tables would fall behind. It
then writes two checkpoints: the first root, and one that records as free what
the first made free. Instances that each write one root never record it, so
without this the tables' free space would only shrink.

**Where there is no room for a tree** the first root is a copy of the record
read, under sequence `k + 1`, with the write epoch counted and the time now:
the same trees, the same `free` and `waiting`. It takes no block of the data
area, so a full pool can always write it. It is not a checkpoint of trees: it
shows nothing about whether the data area takes writes (`Fs::checkpointed`).
Only a pool with no room at all for a tree writes these, one an opening, and
such a pool's ring can come to hold roots of one tree only.

The engine writes nothing for an opening that is only read. A boot of the
system does write: the root task sends `SYNC` to the file service's first
start before ending it (`finish_first`), and so does `off`.

**Nothing the newest durable root names is written over, however many roots
are lost.** Let `D` be the newest root on the medium. A root written after it
on the way to any later opening is a descendant of `D`: it was read and
written on, any number of times. Claim: no such root lists as free, and no
instance writes, a block that `D` names.

- A block `D` names is, in `D`'s tables, neither free nor waiting. A
  descendant that replaces it frees it at some `s > D` and holds it in table 6.
- A waiting run is made free only by an instance that has had its own root `k`
  flushed, and then only if `s <= k - 3`. A flush that succeeds is true for
  what was written since the last one that failed (note 4.3, rule 6), and the
  instance's root and everything it names were; so `k` is on the medium and
  `k <= D`, `D` being the newest there. Hence `s <= D - 3`: not a block `D`
  names, and not one of a run freed after `D`.
- A block allocated and given up before a write goes back to the free table,
  where it was.

So a descendant writes only blocks that are free at `D` or were freed at
`D - 3` or earlier. This does not count lost roots. It holds when one instance
writes several roots whose flushes succeed (each is then a later `D`), and
after a flush that failed: the pool is failed, and whatever opens it again, in
the same instance of the service or another, begins with no root of its own.
The trees of every root record are on the medium, since the record is written
only after the flush that covers them succeeded (steps 3 and 4)
(`fs/tests/crash.rs`, `roots_lost_in_a_row`).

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

Content is also written **ahead of the checkpoint**, once what is committed and
not written passes `DIRTY_LIMIT` (2 MiB): without a flush, to blocks that are
free, and named by nothing on the disk until a checkpoint. An instance that has
not flushed yet flushes before the first such write, as above. The cost: a
block written ahead and replaced before the checkpoint is not written again
until after it, so a file of more than 2 MiB rewritten in place over and over
without `SYNC` takes new blocks each time, and on a small pool that can cost
kept history.

## 8. Free space, and blocks waiting for reuse

Table 5 holds the free runs of the data area: sorted, not overlapping, not
touching (touching runs are merged). Table 6 holds runs that were freed at
checkpoint `s` and may not be reused yet.

- A block freed while making checkpoint `s` enters table 6 under `s`.
- After **this instance has written root `k` and had it flushed**, the runs
  of table 6 with `s ≤ k - 3` are free. Opening a pool frees none: the root
  read may not be on the medium (section 7). The tables on disk say so from
  the instance's next root on. So a block freed at `s` is first written again
  after a root `s + 3` or later is durable, and may wait longer. The checkpoints
  `s` to `s + 3` are not written over before that; where some of them are
  copied roots (section 7), which share the trees of the one before, there
  are fewer distinct trees among them (note 5.5).
- A read-only open shows the tables as they are: what is due stays counted as
  waiting. A writable one that has not written its first root counts what is
  due as free in what it reports (`INFO`): it can have it before any change
  that needs it.
- **So only an instance's first root, and a root that was never followed by
  another of its instance, holds runs older than three checkpoints.** A first
  root has a write epoch the root before it has not. A checker faults an older
  run in any other root. In a first root it cannot say how old a run may be
  (the record does not say when its trees were made); a run that is never
  freed shows at the instance's next root, and the tables must still be exact.
- **Older builds.** The layout, the version and the feature bits are as they
  were. A build from before this rule opens such a pool and frees `s ≤ k - 3`
  as it opens, at whatever age; its checker reports `a run freed at S is still
  waiting at K` for a first root that holds older runs. That report is not
  damage. Such a build has the fault this rule removes. (Changed 2026-12-29,
  approved by the owner.)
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

**What a removal can count on.** A transaction that only takes away (a
removal, or a file cut at a chunk's end) needs no new data, only copies of
the nodes on the paths to what it changes. The writer counts those nodes; an
estimate from the number of items asked for more than the whole reserve of a
small pool, and a full pool then refused every removal for good. For an
addition the writer also asks that the reserve lie in runs where nodes fit,
not only that the blocks are there.

A removal that would fit in the reserve **gives up old history first**, the
oldest commits, 8 or more at a time, as an addition does, so that the reserve
is whole again for the next one; it uses the reserve itself only where no
history is left to give up. For the same end it first writes a checkpoint of
whatever is not yet durable. A removal with no chunk waiting to be written,
and a checkpoint that only frees what waits, ask for no more node places than
the pool's own tree can need.

On a full pool this costs checkpoints, each with its flushes: a durable removal
there takes several, not one (measured: about 8 in format 1 and 6 in format 2,
on 8,192 blocks). Making fewer of them refused removals, so it is left so.

In version 2 what an addition needs for the version that is past is counted
again after room is made: the checkpoints that make it can turn a version that
was only in memory into a past one.

A removal can still be refused (`NO_SPACE`, and the pool goes on):

- where pins hold the space: what they hold is not given up, and taking the
  pin away makes room;
- in version 2, where the file is long in chunks: a removal or a cut writes
  all the file's chunk items again for the version that is past (about 128
  bytes a chunk, in nodes that may be half empty), and a full pool may not
  hold that beside a file of thousands of chunks. Removing other files makes
  room;
- on a full pool, among removals that are not each made durable, while what
  earlier ones freed still waits for its checkpoint.

Giving a commit up writes nodes too. Where the free places cannot hold them
the drop is refused (`NO_SPACE`, nothing changed) instead of begun: a change
that runs out part of the way fails the pool. Making room then goes on to the
next commit, which may hold less. Each refused drop costs a count of what it
would have written, so after eight of them it stops looking: a commit behind
those, which could be given up, can stay untried, and the write be refused.

All of this is a rule of the writer, not of the format.

A chunk and a node are each one run of blocks, so free blocks in pieces
shorter than a chunk are of no use to it. The writer admits a commit only if
the free runs hold places for the longest run it must write, enough for that
commit and for what earlier commits have not yet written; a pool is never
failed by a checkpoint that finds blocks but no run (found by the
measurement, not by a test). Nothing in version 1 moves data to join free
space: a pool whose pinned history is scattered can refuse a large chunk
while it has blocks. Moving segments is the note's stage F2.

This also means that at one fill level a pool that was opened again can refuse
an addition that one kept open takes, and the other way round: the two have
freed and allocated in a different order, so the same number of free blocks
lies in different runs. It goes both ways and nothing is lost by it: the tables
are exact either way (measured over 74 levels of a 384-block pool).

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

The file service over a damaged drive is fuzzed by `files_damage`
(`fuzz/fuzz_targets/files.rs`). Whatever reads wrongly:

- nothing panics or runs without end, and what is answered as `OK` is what
  the model holds: damage is answered `CORRUPT` or `FAILED`, in the file it
  is in, and a transaction a change met it in is given up;
- within one instance of the service, no opening goes back to before a
  durable checkpoint: one that would is refused (section 10 of the service's
  note);
- a new instance goes back only if both copies of the newest durable root
  record read wrongly, or, reading only and saying so, if its trees do;
- an opening for reading only writes nothing; where the checker and the
  scrub both report nothing, everything reads (the checker reads no file
  content; the scrub does).

**Both copies of a root record lost** (section 7 cannot tell this from a
power cut). A new instance takes the older pool, writable, and says nothing.
Then what still holds is: no panic, no unbounded run, no bytes that fail
their hash answered, and the pool it shows is a whole earlier checkpoint.
What was durable after it is given up, and is written over as the instance
goes on. If the copies of **two or more** of the newest records are lost and
later read right again, a record of the abandoned history can have the
higher sequence number and be taken for the pool: it then shows as that
checkpoint was, with `CORRUPT` for what has been written over since. And a
pool **every** one of whose written root slots reads as not being a record
is taken for a format cut before its first checkpoint, and formatted again
where the caller allows a format (`files/src/open.rs`, `may_format`); for a
pool only a few checkpoints old that is a few blocks in each ring.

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
   what `k` freed, and it reuses nothing that waits until it has a root of
   its own on the medium (section 8; owner's decision, 2026-12-29).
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
    Section 14 is the format where item 16's mark may be set on an existing
    file and item 17's mark pins only that file's versions. It is accepted.
    Version 1 does not do it.
18. **Retention asks a confirmed clock and takes a share a pass** (5.1,
    owner's decision 12r); the disk-full rule is oldest first with no
    protected window (section 8, 12q). The note's 6.3 has neither; the F3
    review's F-16 (a floor of recent commits) and F-17 (age counted on time
    in use) are answered by these two decisions instead.
19. **`rename` across two directory handles needs the source handle's
    rights to include the target's**, as `link` does (item 9; F3 review
    F-9).
20. **The boot identifier and the wall time** (note D17): the identifier is
    drawn once a boot and not at each start of the service, and a commit holds
    its wall-clock seconds itself, with what they rest on in its note, not in a
    table by boot (section 5.3).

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

## 14. A version holds only its file

Accepted 2026-12-17. The proposal was committed the same day (`90dc443`).
The hostile read is `docs/review-filesystem-format-14.md`, by a reader who
did not write this section. It found P-1 to P-8. They are fixed in the
commit that accepts the section. This section does not change version 1.
A version-1 pool is the bytes sections 1 to 13 describe, including a pool
that has never held a marked file, and including the golden image. The crate
still writes that. The byte layout below is not a format already built.

The owner asked (`docs/review-2026-12-15.md` 12v.3) for a kept version to
hold that file's data and nothing else, "more like a git repository", and
(12v.4) for `NO_HISTORY` to be settable on a file that already exists.
Version 1 does neither: a commit is the whole volume (6.1), and the mark is
fixed when the file is made (section 12, item 16). 12v.3 puts the change
with the F2 work, before any real data.

### 14.1 Format version 2

A pool is this format when the format version in its newest root record is
2. The label stays version 1, both copies, and is not rewritten. Section 2's
geometry does not change. The label is written once; rewriting it would open
a second crash window for no new fact. The root governs, which section 2.2
already says of the feature flags.

This is a new format version, not an `incompat` bit on a version-1 root.
`FILE_FLAGS` can be a bit because a pool with the bit clear is the old
bytes, and sections 5 to 9 still describe a pool with the bit set. Here a
chunk is not kept by section 9's dead list, marked file or not, so a clear
bit would not mean version 1. One version number must not mean both layouts.
No new feature bit is defined. `incompat` bit 0 stays `FILE_FLAGS`, with the
meaning in 2.2, on a version-2 root that holds a marked file. A version-2
root with the bit clear is still not a version-1 pool.

A version-1 reader refuses a root whose format version is not 1 (section
13). An unknown version on the newest candidate ends the search, and an
older root is not opened (section 7). The reader therefore refuses the pool.
It does not ignore the new version, and it does not mount the
pre-conversion root and write on it.

A reader that implements this proposal accepts a label of version 1 with a
root of version 1 or of version 2. A version-1 root is sections 1 to 13;
offset 208 is reserved and zero, and is not a pointer. A version-2 root is
this section. Any other label version, any other root version, or an
`incompat` bit the reader does not know, refuses the pool. That root is not
skipped so that an older one can be opened. `EXPERIMENTAL` stays set.

The root record is section 2.2's, except the fields below. The hash is still
over bytes 0..480, so it covers the new pointer.

| Offset | Size | Field |
|---|---|---|
| 8 | 4 | format version: 2 |
| 208 | 88 | pointer to the object tree's root; kind node |
| 296 | 152 | reserved, zero |

Version 2 has one volume, as version 1 does, which is why the pointer sits
in the root. This is not a layout for several volumes.

Opening a version-2 root loads that object tree as well as the volume,
commit, free and waiting tables (section 7). Opening does not convert a
pool and does not set a mark. The only write an opening makes is still the
rollback override of section 7.

### 14.2 Two trees

The **object tree**, named by the root's pointer, has tree byte 2. It holds
files and no directories: the current version of each file, and every past
version that is still held (14.5). A node it replaces goes to table 6, as a
pool-tree node does, and not to the dead list. Only the newest root reaches
the current object tree. An older root in the ring reaches the previous one
until the reuse delay, like any replaced node (section 8).

The **snapshot tree**, named by the commit record's pointer, has tree byte
3. The commit record's layout does not change; the pointer no longer names
a tree of file bytes. The snapshot holds directory records, directory
attributes, directory entries, and a file stub. It holds no file attribute,
no inline file and no chunk pointer. Unchanged snapshot nodes are shared
along the one line of snapshots. Section 9's dead list applies to those
nodes only. A dead-list item that names a chunk is damage.

A commit's id is still the hash of its record. The id fixes that snapshot:
the names, the stubs and the version numbers. It does not fix chunk bytes.
The object tree does. A pin is still a name for a sequence (table 3).

Tree byte 3 is defined only here. A version-1 reader would refuse the node,
and does not see it, because the root version has already refused the pool.

### 14.3 A file version

A file version is the object id together with the changed-at sequence in its
object record. That sequence already moves when content, attributes, the
link count or a mark changes (6.1). A past version's record is not rewritten
after the checkpoint that stops it being current. While the version is held,
the stub that names it equals that record.

The object record is still 64 bytes. On a version-2 file the reserved tail
is used as follows. A directory record, which occurs only in a snapshot
tree, leaves these bytes zero.

| Offset | Size | Field |
|---|---|---|
| 0 | 48 | section 6's fields, through the key id |
| 48 | 8 | content sequence |
| 56 | 8 | reserved, zero |

Section 13 refuses non-zero reserved bytes in an object record. That does
not apply to offset 48 of a version-2 file record. Offset 56 is still zero.
A directory record is unchanged from section 6, so the whole tail is zero.

The content sequence names the version that stores this version's bytes. It
is at least `created` and at most this record's changed-at. When the two
are equal, the items are on this version: the current keys, if it is
current, otherwise its `06` keys. A file may have several content
sequences. Each sequence's `04` and `05` items sit on exactly one version,
the one whose changed-at equals that sequence. No other version of that
sequence has those items. A later change that does not change the bytes (an
attribute, a link, a mark) writes a new version with no chunk pointer and
no inline item; the content sequence names the version that has them. Two
kept contents of one file are two sequences, and both are stored, including
a chunk run they share. A chunk run may be named by more than one version
of that one file, and by no other file, by no snapshot, and by no
dead-list item. Size and chunk shift agree. The `INLINE` flag is the
content owner's, and it is copied onto every version that shares that
content sequence. A reader chooses chunks or inline from the owner's items
only. The two marks and the link count are read from the version that was
asked for. Attributes are read from that version. The bytes are read from
the content owner.

At one durable root a chunk pointer is not in any snapshot and not on the
dead list. Section 9 forbids copying a pointer onto another file, into a
snapshot, or onto a run that is already dead or waiting: the copy makes the
block live again, and the dead-list rule then frees it under a keeper that
still names it. Naming the same run from two versions of one file is not
that copy. A run is freed only when no remaining version stores its
address.
Rewriting a leaf writes the pointer into the new leaf and retires the old
leaf to table 6. That is the usual copy-on-write of a node, not a second
keeper. A chunk pointer's own birth stays the checkpoint that wrote the
chunk. It may be older than the leaf that now holds the value, and it is
not newer than the version that owns it. The "born after the node" refusal
is about a node's children (section 13), not about this value.

A `NO_HISTORY` file is still never inline. When it has bytes, they are a
chunk run. An empty one has no chunk.

Keys of file `id` in the object tree. Sequences and offsets are
big-endian, as other keys are. The current version uses section 6's keys. A
past version puts the same tail under `06` and its sequence, so versions
sort in order.

| Key | Value |
|---|---|
| id, `01` | current object record |
| id, `02`, name | a current attribute |
| id, `04`, offset (8) | chunk pointer, only if the current version stores the bytes |
| id, `05` | inline bytes, only if the current version stores them |
| id, `06`, sequence (8), `01` | that version's object record |
| id, `06`, sequence, `02`, name | that version's attribute |
| id, `06`, sequence, `04`, offset | that version's chunk pointer, only if it stores the bytes |
| id, `06`, sequence, `05` | that version's inline bytes, only if it stores them |
| id, `08` | empty value: `NO_HISTORY` was set on this file after it existed (14.6) |

A version-1 key is at most 264 bytes (section 4). A past attribute's key is
the id, `06`, the sequence, `02` and the name: 18 bytes plus a name of up
to 255, which is 273. A version-2 object-tree key may be 273 bytes. Section
4's 264 does not refuse those keys. The version-1 maximum is not raised.
The leaf can hold the item. The node is 16384 bytes, and the value is at
most 4096.

A directory id is refused here, as is any other kind byte. A `04` or `05`
on a version that is not the content owner of its sequence is refused.
`INLINE` together with `NO_HISTORY` is still refused.

### 14.4 A snapshot names file versions

A snapshot is the commit record and its snapshot tree. It is a named set of
file versions, plus the directory entries that held them. It is not a second
copy of the volume tree, and it does not keep file blocks on its own: while
it is kept, the versions it names are held in the object tree (14.5), and
when it is dropped those holds go unless something else holds them.

The file stub is one object record, key `id, 01`, and that file has no
other key in the snapshot. Directory keys are section 6's: `01` the
record, `02` an attribute, `03` an entry. An entry is still an object id
and a kind. Listing the snapshot reads its `03` items and no others. A
folder listed as of that snapshot therefore shows the entries it had then
(12s): a file moved out later is still listed, and a file moved in later is
not. The file's versions stay under its object id, including after a move.
No back-reference is added.

Where the version is held, the stub equals that version's object record,
and the head snapshot's stub equals the current record. Snapshots are one
line, as in version 1. Branches stay out for the same reason as in section
9: a block's keepers would no longer be one interval.

The volume record's layout does not change. On a version-2 root the counter
at offset 32 counts the blocks the object tree reaches and the blocks the
head snapshot reaches. Those two sets share no block. Held past versions
are in that number, because the object tree reaches them. The counter at
offset 40 counts the dead list, which is snapshot nodes the head does not
reach, so it shares no block with offset 32 either.
Neither is the note's split into bytes the head uses, bytes only history
uses, and bytes only pins hold. This proposal adds no field for that split.

### 14.5 Dropping a snapshot, and what `NEVER_PURGE` pins

Held versions are this set, and no others. If the file exists, its current
version is in the set, stored as the current keys and not under `06`. A
file whose current record has `NO_HISTORY`, or that has key `08`, has no
past content in the set. The three lines below do not put content there.
Setting that mark removes the file's `04`, `05` and `0A` items even when a
past record has `NEVER_PURGE` (14.6). The past record and its attributes
stay.

- Every past version a kept snapshot names. The snapshot's sequence lies in
  `[changed-at, death)`, death being the sequence of the checkpoint that
  replaced or removed the file.
- Every past version of a file that is kept **now** (its current record has
  `NEVER_PURGE`), as in 6.1: versions from before the mark too, and none once
  the mark is cleared. Setting it does not bring back a version already
  dropped. Until 2026-12-31 this line asked each past record's own mark, so
  that clearing released nothing. Format 1's rule (6.1) is the owner's
  decision; format 2 follows it so that `keep` means one thing.
- The content owner of any version already in the set, repeating. A content
  sequence that names the version itself adds nothing. The chain runs only
  backward, so it ends.

A past version in the set is present under `06`. One that is not goes at the next drop of a commit,
and until then may still be there; after it it is absent,
except the record and the attributes 14.6 keeps when it sets `NO_HISTORY`.
That drop's checkpoint removes it, and removes a content
owner that the set no longer reaches. The chunk runs that owner stored, and
that no remaining version stores, go to table 6 under that checkpoint's
sequence. Record, attributes and content go in the same checkpoint. A
version held only by the mark, or only as another's content, has no row
left in the held table once the commit that named it is gone, so a drop
also removes every past version that nothing holds. The past records and
attributes of a removed file that was converted with `NO_HISTORY` (14.6) stay,
also once no commit names them. Section 8's delay is unchanged. Inline bytes of a dropped version
sit in an object-tree leaf; the leaf is rewritten without them and the old
leaf goes to table 6. Snapshot nodes follow section 9, and only snapshot
nodes do. A dead-list item is a record of a snapshot node an older snapshot
still reaches. It is not a second occupant of the block.

Which past versions a snapshot names is pool-tree table `0A`, so finding
them is a range scan. Tables `07`, `08` and `09` stay reserved (section 5).

| Key | Value |
|---|---|
| `0A`, volume (8, BE), death (8, BE), birth (8, BE), object id (8, BE) | chunk blocks that version stores (8) |

Birth is the version's changed-at. The value is little-endian, as other
table values are: zero when the version does not store the bytes, otherwise
the number of blocks in its chunk runs. An item is present exactly when the
version is past and some kept snapshot names it, and the file's current
record does not have `NO_HISTORY` and key `08` is not set. Dropping snapshot `r`,
with kept neighbours `p` before it and `n` after it, selects items with
`p < birth ≤ r` and `r < death ≤ n`, the same bounds as section 9. Those
versions have lost their last snapshot. A selected version that the set
above still holds loses the `0A` item and keeps its `06` items. A selected
version the set does not hold is removed, and the content owner it named is
removed in that same checkpoint if nothing remaining holds the owner. That
walk is one file's chain, not a walk of the pool.

Dropping a snapshot, including one that version 1 would have kept only
because one file is `NEVER_PURGE`, frees every block no remaining file
version holds: the snapshot nodes section 9 releases, and the chunks of
versions that leave the set. Another file's chunks are not among them.
12v.3 is what removes the version-1 answer: `drop` of that snapshot does
not answer `NEVER_PURGE`, and this proposal puts no new error in its place.
The version stays.

What the mark pins is that version's object record, its attributes, and,
by the content sequence, the one version that stores the bytes, with that
file's chunk or inline blocks only. It does not pin another file, and it
does not pin the directory nodes of a snapshot that happened to name it. A
pin still keeps the snapshot it names, and therefore the versions that
snapshot names. It does not copy blocks.

Age, the confirmed clock, the share of a pass, oldest first, never the
head and never a pin are unchanged (5.1, section 8, 12q, 12r). The
version-1 exception (never drop a commit that alone holds a never-purge
version) is not a rule of version 2. Section 11's `NEVER_PURGE` answer is
version 1 only. The version-2 check is that the drop succeeds, that file's
own blocks stay, and blocks no remaining version holds are freed. When
nothing is left but the head, the pins and never-purge versions, the write
answers `NO_SPACE` and the pool goes on. Nothing deletes a never-purge
version except 14.6 setting `NO_HISTORY` on that same file. That drop
removes the file's `04`, `05` and `0A` items and keeps the past record and
the attribute items. Purge, and an administrator's way to give one up for
any other reason, stay where 6.1 put them.

Both marks together are allowed. With `NO_HISTORY` there is no past content
for `NEVER_PURGE` to hold. The current bytes are the head, which is never
dropped. The past record and its attributes may remain (14.6).

Section 8's partition, at a version-2 root, is: each data block is in
exactly one of a free run, a waiting run, a pool-tree node, an object-tree
node the root reaches, a snapshot node a kept snapshot reaches, or a chunk
run stored by one or more versions of one file and by no other file. The
checker also requires:

- The root's object-tree pointer leads to tree byte 2. A commit's pointer
  leads to tree byte 3. No snapshot tree holds a file key `02`, `04` or
  `05`. No object tree holds a key `03` or a directory record.
- Every held past version is present under `06`. A file whose current
  record has `NO_HISTORY`, or whose `08` is set, has no `04`, no `05` and
  no `0A` item. It may keep past records and attribute items under `06`.
  A stub that 14.6 did not rewrite is not damage and does not require
  `0A`. For every other file, table `0A` has an item exactly when a past
  version is named by a kept snapshot, and the value matches the chunk
  blocks that version stores.
- A snapshot node the head does not reach has one dead-list item, with
  section 9's shape. A chunk has none.
- A stub whose version is absent is damage, unless the read in 14.6
  answers `NO_HISTORY`. Where the version is held, the stub equals its
  record, and the head stub equals the current record. A version and its
  content owner agree in size, chunk shift and `INLINE`. Each content
  sequence's `04` and `05` items sit on exactly one version. A chunk
  address is stored by one or more versions of that one file and by no
  other.
- Inside one snapshot, directory entries, link counts and parent links
  follow section 6.

### 14.6 `NO_HISTORY` on a file that already exists

The mark may be set on a file the pool already has. Clearing it is not
defined here. A file created with the mark is still born with it (6.1), and
every stub that file has ever had carries the flag, so a reader does not
need key `08` for it.

Setting the mark is one checkpoint. The file gains a new current version
with the flag set; changed-at moves, as it does for any change of mark. That
version stores the current bytes. Chunk pointers that held them are stored
on that version. If the bytes were inline, the checkpoint writes them as
one chunk and clears `INLINE`. The file's `04` and `05` items on every past
version, and every `0A` item of it, are removed, including where a past
record has `NEVER_PURGE`. The past records and their attribute items stay.
A chunk address that a removed content stored, and that the new current
version does not, goes to table 6. The object tree gains `id, 08` with an
empty value. Stubs already written are not rewritten, so an older stub may
lack the flag.

Key `08` is the on-disk list item 16 says version 1 does not have, which is
why version 1 could not tell a freed block from a damaged one. The key stays
for the life of the pool. One key, not the file's blocks. Object ids are not
reused (section 12, item 13), so a later file cannot inherit it.

A reader of an older name (a directory entry in an older snapshot, or any
version other than the current one) answers `NO_HISTORY` and follows no
chunk pointer and no inline item, when the stub has the flag, or the
current record has it, or `08` is set. The name shown is the snapshot's
entry. The size shown is the stub's size. The attributes still read: the
past record and its attribute items were kept. The answer for the content
is not damage, and it is not bytes. The current version's own bytes still
read as bytes when the flag is set. Only the current content reads as
bytes.

| The read | Answer |
|---|---|
| The current version | its bytes |
| An older name, and the stub or the current record has `NO_HISTORY`, or `08` is set | `NO_HISTORY`. No content pointer is followed |
| An older name, none of those, and the version is held | that version's record, attributes and bytes |
| An older name, none of those, and the version is absent | damage |

### 14.7 What a crash leaves

Converting a pool, and setting the mark, are each one checkpoint (section
7). The new blocks are written where the previous root says free, then
flushed, then the root is written. There is one recovery, the one a crash
already has. This proposal does not add a second.

- The new root is not a candidate. It was not written, or it is torn, which
  section 7 steps over. The pool opens at the previous root. Conversion has
  not happened: the pool is version 1, and the new blocks are free in that
  root's tables. The mark has not been set: the past versions are present,
  and their blocks are not free.
- The new root is a candidate and its trees read. The checkpoint happened.
  After conversion the pool is version 2: every held content is stored,
  a shared chunk run included, and the frees are in its tables. After the
  mark, `08` is set, past content is absent, past records and attributes
  remain, and the freed runs are in table 6.
- The new root is a candidate and its trees do not read. That is damage to
  a root that was written, which section 7 already decides: a read-only open
  may use an older root, a writable open is refused unless the override is
  set, and the override zeros the newer slots before it returns. The older
  root may be version 1. No salvage step is added in front of that.

A root the opening will use is therefore not half converted, and it is not
a mark set with the old content pointers still the ones a reader follows,
and it is not versions removed with the mark unset.

Conversion, in that checkpoint, when a writer that implements this proposal
is told to convert a version-1 pool:

- It builds the object tree from the kept commits. It does not rewrite chunk
  bytes, and it does not drop either content of a file. Every held version's
  chunk pointers are stored, a run two contents share included, and that
  chunk stays allocated. That includes a chunk the version-1 dead list had
  recorded because the old head no longer reached it. A `NO_HISTORY` file
  contributes only the chunk run of its current version; older chunk items
  in old commits are not entered (6.1 does not follow them). Inline bytes
  are carried into the owning version's `05` item. Each held version's
  attributes are copied to that version's `02` keys, current or under `06`,
  before the node they came from is retired.
- It builds snapshot trees in the shape of the version-1 trees. Directory
  entries stay. File chunk items, inline items and file attributes do not
  stay in the snapshot; the attributes were copied into the object tree in
  the bullet above. A stub replaces the file's object record. A snapshot
  node copied from version 1 carries the replaced node's birth in the
  pointer and in the node. Section 3 and section 7's "birth is the
  checkpoint that wrote the block" do not apply to that copy, and a reader
  accepts it. Section 9 uses that birth, so the intervals still name the
  snapshots that reach the node, and a child is still born no later than
  its parent. Every node that is not that copy, including the whole object
  tree, has birth `k`, the conversion checkpoint. A node a later checkpoint
  writes takes its birth from that checkpoint (section 3), which is then
  also the first snapshot that reaches it.
- It writes table `0A` for every past version a kept snapshot names, and
  rebuilds the dead list for the new snapshot nodes only. The version-1
  dead list is not kept. No chunk address is entered.
- It points each kept commit record at the new snapshot tree and recomputes
  parent ids from the new records. The id is the hash of the record, so the
  old ids do not survive. Sequences do not change. Pins store a sequence
  and are not rewritten.
- It puts the old volume-tree nodes on table 6. It does not rewrite the
  label.
- Those old nodes cannot be reused until the delay. What must fit, in runs
  of at least 4 blocks, is the new snapshot nodes, the object tree (inline
  bytes and attributes included) and the new pool-tree nodes, including the
  section 8 fixed point. The reserve stays free. The reserve is
  `max(64, data blocks / 64)` blocks (section 8), and it is part of what the
  previous root calls free. If what remains is not enough, the writer does
  not start and writes no root. The pool stays version 1. A chunk history
  is not copied. An inline history is, inside the object tree counted
  above. Neither is deleted when conversion refuses.

A new pool in this format is section 7's three formatting steps, then a
first checkpoint with root version 2, an empty object tree, and one
snapshot that is an empty root directory. The label still says version 1.
A writer that has not implemented this proposal does not write that
checkpoint.

### 14.8 What stays out

Encryption, mirrors, quotas and the salvage tool are not this proposal.
The request that sets `NO_HISTORY` on an existing file is not defined here.
It belongs in `docs/filesystem-service.md`.

### 14.9 What would make this wrong

Cost, stated plainly. The object tree holds every held file version, so the
current root reaches those blocks and the counter at offset 32 counts them.
Directory metadata is a second tree, and table `0A` is a second index. A
content owner that no snapshot names can still be held, its record and its
attributes included, because a newer version of that same file may name the
same chunk run and the blocks are not copied. Key `08` is never removed. A
commit id does not fix the bytes. Conversion needs a free copy of the
metadata, outside the reserve and in runs of at least 4 blocks, before the
old copy can be reused. A pool without that room does not convert and
writes no root.

What would push back to whole-commit snapshots is that extra tree, the
index and the content-owner records costing more than the other files'
blocks a never-purge commit was pinning. Or the read that matters being the
whole volume as of one snapshot, so the per-file keys are a second copy of
structure the snapshot tree already has. Or a drop that cannot trust table
`0A` and walks every file, which is the scan section 9 exists to avoid,
while a dead list over whole commits was the smaller machine. Or a snapshot
id that has to fix every byte with no other tree: the commit hash here does
not.
