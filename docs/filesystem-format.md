# The file system's on-disk format, version 3

Status: accepted by the owner, and **built for volumes of one to four parts, and
for joining and separating** (stages S1 to S3 of `docs/design-strands.md`; the file service still
takes one part). The text of version 1 is
`git show 2002ee88:docs/filesystem-format.md`.

It is the one format of every volume and takes the place of versions 1 and 2.
Nothing reads those any more, and nothing converts them. The crate `nacre-fs`
(`fs/`) is this document as code, and the two must not differ. The format carries the `EXPERIMENTAL` flag: it may change without
migration until the owner declares a version stable.

**What is new against version 1:**

- every part of a volume is alike (2), and the root record has the table of
  parts and is hashed whole (2.2);
- a pointer has room for a second copy (3);
- the table of moved blocks (5.4);
- a file's record says how many bytes its chunks store (6);
- which root counts when there are several parts; and the **take-over**, in place
  of the rules for an instance's first root (7);
- joining and separating (14);
- no feature flags.

The trees, the versions, the dead list and the marks are version 1's.

**What is built when.** S1 writes and opens volumes of one part, S2 those of
several, and joins. S3 added the moved table and separating. S7 adds `accept`. The
bytes are fixed here for all of them.

**Words.** The code calls a whole volume a **pool**, and so does this document;
on the screen and in the design it is a volume, or a strand. A **part** is one
partition of it. An **address** is the number a pointer holds. An **instance** is
one opening for writing, until the pool is closed or fails. "The note" is
`docs/filesystem.md`.

Section 12 lists where this document changes the note, and section 13 what a
reader must refuse.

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
- "Reserved" bytes are written as zero and **must be zero when read**.
- Sizes used below: `BLOCK` 4096, `NODE` 16384 (4 blocks), `SLOTS` 64,
  `REUSE_DELAY` 3, `INLINE_MAX` 2048, `NAME_MAX` 255, `ATTR_MAX` 4096,
  `KEY_MAX` 264, `VALUE_MAX` 4096, `LEVEL_MAX` 12, chunk sizes 2^12 to 2^20
  (default 2^17), `UNIT` 16384 blocks (64 MiB), smallest part 256 blocks
  (1 MiB). A part that is joined has at least 64 MiB (a rule of `join`).

## 2. A part

Every part is laid out alike. For a part of `N` blocks (`N` ≥ 256), counted from
the start of the partition:

```
 block 0          label, first copy
 blocks 1..65     root ring A: 64 slots, one block each
 blocks 65..N-65  the data area: N - 130 blocks
 blocks N-65..N-1 root ring B: 64 slots, one block each
 block N-1        label, second copy
```

**Addresses.** The table of parts (2.2) gives each part a **first address** `F`.
The part has the addresses `F` to `F + N - 131`, and the **own place** of address
`a` is block `65 + (a - F)` of the part. What an address names is at its own
place unless the moved table says otherwise (5.4).

- First addresses are multiples of `UNIT`. The first part of a new pool has
  `F = UNIT`. No address below that is ever given out, so a pointer of zeros
  names nothing.
- The next part to join gets the **next first address**, which the root record
  holds: the smallest multiple of `UNIT` that is greater than the last address
  given to any part so far, plus one. So at least one address between two parts
  belongs to none, and no run of addresses reaches over two parts.
- A first address is never given out twice, also after its part has left. It
  stays below 2^62; a pool that would pass that takes no further part.

### 2.1 The label

Says which pool a partition belongs to, and which part it is. Written once, to
both copies. One block, hashed whole.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `50 65 61 72 6c 4c 42 00` ("PearlLB\0") |
| 8 | 4 | format version: 3 |
| 12 | 4 | flags: bit 0 `EXPERIMENTAL` |
| 16 | 16 | pool identifier (random, given by the caller) |
| 32 | 16 | this part's identifier, not zero. Of a new pool's first part: the first 16 bytes of the BLAKE3 of `the first part of pool ` (with the space) and the pool identifier. Of a part that joins: random, given by the caller |
| 48 | 8 | size of the part in blocks, `N` |
| 56 | 4 | block size: 4096 |
| 60 | 4 | node size: 16384 |
| 64 | 4 | slots a ring: 64 |
| 68 | 4 | hash algorithm: 1 |
| 72 | 3992 | reserved |
| 4064 | 32 | BLAKE3 of bytes 0..4064 |

A reader takes copy A if its magic and hash are right, else copy B (the last
block of the partition). The partition must have at least `N` blocks. The label
says nothing of other parts and nothing that changes: that is the root's.

### 2.2 The root record

One block, a slot of a ring, hashed whole.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `50 65 61 72 6c 52 54 00` ("PearlRT\0") |
| 8 | 4 | format version: 3 |
| 12 | 4 | flags: bit 0 `EXPERIMENTAL` |
| 16 | 16 | pool identifier |
| 32 | 8 | sequence number of this checkpoint (≥ 1) |
| 40 | 8 | write epoch: how many instances have written a root |
| 48 | 96 | pointer to the pool tree's root node |
| 144 | 8 | free blocks: the sum of table 5 |
| 152 | 8 | blocks waiting for reuse: the sum of table 6 |
| 160 | 8 | moved blocks: the sum of table 7 |
| 168 | 8 | entries of table 7 |
| 176 | 8 | the next first address |
| 184 | 8 | reserved |
| 192 | 16 | boot identifier of the writer |
| 208 | 8 | the writer's monotonic clock, nanoseconds |
| 216 | 8 | wall-clock seconds, signed; `i64::MIN` when unknown |
| 224 | 800 | reserved |
| 1024 | 1024 | the table of parts: 16 entries of 64 bytes |
| 2048 | 1984 | reserved |
| 4032 | 32 | MAC under the pool key: zero in version 3 |
| 4064 | 32 | BLAKE3 of bytes 0..4064 |

The checkpoint with sequence number `s` is written to slot `s mod 64` of ring A
and of ring B, the same bytes on every part. The record does not say which part
it lies on; the label does.

**The table of parts.** Used entries come first, in rising order of their first
addresses; the rest are zero.

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | the part's identifier, as in its label |
| 16 | 8 | first address, `F` |
| 24 | 8 | blocks of its data area, `N - 130` |
| 32 | 8 | its held blocks: addresses of this part that are in table 7 |
| 40 | 1 | state: 1 in use, 2 leaving, 3 emptied, 4 out |
| 41 | 23 | reserved |

| State | Gets new blocks | Gets the root record, and is needed | May hold what a pointer names |
|---|---|---|---|
| in use | yes | yes | yes |
| leaving | no | yes | yes |
| emptied | no | yes | no |
| out | no | no | no |

A record **names** the parts that it has as in use, leaving or emptied. At least
one is in use, at most one is leaving, emptied or out, and at most four have an
entry. (The table has room for 16, so that the limit can grow without a change
of the format.) The order of the states is that of section 14.

## 3. The pointer

96 bytes. Names a run of blocks, and what they must hash to.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | address of the first block |
| 8 | 4 | stored length in bytes |
| 12 | 4 | logical length in bytes |
| 16 | 32 | BLAKE3 of the stored bytes (exactly `stored length` bytes) |
| 48 | 8 | birth: the sequence number of the checkpoint that wrote it |
| 56 | 24 | nonce: zero in version 3 |
| 80 | 8 | reserved for the address of a second copy: zero in version 3 |
| 88 | 1 | hash algorithm: 1 |
| 89 | 1 | compression: 0 (none) |
| 90 | 1 | kind: 1 tree node, 2 chunk |
| 91 | 1 | level: the node's level; 0 for a chunk |
| 92 | 1 | encryption: 0 (clear) |
| 93 | 3 | reserved |

The run is `ceil(stored length / 4096)` blocks; bytes of the last block past
the stored length are written as zero and are not hashed. In version 3
`logical length = stored length`. A node pointer has both equal to 16384. A
chunk pointer has 1 ≤ length ≤ 2^20.

The run lies inside the addresses of **one** part: one of the table of parts, or,
if none has them, one that has left, and then every block of the run is in the
moved table. A node of the pool tree is always at its own place, on a part in use
or leaving.

(Chunk pointers have the room for a second address too. That costs 8 bytes for
each chunk of 128 KiB, and there is one layout of a pointer and not two.)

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
- An **interior item**: key length (2), key, pointer (96). The pointer is of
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
| `04`, volume id, death `k` (8, BE), birth `b` (8, BE), address (8, BE) | blocks (4) | Dead list |
| `05`, first address of the run (8, BE) | blocks (8) | Free space |
| `06`, sequence (8, BE), first address of the run (8, BE) | blocks (8) | Blocks waiting for reuse |
| `07`, moved address (8, BE) | new place (8), blocks (8) | Moved blocks (5.4) |
| `08`, `09` | | Reserved: keys, boots |

A pool has exactly one volume, id 1. The pool tree has no history: a node of it
that a checkpoint replaces goes to table 6.

### 5.1 The volume record

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | flags: bit 0 `MARKED`: a kept commit has, or had, a file with a mark (6.1). Never taken away |
| 4 | 4 | reserved |
| 8 | 8 | object id of the root directory: 1 |
| 16 | 8 | next object id |
| 24 | 8 | sequence of the head commit; 0 before the first |
| 32 | 8 | blocks the head commit reaches |
| 40 | 8 | blocks in the dead list (held only by older commits) |
| 48 | 64 | retention: four tiers of (age limit in seconds (8), interval in seconds (8)); unused tiers are zero |
| 112 | 32 | reserved: room for "a copy of pool (16), up to version (8)" (`docs/design-pearl-sticks.md` 9) |
| 144 | | the volume's name, UTF-8, 0..255 bytes |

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
| 0 | 96 | pointer to the volume tree's root node |
| 96 | 8 | sequence (as in the key) |
| 104 | 8 | sequence of the parent commit; 0 for the first |
| 112 | 32 | id of the parent commit; zero for the first |
| 144 | 32 | id of a second parent: zero in version 3 |
| 176 | 16 | boot identifier |
| 192 | 8 | monotonic clock, nanoseconds |
| 200 | 8 | wall-clock seconds, signed; `i64::MIN` when unknown |
| 208 | 8 | next object id at this commit |
| 216 | 32 | MAC under the volume key: zero in version 3 |
| 248 | 2 | length of the note |
| 250 | | the committer's note, UTF-8, 0..255 bytes |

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

The **boot identifier** of the record is 16 bytes. Commits with the same
identifier, not zero, are meant to be of one boot of the machine and to share
its monotonic clock. Zero says nothing: it is what the host tool writes, and a
file service that was given no identifier. The disk's file service of Nacre is
given one that the root task draws once a boot, random where the generator was
seeded. Nothing reads it today.

### 5.4 The table of moved blocks

An item `07, a → p, n` says: what the addresses `a` to `a + n - 1` name lies at
the own places of the addresses `p` to `p + n - 1`. `a` is then a **moved**
address, and `p` its **new place**.

- **It is asked only for what pointers in volume trees and commit records name:**
  chunks, and nodes of volume trees. Nodes of the pool tree are never in it, so
  it can be read without itself.
- **Each block by itself.** A run may be spread over several items, and partly in
  none. An address of a part in the table of parts that is in no item is at its
  own place. An address of no such part that is in no item is damage.
- **A part with 0 held blocks** in its entry needs no look.
- **No chains.** A new place is an address of a part in use or leaving, no
  pointer names it, and it is not itself a moved address. To move such a block
  again, the item is changed.
- Items overlap neither in their moved addresses nor in their new places. Two
  items may be neighbours in both; a reader does not rely on their being joined.
- A moved address of a part in the table of parts is **held**: neither free nor
  waiting, and not given out.
- **When a block with a moved address is freed**, in checkpoint `k`, its item goes
  (or is shortened, or cut in two). Its new place goes to table 6 under `k`. So
  does its old address, if its part is in use or leaving. Otherwise the old
  address is forgotten; it is never given out again.
- **When a block is moved again**, in checkpoint `k`, the new place it had goes to
  table 6 under `k`.

Why both go to table 6: roots from before the move name the old place directly,
and those from after it name the new one through the table. Section 7.4's argument
then covers both, each like any freed block.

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
| 40 | 8 | key id: 0 in version 3 |
| 48 | 8 | **stored**: the sum of the stored lengths of the file's chunk items; 0 for an inline file and for a directory |
| 56 | 8 | reserved |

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
- **A lost chunk is not such a hole** (`docs/review-filesystem-f3.md` F-27).
  `stored` equals the sum over the items, and is never above the size. The
  checker compares it in every kept commit. (The scrub does not: it reads each
  node once, however many commits share it, and so never has one commit's items
  together.) Where `stored` equals the size the file has no holes, so a read that
  meets one answers damage and not zeros, and so does a write to a part of that
  chunk. In a file that does have holes a read cannot tell; the checker can.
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
  given `ADMIN`.) The mark is set with the right to write and cleared with the
  rights to write **and to the history**, after the file is made too. Either is
  a change to the file.
- Cost, stated plainly: a commit is the whole volume. A commit kept for one
  marked file keeps every other file's blocks that only it reaches. Marking
  a file that changes often pins much of the history; the mark is for data
  that changes rarely. Per-file version lists that would avoid this are a
  different format (what version 2 was for; `docs/design-strands.md` 10.2,
  line 2).
- Nothing drops such a commit today. The purge of F2 is where the
  mark gets its second meaning ("survives a purge"), and where an
  administrator's way to give a marked version up belongs.

Both marks together are allowed: no history, and exempt from a later purge.

## 7. Checkpoints, and which root counts

### 7.1 A checkpoint

Sequence number `k` = the last one on the medium plus one. Before its first write
an instance has taken the pool over (7.3).

1. Write every dirty chunk, then every dirty node of the volume tree, children
   before parents, in any order, on any part in use. Each goes to blocks that
   were free. Every pointer made has birth `k`.
2. In the pool tree: put the commit record `(1, k)` and the volume record;
   apply the dead-list rule (section 9) to every block the volume replaced;
   then settle tables 5, 6 and 7 (section 8) and write the pool tree's dirty
   nodes.
3. `FLUSH` every part.
4. Write root record `k` to slot `k mod 64` of ring A and of ring B of **every
   part that it names**, with `FUA` where the device has it; otherwise write all
   of them and `FLUSH` every part. **Now it counts.**

**A write or a flush that fails on any part fails the pool.** The instance writes
nothing more to any part. The pool has to be opened again, and that opening is a
new instance, with nothing known to be on the medium.

One `FLUSH` of a drive does for all the parts that lie on it.

A checkpoint in which the volume did not change (only pins, retention, policy, or
the parts) writes no commit record; the sequence number still advances. A
checkpoint with nothing at all to write does nothing, except that an instance
that has not taken over yet does so.

A checkpoint may write pool-tree nodes and `FLUSH` before step 2 is done, so as
not to hold them all, and write one of them again **at the same place**: no root
names that place yet (`design-checkpoint-memory.md`).

The writer never issues two writes to the same block without a completed
flush between them: every block it has written is reused only through table 6
(section 8), but for a pool-tree node of the checkpoint being made, above. So
between two flushes the writes are a set, and the device may keep any subset of
it, whole or torn, in any order.

Content is also written **ahead of the checkpoint**, once what is committed and
not written passes `DIRTY_LIMIT` (2 MiB): without a flush, to blocks that are
free, and named by nothing on the disk until a checkpoint. It too comes after the
take-over. The cost: a block written ahead and replaced before the checkpoint is
not written again until after it, so a file of more than 2 MiB rewritten in place
over and over without `SYNC` takes new blocks each time, and on a small pool that
can cost kept history.

### 7.2 Opening

Opening replays nothing, and writes nothing (one exception, at the end).

**First the labels.** The partitions whose labels have the pool's identifier are
its parts that are here. If two have the same part identifier, one is a copy, and
the pool is refused.

(When neither the first nor the last block of a partition holds a label, the part
may end before the partition does. A host tool, never the file service, then
searches for the second copy from the end down: the label that names the block it
lies in as the part's last, carries the pool identifier of ring A's roots, and has
behind it a ring B holding one of them in the same slot. It gives up where the
device is gone or 128 blocks in a row do not read, and a label or a ring A root of
a newer version is reported and nothing older taken. Two limits: where ring A is
gone too, as with the start of the partition wiped, nothing is searched; and
`nacre-fs put` does not search, so `info` may open a pool that `put` calls not
formatted. The tool's `rollback --allow-rollback` does search, and so writes to
such a pool.)

**Then all slots of both rings of every part.** A slot holds a record if magic,
hash, version and pool identifier are right, and record `s` lies in slot `s mod 64`,
its **own slot**, or in one of the slots `s + 2` to `s + 8` (mod 64), where a
take-over may put a **spare copy** of it (7.3). A ring that does not read as a
whole is read slot by slot. A slot number of a part is **unknown** if one of its
two slots does not read and the other holds neither a record nor zeros.

**A part is missing** if a record with the highest sequence number of all that were
found names it and it is not here, whatever older records say. (A root from before a
joining does not name the part that joined, and would otherwise pass for a whole
pool.)

**A record is complete** if each part that it names has it, byte for byte the same,
in at least one slot. `h` is the highest sequence number that has a complete record.

**The first line that fits decides:**

| | Found | How it came about | What opens |
|---|---|---|---|
| 1 | A label or a record of a version not known; or a record of this pool whose hash is right and that section 13 refuses | A newer Nacre | Refused. An older record does not say what the pool is now |
| 2 | Two parts with one identifier | A copy | Refused |
| 3 | Every slot of every part is zero | A format that was cut | No pool; 7.6 |
| 4 | No record in any slot | Damage | Refused |
| 5 | A part is missing, but a complete record names only parts that are here, and its number is one below the highest found | A joining that was cut, or only just done, and then the new part was deleted. The two look the same | Read-only, at that record |
| 6 | A part is missing | Deleted, or not on this drive | Nothing |
| 7 | A slot number of some part is unknown | The drive | Read-only, and the error is said |
| 8 | No record is complete | A part is a copy more than 64 roots old | Read-only, if the trees of some record read |
| 9 | Two different complete records `h` | Two copies of the drive, each written on, and their parts mixed | Read-only |
| 10 | A record newer than `h + 1` | A part is an old copy, or the drive said "flushed" and did not | Read-only |
| 11 | The trees of `h` do not read | Damage | Read-only (below) |
| 12 | Records `h + 1`, one or different ones, none complete | Cuts during step 4 of 7.1. `h + 1` was never confirmed to anybody | **The pool at `h`** |
| 13 | Nothing of that | Normal | **The pool at `h`** |

A record that only some of its places hold is no error. A power cut leaves that, and
so does a take-over or damage to one copy. The checker notes it where neither ring
has the newest record in its own slot, and the checkpoints that follow write over it.
It also notes a record `h + 1` that is not complete, until the take-over has erased it.

A pool **reads** at a record if the pool tree's root node reads and verifies, and
its volume, commit, free, waiting and moved tables load. "Read-only" shows the
record with the highest number that reads **and names no missing part**. It may be
newer than `h`, and need not be complete.

**An older root is used for reading only, unless someone says otherwise**
(owner's decision, `docs/review-2026-12-15.md` 12o.1). When `h` does not read:

- a read-only open uses an older root, writes nothing, and reports the newest
  record's sequence number beside its own (`PoolInfo::rolled_back_from`);
- an open for writing is refused (`Error::OlderRoot`, naming both sequence
  numbers) and writes nothing. Going on from the older root gives up every
  checkpoint after it, and the newest root may be unreadable only for now (a
  cable, a read error that passes); that choice is a person's;
- an open for writing with the override (`OpenOptions::allow_rollback`; the
  host tool's `rollback <image> --allow-rollback`; `accept` at Nacre's prompt,
  S7) goes on from the older root `r`. Before it returns it flushes, **writes a
  spare copy of `r`** into both rings of every part that `r` names, in slot `S` as a
  take-over at `r` would choose it (7.3), and flushes: what is shown of
  `r` may be in the cache only. Only then it **writes zeros over every slot, in both
  rings of every part that is here, that holds a record newer than `r` or does not
  read, and flushes.** If one of these writes fails, the roll-back has failed. These
  are the only writes an opening makes. Without the zeros a record of the
  history given up could later be the newest again, over blocks used again since;
  and one in a slot that does not read today may read again tomorrow.
  After a cut part of the way, some of those records are left. None of their trees read,
  so the next opening finds the same older root and asks the same question; or it is
  read-only, since what is left is not complete and newer than `r + 1` (line 10 of
  the table), and the override is taken there too; or nothing is left that matters, and
  it opens at `r`.

### 7.3 The take-over

What an opening reads may be in the drive's volatile cache and nowhere else: its
writer was reset before the flush after it, or that flush failed and gave the
write up while reads go on showing it (a later flush then succeeds and says
nothing of it). No flush by the opener can tell. So **before an instance's first
write of any other kind** it does this, for the record `h` it opened at:

| Step | On every part that `h` names |
|---|---|
| 1 | `FLUSH` |
| 2 | A spare copy of record `h`, the same bytes, in slot `S` of both rings. `FLUSH` |
| 3 | Zeros in the slots `h + 1` to `h + 9` of both rings, but for slot `S`. `FLUSH` |

`S` is the first of the slots `h + 2` to `h + 8` that reads in both rings of every
part that `h` names, and shows neither record `h` nor record `h - 1` in any of them.

Then `h` is on the medium of every part, and no record `h + 1` is on any of them.
Until then nothing is said to be durable (`Fs::durable_pending`), and nothing that
waits is made free. After it a `SYNC` with nothing changed has nothing more to do:
`h` is durable, and no new root is needed.

- **The rule behind it: no place that shows `h` or `h - 1` is written before a fresh
  copy of `h` is known to be on the medium.** One of those places may be the only
  good copy of what was last confirmed, and nobody can tell which: a copy may be
  shown from the cache and not be on the medium. And a cut may spoil what is in
  flight, also when the same bytes are written.
- *`h` in its own slot is never written again*, by any take-over.
- *Step 1*, because an instance before this one may have written the same blocks
  and never flushed them.
- *Slot `h + 1` is not used for the copy*, so that the next root, which goes there,
  does not write over it.
- *Step 3* removes what was left of a record `h + 1`, whether the opening saw it or
  not: in its own slot, and where a take-over at `h + 1` put a spare (`h + 3` to
  `h + 9`). It also removes the spares of earlier take-overs, so that there is a
  free slot for the next one. The slots otherwise hold records `h - 63` to
  `h - 55`, which nobody needs.
- It takes no block of the data area, so a full pool can always do it.
- If none of the seven slots will do, `S` is `h + 2`. Of the seven one at most shows
  `h - 1`, so at least six take-overs in a row must have failed on the way, or that
  many slots do not read. See the end of 7.4.

An opening that is only read from writes nothing at all. A boot of the system does
write: the root task sends `SYNC` to the file service's first start before ending
it (`finish_first`), and so does `off`.

*Version 1 did this otherwise.* An instance first wrote a root of its own under
`h + 1`, or where there was no room a copy of `h` under that number; and a second
one before its first change where many runs waited. That had to be argued for any
number of lost roots in a row. With the take-over there is never more than one
root in doubt, and those rules go.

### 7.4 Why this is right

**What is assumed of a drive.**

- (D1) After a power cut, each block written since the last completed flush holds
  its old content, or the new, or a mix by sectors, with noise in what was in
  flight. Every other block is as it was.
- (D2) A flush that succeeds covers every write since the last one that failed. It
  says nothing of those before.
- (D3) A write or a flush that failed leaves those writes unknown, in either
  direction.
- (D4) BLAKE3 has no collisions: a record or a node is whole, or is seen not to be.

Each part may lose its own subset. Nothing below uses that two parts are on one
drive.

A root is **confirmed** when a flush after its writes has succeeded: by step 4 of its
checkpoint, or by step 2 of a take-over at it. Where those writes went is its
**place**: its own slot, or slot `S`. At that moment it is whole there, on the
medium, in both rings of every part that it names (D2: nothing had failed before in
that instance, or it would have stopped).

**Claim 1. Record `n + 1` is written nowhere before `n` is confirmed.** It is written
by an instance that made `n` itself (step 4), or that took over at `n` (7.3).

**Claim 2. At every moment the last confirmed root `c` is whole on the medium at its
place, on every part it names, and nothing has been written there since it was
confirmed. Every opening finds `h = c` or `h = c + 1`, and no record newer than
`h + 1`.** By induction over the writes to the rings. There are only these:

- *A checkpoint writes record `n` into slot `n`.* Then `c = n - 1` (claim 1), whose
  place is its own slot, or an `S` that is not `n`. That place is not touched. When
  the flush succeeds, `c` is `n`, in both rings.
- *Step 2 writes slot `S`.* The opening found `h = c` or `c + 1`. So `c` is `h` or
  `h - 1`. Nothing was written to its place since it was confirmed, so the place
  reads as `c`, if it reads at all; and then `S` is another slot, by the rule for
  `S`. When the flush succeeds, `c` is `h`, and its place is `S`.
- *Step 3 writes zeros* after that, and not into `S`.
- A format and a roll-back begin anew, by a person's word. Rings are zeroed
  otherwise only on a part that no root which may open names (14).

So `c` is complete at every opening, and `h ≥ c`. By claim 1 nothing above `c + 1`
was ever written. So `h` is `c` or `c + 1`, and nothing is newer than `h + 1`.

This needs every part that the record names to be here and to read. Where one is
missing, old or damaged, the table of 7.2 says read-only, or nothing.

**Claim 3. A record `h + 1` that an opening for writing did not find complete never
counts later.** Every part that `h + 1` names is named by `h` too, but for one that
was just joining; and at least one is (section 14: one step at a time). The
take-over erases it there, in every slot where it can be, before any block of the
data area is written, and nothing writes that record again. A cut before the
take-over has ended may leave it, even complete. Then nothing that it names has been
written over, and it is a good root.

**Claim 4. Nothing that an opening could use is written over.** Let `k` be the last
root the instance knows to be on the medium: the one it took over, or its own. In
the data areas it writes only blocks that are free in `k`'s tables, or that wait
in them under some `s ≤ k - 3`. Look at such a block:

- It waits under `s`: it was freed while checkpoint `s` was made, so neither root
  `s` nor a later one names it. So none of `k - 3` to `k` does.
- It is free in `k`'s tables: it was never used; or it was made free by an
  instance that knew some root `j < k` to be on the medium, after waiting under an
  `s ≤ j - 3`. Again none of `k - 3` to `k` names it.

Until `k + 1` is on the medium an opening finds `h = k`, or `k + 1` (claim 2), or a
person steps back to `k - 1`, `k - 2` or `k - 3`. None of `k - 3` to `k` is harmed,
and `k + 1` is written only after step 3's flush, when all it names is on the
medium. So what the newest four roots name is whole at every moment, with every
version they hold. That is said of their trees. Of the *records*, only that of the
last confirmed root is sure to be on the medium (claim 2): after a flush that failed,
that of `k - 1` or an older one may be gone.

This uses only *when* a block was freed, not where it lies or what named it. So it
holds for a chunk, for a node, for a new place that is left, and for a moved
address that is given back (5.4).

**Claim 5. Root `n` lists a run that waits under `s < n - 3` only as a leftover.** When
`n` is made, root `n - 1` is on the medium, and what waited under `s ≤ n - 4` was due.
At most 16,384 runs are made free for one checkpoint (`MATURE_RUNS`), the oldest
first, to bound the service's memory. The rest wait for the next. Waiting longer harms
nothing. So on a pool of at most 16,384 data blocks an older run is a fault, for
every root, a first one too. On a larger one the checker notes it: the tables alone
do not say how many were due.

**If all seven slots are refused** (7.3), step 2 may write over the place of `c`. What
then still holds:

- *Power cuts alone never lose a confirmed root, however many there are.* If no write
  and no flush has failed, step 1 puts on the medium all that is shown, and with it `h`
  in its own slot, which no take-over writes.
- A confirmed root can be lost only if at least six take-overs in a row, with no
  completed one between them, have each failed or been cut (or as many of the slots do
  not read, or some of each), a write or a flush failed, and then the power goes during
  step 2 of the next.

**What cannot be told from a cut,** and therefore opens writable: a part put back
to exactly one checkpoint earlier, and the newest record lost from every place of a
part. The pool opens one checkpoint back. It is whole, by claim 4; what was in that
last checkpoint is lost.

### 7.5 Every cut, over two openings

This is claim 2 written out, and it is **the list of the tests**. Two parts, `P` and
`Q`, each losing what it likes. Root `h` is confirmed in its own slot, and a cut may
have left an incomplete `h + 1` in slot `h + 1`. "Any" means each block by itself, on
each ring of each part: old, new, or torn.

**A. The first opening, cut once.**

| The cut is in | What is uncertain | What is whole on both parts | Then opens |
|---|---|---|---|
| Step 1 | Nothing was written by this instance | `h` in slot `h` | `h` |
| Step 2 | Any of the 4 blocks of slot `S = h + 2` | `h` in slot `h` | `h` |
| Step 3 | Any of the 32 zero blocks; so `h + 1` may be there in part | `h` in `h` and in `S` | `h` |
| Writes to the data area, and their flush | Blocks that no root from `h - 3` to `h` names | `h` in `h` and in `S` | `h` |
| The root `h + 1` | Any of the 4 blocks of slot `h + 1` | `h` in `h` and in `S`; the trees of `h + 1` | `h + 1` if it is complete, else `h` |
| After its flush | Nothing | `h + 1` in slot `h + 1` | `h + 1` |

**B. The second opening, after each of these, cut again.**

| Left by the first cut | Opens at | Its `S` | Cut in step 2 | In step 3, or in the data | In the next root |
|---|---|---|---|---|---|
| In step 2, `S` whole nowhere | `h` | `h + 2` again: it shows no `h` | `h`, from slot `h` | `h` | `h` or `h + 1` |
| In step 2, `S` whole in some ring of `P` or `Q` | `h` | `h + 3` | `h`, from slot `h` | `h` | `h` or `h + 1` |
| In step 3, any zeros, any leftover of `h + 1` | `h` | `h + 3` | `h`, from `h` and `h + 2` | `h`. The leftover is not complete | `h` or the new `h + 1` |
| In the data | `h` | `h + 3` | the same | the same | the same |
| In root `h + 1`, not complete | `h` | `h + 3` | the same | the same: what is left of `h + 1` is erased before any data | `h` or the new `h + 1`, never a mixture: they differ in bytes. (If they do not, they name the same trees at the same places, by their hash, and either is right) |
| In root `h + 1`, complete; or after its flush | `h + 1` | `h + 3`, or `h + 4` if that shows `h` | `h + 1`, from slot `h + 1` | `h + 1` | `h + 1` or `h + 2` |

The third opening, and every later one, begins in one of the states of the left
column.

**C. A flush fails, the service starts again with no power cut, and then the power
goes.** After the failure the cache may show what is not on the medium, and the
medium may hold what is not shown. "Place" is that of claim 2.

| What failed in the first instance | The confirmed root and its place | What the second may find | A cut in its step 2 or 3 leaves |
|---|---|---|---|
| The flush of step 1 | `c`, wherever it was | The same as the first | `c` or more |
| A write, or the flush, of step 2 | `c`, unchanged | `S` shows `h`, or not | `S` is taken only if it shows neither `h` nor `h - 1`. `c` is untouched |
| Of step 3 | `h`, at `S` | `h + 1` erased, or there in part, or complete | Slot `S` shows `h`, so another is taken: `h`. Or `h + 1`, complete, and nothing it names written over |
| Of the data area | `h`, at `S` | `h` | `h` |
| Of the root `h + 1`, and the second finds it complete | `h`, at `S` or in slot `h` | `h + 1`, perhaps from the cache only | The new `S` shows neither `h + 1` nor `h`: the place of `h` is untouched. `h + 1`, or `h` |
| The same, and it finds it not complete | The same | `h` | `h`; or `h + 1`, if it was on the medium after all: nothing it names is written over |

**D. The two mixed**, beginning with a root that is not sound in its own slot. This is
what broke the first version of the take-over.

| First | Then | Then the power goes in | Opens |
|---|---|---|---|
| A cut in the writing of root `h` tears its slot in one ring, on `P` or on both parts; `h` is complete through the other | A take-over at `h` whose step 2 fails; the service starts again and sees the spare | Step 2 of the next take-over | `h`: its one good ring has not been written |
| The same | A take-over at `h` whose step 3 fails; the service starts again | Step 2 of the next | `h`, from `S` and from the good ring |
| The same | A whole take-over, then root `h + 1`, whose flush fails; the service starts again and finds `h + 1` from the cache | Step 2 of the next, which is at `h + 1` | `h + 1`, or `h` from its spare, which was not written over |

In table C, the fifth line is why `S` must not show `h - 1` either. With the rule "not `h`" alone,
the second instance, at `h + 1`, could put its spare over the spare of `h`. If that
was the only good copy of a confirmed `h`, one cut lost both.

**The tests** (section 11) run these tables: each line of A with every state of its
blocks, each of them followed by every line of B, the same after each failure of C,
the lines of D, a roll-back cut between its steps, and then seeded runs of many openings with cuts and failures mixed. They ask two things:
what opens is `c` or newer, and it opens writable.

**What has been run** (`fs/tests/rings.rs`, 2027-01-02): the logic of the rings alone
(`fs/src/rings.rs`), on a model of a disk, for one to three parts, with six wrong
take-overs beside it that had to be found out. **Not yet:** the store, its trees and
freed blocks (claim 4), and a real drive.

### 7.6 Formatting

Three steps, each flushed before the next: write zeros over both labels; write
zeros over both rings; write the labels. Then the first checkpoint, number 1, with
an empty root directory. It needs no take-over, since every record is gone. A
power cut during it leaves the pool that was there before, whole (the first step
did not land), or a device that does not open, or the new pool. It never leaves
the earlier pool opening at an older root, which zeroing the rings first would
(found by the power-cut tests).

**When Nacre formats by itself** (`files/src/open.rs`, `may_format`): only the
partition that is the one partition of the Nacre type on its drive, and then only
if

- every block of it is zero; or
- it holds **our own format, cut before its first checkpoint**: each of the two
  label blocks is zero or holds a good label of exactly this size, at least one
  does, and all 128 slots are zero. That can hold no file: a file needs a
  checkpoint, and a checkpoint writes slots before anyone is told of it.

Anything else is refused and left as it is. That includes a power cut inside the
very first checkpoint that tears its record in both rings: slot 1 is then neither a
record nor zeros. Such a partition holds no file, and has to be zeroed by hand, as
in version 1.

## 8. Free space, and blocks waiting for reuse

Table 5 holds the free runs of addresses: sorted, not overlapping, not
touching (touching runs are merged). Table 6 holds runs that were freed at
checkpoint `s` and may not be reused yet. A run in either lies on one part.

- A block freed while making checkpoint `s` enters table 6 under `s`.
- Once the instance knows root `k` to be on the medium (its own, or the one it
  took over), the runs of table 6 with `s ≤ k - 3` are free, the oldest first and
  at most 16,384 of them for one checkpoint (7.4, claim 5). Opening a pool frees
  none. The tables on disk say so from the next root on. So a block freed at `s`
  is first written again after root `s + 3` is on the medium of every part (7.4,
  claim 4).
- A read-only open shows the tables as they are: what is due stays counted as
  waiting. A writable one that has not taken over yet counts what is due as free
  in what it reports (`INFO`): it can have it before any change that needs it.
- A block that was allocated and given up before anything was written to it
  goes straight back to table 5.
- New blocks are taken only from parts in use. The free runs of a leaving part
  stay in table 5 and are not used.

**The tables are exact.** At every root, each address of a part in use or leaving
is exactly one of:

| | |
|---|---|
| free | in a run of table 5 |
| waiting | in a run of table 6 |
| a node of the pool tree | always at its own place |
| used at its own place | a kept commit reaches it, and it is not in table 7 |
| held | a moved address in table 7; a kept commit reaches it |
| a new place | named by an item of table 7, and by no pointer |

An address of an emptied part is free, or held, or has been taken out of table 5.
One of an out part is held, or nothing. An address of a part that is gone is in
table 7 exactly if a kept commit reaches it.

The pool tree's own nodes are allocated while tables 5, 6 and 7 are being written
into it, so the writer repeats (allocate for the nodes it dirtied, record the
change, which may dirty more) until nothing changes. During that it does not merge
or remove nodes, which is why a leaf may be empty.

### 8.1 The reserve

A reserve is kept from transactions that add data, so that removal and retention
can always run (note 13). It is a rule of the writer, not of the format:

`max(64, D / 64) + ceil(3 M / 64)` blocks

`D` is the number of data blocks of all parts that are not out, since table 5 has the
free runs of a leaving part too. `M` is the number of entries of table 7, which the
root record holds.

**The first term** is version 1's. The largest thing that a checkpoint which only
frees may have to write anew is the free table. It has at most `D / 2` runs of 21
bytes. In leaves that are half full that is `D / 195` blocks, under a third of the
term.

**The second term** answers the question that the design left open (its section
11): whether freeing moved blocks can outgrow the reserve. Freeing one takes an
item out of table 7 and puts up to two runs into table 6, where an ordinary block
puts one. In one checkpoint each leaf of table 7 is written anew at most once.

| For each entry of table 7 | Bytes |
|---|---|
| The item itself, 29 bytes, in a half-full leaf | 58 |
| Two runs for table 6, 29 bytes each, in half-full leaves | 116 |
| Interior nodes, and rounding up | 18 |
| Together | 192, which is 3/64 of a block |

So even a removal that frees every moved block fits. An item that is cut in two
adds one. There are at most two cuts for each run that a transaction frees; they
are counted with that transaction's nodes.

The term shrinks with the table. For 20 GiB moved in chunks of 128 KiB it is
30 MiB; in the worst case, all of it in single blocks, 960 MiB.

**These bounds are for one checkpoint, and the nodes it replaces wait for three
more.** If four checkpoints in a row each wrote the whole free table anew, as they
might on a pool scattered to the last block, they would hold four times `D / 195`,
which is more than `D / 64`. The moved runs also come back to table 5 three
checkpoints later, and are then a second change of it. Nothing bounds that sum, in
version 1 either. What guards it is the writer's rule of 8.2: it counts the places a
checkpoint needs before it begins, and where they are not there it refuses the
change (`NO_SPACE`) and does not fail the pool.

*(All of this is calculated. "Half full" is what a split leaves; merging stops
while the tables settle, so leaves can be emptier for a while. One pool has been
tried, of 2,200 blocks: a part moved into free space that lies apart, the pool then
filled, and every one of its files removed, each durably; all went through
(`into_single_blocks_and_out_of_a_full_volume`, `fs/tests/separate.rs`). A large
one has not.)*

**What separating must find free** (14.2), beyond the blocks to be moved, is then
the reserve the pool will have afterwards, and the moved table itself. For at most
`R` new items the two together are 256 bytes an item, `R / 16` blocks. The design's
guess was a quarter of that.

### 8.2 When room runs out

When a transaction does not fit, the writer drops commits, **the oldest first**,
and makes the checkpoints that let their blocks be reused, before it answers
`NO_SPACE`. It never drops the head commit (the current revision), a pinned
commit, or a commit that alone holds a version of a never-purge file (6.1). There
is no protected recent window and no clock in this rule. When nothing that may be
dropped is left, the write fails with `NO_SPACE` and the pool goes on (owner's
decision 12q). **The move of a separation is not such a transaction: it never drops
a commit** (`docs/design-strands.md` 10.1, decision 4).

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
there takes several, not one (measured with version 1: about 8, on 8,192 blocks).
Making fewer of them refused removals, so it is left so.

A removal can still be refused (`NO_SPACE`, and the pool goes on):

- where pins hold the space: what they hold is not given up, and taking the
  pin away makes room;
- on a full pool, among removals that are not each made durable, while what
  earlier ones freed still waits for its checkpoint.

Giving a commit up writes nodes too. Where the free places cannot hold them
the drop is refused (`NO_SPACE`, nothing changed) instead of begun: a change
that runs out part of the way fails the pool. Making room then goes on to the
next commit, which may hold less. Each refused drop costs a count of what it
would have written, so after eight of them it stops looking: a commit behind
those, which could be given up, can stay untried, and the write be refused.

A chunk and a node are each one run of addresses, so free blocks in pieces
shorter than a chunk are of no use to a new one. The writer admits a commit only if
the free runs hold places for the longest run it must write, enough for that
commit and for what earlier commits have not yet written; a pool is never
failed by a checkpoint that finds blocks but no run (found by the
measurement, not by a test). Nothing moves data to join free space: a pool whose
pinned history is scattered can refuse a large chunk while it has blocks. (A
separation can use scattered blocks, since table 7 may cut a run.)

This also means that at one fill level a pool that was opened again can refuse
an addition that one kept open takes, and the other way round: the two have
freed and allocated in a different order, so the same number of free blocks
lies in different runs. It goes both ways and nothing is lost by it: the tables
are exact either way (measured over 74 levels of a 384-block pool).

All of 8.2 is a rule of the writer, not of the format.

## 9. The dead list

For one volume with a line of commits (there are no branches). `K` is the
set of kept commits' sequence numbers. When the volume replaces or deletes a
block whose pointer has birth `b`, while making checkpoint `k`:

- if no member of `K` lies in `[b, k)`, the block is freed (table 6 under `k`; if
  its address is moved, as 5.4 says);
- if the block is a chunk of a file marked `NO_HISTORY` (6.1), it is freed
  the same way, whatever `K` holds;
- otherwise the item `04, volume, k, b, address → blocks` is added. The address is
  the pointer's, moved or not.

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
was listed dead, and the rule above would free it under the head. Version 3
has no operation that does this; a later version needs a count for shared
blocks (note D9) or its own rule for branches.

Moving a block changes none of this: no pointer, no birth, and no item of the dead
list.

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
- **Joining, moving and separating** change nothing in the model but `seq`.

The oracles:

1. *Refinement.* After every operation the store's answer equals the model's;
   after every transaction, checkpoint and reopen the store's whole tree
   (names, kinds, bytes, attributes, link counts, sequence numbers) equals the
   model's head, and the tree as of every kept commit equals that snapshot.
2. *Crash refinement.* For a run that made checkpoints `c1 … cn`, and a crash
   after the `i`-th device request: the devices, each with any subset of its
   writes since its last completed flush kept (whole, or torn at a sector), open
   **writable**; the checker passes; and the store equals the model as it was at
   `cj`, with all of `cj`'s history, for `j` = the last checkpoint acknowledged
   before request `i`, or `j + 1`. Nothing else is allowed.
3. *Reachability.* Section 8's table and section 9's invariants, after every
   checkpoint.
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
`NEVER_PURGE` one, with freed blocks written again); 4 in `corrupt.rs` and in
the fuzz target `fuzz/fuzz_targets/fs.rs`, which can also tell the store not to
compare hashes (`cfg(fuzzing)` only) so that changed nodes reach the code
that reads them. `tests/data/golden-v3.txt` is the byte-exact image of a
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

**Every copy of a root record lost** (both rings, and a spare if there is one) cannot be told from a
power cut (7.4). A new instance takes the older pool, writable, and says nothing.
Then what still holds is: no panic, no unbounded run, no bytes that fail
their hash answered, and the pool it shows is a whole earlier checkpoint.
What was durable after it is given up, and is written over as the instance
goes on. (That is for a copy that reads as something else. One that does not read
at all makes the slot number unknown, unless the other copy is a record or zeros,
and the pool is read-only.) If the copies of **two or more** of the newest records
are lost and later read right again, a record of the abandoned history can have the
higher sequence number and be taken for the pool: it then shows as that
checkpoint was, with `CORRUPT` for what has been written over since. And a
pool **every** one of whose written root slots reads as zeros is taken for a
format cut before its first checkpoint, and formatted again where the caller
allows a format (7.6); for a pool only a few checkpoints old that is a few
blocks in each ring.

## 12. Where this document changes the note

Each is also recorded in the note at the place it changes, or will be with the
code.

1. **A root slot is a 4096-byte block, not a 512-byte sector** (note 5.5).
   The note has all addresses in 4 KiB units and a 512-byte root record. On a
   device whose logical block is 4096 bytes, eight records in one block would
   be rewritten together, and a torn write of the newest would destroy the
   seven before it, in both rings, since both are in flight together. One
   record a block costs 512 KiB of rings and removes the case. In version 3 the
   record fills its block; a torn one fails its hash, and spoils no other.
2. **`restore` cannot share old chunks** (note 6.2, 6.4): section 9.
3. **A table of moved runs, not of segments** (note 5.4, D6): an address is its
   own place unless the block was moved (5.4; the reasons are in
   `docs/design-strands.md` 3.4).
4. **One copy of metadata** (the note puts two copies in F2). The pointer has the
   room.
5. **The write epoch is only counted** in the root record. The note's "made
   durable before any other write of that opening" is needed by the nonce and
   comes with encryption.
6. **A second table for blocks waiting for reuse** (table 6). The note's
   reuse delay needs it on disk: a pool reopened at root `k` must not reuse
   what `k` freed, and it reuses nothing that waits until it has made sure that
   `k` is on the medium (7.3).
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
    holds and will want to be lazy before pools are large. The moved table is
    not read whole.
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
    record says of it".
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
20. **The boot identifier and the wall time** (note D17): the identifier is
    drawn once a boot and not at each start of the service, and a commit holds
    its wall-clock seconds itself, with what they rest on in its note, not in a
    table by boot (section 5.3).
21. **There are no feature flags.** One version number says everything. While the
    format is experimental a change is a new number, and earlier ones are not
    read. (`MARKED` in the volume record is not one: it tells a reader of this
    version what to look for.) Flags can come with the first version that is called stable: the label,
    the root record and the volume record have the room.

## 13. What a reader must refuse

- A label or root record whose magic or hash is wrong, or with reserved bytes that
  are not zero. A format version other than 3: said as such (`Version`), and
  nothing older is used instead. A pool identifier in a root record that is not
  the label's.
- A partition smaller than its label says; a label with sizes other than section
  2.1's, with fewer than 256 blocks, or with a part identifier of zero.
- A table of parts
  - with a gap, an unknown state, an identifier that is zero or there twice;
  - with first addresses that are not rising multiples of `UNIT`, or one of 0;
  - with a part that leaves no unused address before the next part, or before the
    record's next first address; or with fewer than 126 data blocks; or that ends
    at 2^62 or after it;
  - with a part that holds more blocks than it has;
  - with no part in use, more than one that is not in use, or more than four;
  - whose data blocks for a part are not what its label says.
- A pointer with an unknown hash algorithm, compression, kind or encryption; with
  reserved bytes, a nonce or a second address that are not zero; with a length its
  kind does not allow; or whose run is not in the addresses of one part (section
  3). For a node of the pool tree also one on a part not in use or leaving.
- A block whose BLAKE3 is not its pointer's. Never returned to a caller.
- A node whose magic, level (against its pointer), birth (against its
  pointer), tree byte, used length, item bounds or key order is wrong, whose
  bytes after `used` are not zero, whose level is above 12, or whose child
  pointers are not of the level below or are born after the node.
- A record (volume, commit, object, entry) of the wrong length or with
  non-zero reserved bytes, an unknown object kind, a chunk shift outside
  12..20; an object record with a flag bit above 2, with any flag on a
  directory, with `INLINE` and `NO_HISTORY` together, with `stored` above the
  size, or with `stored` not zero on an inline file or a directory.
- The content of a `NO_HISTORY` file through any commit but the head: the
  answer is `NO_HISTORY`, and the chunk items are not followed (6.1).
- Free or waiting runs that overlap, touch a neighbour of the same table
  (free runs only), or are not on one part that may have them (section 8).
- A moved item of no blocks; whose moved addresses are not of one part; whose new
  place is not on one part in use or leaving, or is itself a moved address. Items
  that overlap.
- Sums in the root record and in the table of parts that are not those of the
  tables.

What needs more of the table to be seen (the sums of table 7, its overlaps, a new
place that is itself moved) is the checker's to find. A reader that meets one item
checks that item. Nothing is misread for it: what is read still has to have its hash.

A reader that refuses says so with an error. It does not guess, repair, or
fall back to a different interpretation; opening falls back only to an older
root, and for writing only when told to (section 7).

## 14. Joining and separating

The order of the writes, and what a cut leaves. Both are done by the writer between
two of its ordinary checkpoints. A checkpoint that changes the table of parts
changes **one** entry by **one** step.

### 14.1 Joining

| Step | Written | A cut in it or after it leaves |
|---|---|---|
| 1 | A flush of the partition, since an earlier try may have written there and never flushed. Zeros over its two label blocks. Flush. The zeros are skipped if it has a good label of this pool, from a try that was cut | The pool as it was |
| 2 | Zeros over its two rings. Flush | The same |
| 3 | Its two labels: this pool, and a new part identifier (the one that is there, if step 1 was skipped). Flush | The same |
| 4 | A checkpoint `n`. Its root has the new part, in use; the part's data blocks are in table 5; the next first address has moved on. The record goes to **all** parts, the new one included | `n - 1`; or `n`, and the part has joined |

**Step 4 by section 7.** Record `n - 1` does not name the new part, and is on all the
parts that it names. If `n` is not complete, `h = n - 1`, and the pool opens
writable, without the new part. If it is, the part has joined. Nothing in between
is possible. The new part may hold nodes of checkpoint `n` itself, since nothing
counts before the root does.

**Checkpoint `n` holds the joining and no change of a program.** What programs have
changed goes into a checkpoint of its own before it. So no file depends on a part
that only ever got record `n`.

**May a partition be taken** that has a label of this pool, and no entry in root `h`?

| Its slots | Meaning | `join` |
|---|---|---|
| At most one slot number that is not zero | At most one root was ever written there. A second one is written only when the first counts, and then `h` would name the part. So it never counted | Takes it, from step 2 |
| Two or more, or one that does not read | It was a part, and may hold files | Refuses it |

(A take-over at `n` adds a spare, a second slot number. That happens only where an
instance found `n` complete. If a failed flush then takes `n` from the other parts
after all, the partition is refused although it holds no file. That is the safe
side: it can be zeroed by hand and joined.)

A block with the label's magic and a wrong hash, with both rings zero, is a cut in
step 3. It is taken, from step 1.

Any other partition is refused if a label block, or a slot of the two rings, begins
with a magic of this format, if it has a label of another pool or another version, or
if one of these 130 blocks does not read. The writer looks at nothing else on it:
that the rest is given up is a person's word, asked for before.

### 14.2 Separating

| Checkpoints | What they do | May begin when |
|---|---|---|
| 1 | The part is **leaving**. Nothing new is written to it | The other parts in use have room for its used blocks and for what 8.1 asks; no other part is leaving, emptied or out |
| Many | Pool-tree nodes on it are written anew elsewhere, as replaced nodes always are. Used blocks are copied to free blocks of parts in use, and get their items in table 7. Items whose new place is on the part are changed | |
| | Each copy is read back and compared with the original. One that differs is copied again, **to another place**; the first goes to table 6 | |
| 1 | The part is **emptied** | Each of its addresses is free or held |
| Some | Its runs are taken out of table 5 | |
| 1 | The part is **out**. The record goes to the **other** parts only | None of its runs is in table 5 |
| 3 | Ordinary ones, empty if need be | |
| None | Zeros over its rings, flush; then zeros over its labels, flush | The newest four roots do not name it |
| 1 | The entry goes. What is still held for it stays in table 7 | Its labels are zero, or the partition is not here |

- **A copy is like any new data:** written to free blocks, and flushed before the
  root whose table names it (7.1, step 3). The original is not written over, as
  nothing on a leaving part is given out. So root `n - 1` finds the original, root
  `n` the copy, and both are whole.
- **No note of the progress is needed.** What is used at its own place on the part
  has still to be moved. An opening goes on from the state in root `h`, compares
  every copy of the part's own blocks once more, and counts the three checkpoints
  after "out" from itself.
- **When the copies are compared.** Those of the part's own blocks after all are made
  and a checkpoint has put them on the medium: the table says where both are. Where
  a block differs, the original is copied again only if it is right by the hash that
  a kept commit's pointer says, of the run at its own places or of the run as the
  table has it with this one block from its own place: after a separation that was
  stopped the original may have decayed since, and the copy is then the good one. A
  block that an earlier part had left on this one is compared in the step after its
  copy, since nothing says later where it was; a cut just there leaves that one copy
  uncompared, and its hash still tells.
- **What the comparison does not find.** Where three blocks of one run are bad, the
  original of one and the copies of two others, neither hash can be met, so no copy
  is made again: the run reads as an error, though its content could be put together.
  The comparison is against a write that went wrong, not in place of a second copy.
- **Before used blocks are looked for, what programs changed is in a checkpoint.** A
  node of the pool tree that a change has replaced is in no table until then, and
  would be taken for one that is used: it would be given an item, and be waiting too.
- **Older versions.** The move gives none up. What it has still to move is kept back
  from transactions that add, so these find the pool full sooner, and then the rule
  of 8.2 drops the oldest commits for them. Whoever begins a separation is told
  before how much is left for programs (`Fs::room_to_separate`).
- **Stopping:** from leaving back to in use, in one checkpoint. The items stay, and
  the held addresses stay held. From emptied there is no way back.
- **The step to "out" by section 7.** Record `n - 1` names the part and is on it.
  Record `n` does not name it. If `n` is not complete on the others, `h = n - 1`:
  emptied. If it is, `h = n`, whether the partition is there or not.
- **The rings before the labels,** because the next opening finds the partition by
  its label, sees in root `h` that it is out, and clears it again. Torn labels over
  zero rings are what `join` takes (14.1).

**A block that does not read** on the leaving part is passed over. It stays used at
its own place, so "emptied" cannot begin. That ends when the versions that use it
are removed, or when a person gives them up. Then an item of table 7 gives the
block a new place that holds zeros. The run then fails its hash, so it reads as an error;
if it does not fail, zeros are what it held. Giving up a **node** of a
volume tree takes all below it from view, so the files and versions that hang on it
are named before the person is asked.

### 14.3 When a part is missing or old

7.2 says what opens. `accept` (S7) is the roll-back of 7.2 with three things before
it: all that the chosen root names is read and compared with its hashes; it is
refused if a record or a node does not read; and the person is told which files and
versions do not. A part that the chosen root does not name is then no part of the
pool.
