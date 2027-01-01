# Strands: several Pearl partitions as one volume

Status: **proposed**, 2027-01-01. Design only: nothing of it is built, and no code, test or boot was run for it.
Written against `598e2f12` (`master`).

**The owner's words.** "Can we support joining pearl"; "a logical collection of pearl volumes"; "I was talking about
joining them"; and, after being shown joining for space and joining for safety: "At this stage strands should just be
joining partitions together."

So a **strand** is several Pearl partitions joined into one volume: one name, one free space. This note has no
mirroring, no second copies of files and no choice per folder. They are named only where the disk format must not shut
the door on them.

**Marks.** *(read)*: read in the source or note named. *(guess)*: an estimate or a conclusion nothing checked.
*(memory)*: general knowledge, not checked. Line numbers are those of `598e2f12`. Section 8 of
`docs/design-pearl-sticks.md` is called "the earlier note".

**Words.** A **part** is one partition of a strand. The **first part** is the one that holds the volume's roots. The
others are **added parts**. A **root** is the small record that makes a checkpoint count.

## 1. Summary

1. **What you get.** Two to four Nacre partitions of one drive become one volume. It has one name, one list of files
   and one free space. A file can lie partly on one part and partly on another; nobody has to know.
2. **What it is good for.** Free areas of a drive that do not touch. On the laptop, `C:` lies directly in front of the
   Nacre partition. If Windows gives up more space, that space is *in front*, and a volume cannot grow forwards. A
   second partition there, joined, makes it usable. Nothing is moved and no file is rewritten.
3. **Adding a partition is quick and safe against a power cut.** The new partition is prepared first. Then one ordinary
   checkpoint makes it count. After a power cut the volume is either as it was, or joined. There is no third state.
4. **The name stays.** The volume keeps its identity, its alias and its versions. Only `undo` of programs that ran
   before the joining is no longer offered; their older versions are still there to `restore`.
5. **Only one drive at this stage.** Parts on two drives are refused: if either drive fails, the whole volume is lost.
   That waits for two copies of the file system's own records, which are not built. Sticks are refused: a stick can be
   pulled, and half a volume is no volume.
6. **All parts must be there.** If one is missing, the volume does not open, and Nacre says which part is missing. If a
   part is an older copy of itself, the volume opens for reading only. **On an internal drive it then stays read-only
   at this stage:** its files can be copied off, but nothing here makes it writable again. A power cut never causes this.
7. **The disk format changes, for strands only.** A volume that was never joined stays byte for byte what it is. An
   older Nacre refuses a strand in plain words, and never misreads or formats it.
8. **Joining cannot be undone at this stage.** Taking a part out needs its files moved first. That is a later stage,
   and the format leaves room for it.
9. **No kernel change**, no more programs and no more threads: one file service with two areas of one drive.
10. **Your laptop's drive needs a decision of its own.** The writing build may write one area of one drive. A strand
    needs two. I recommend it as the last stage, with its own go from you.
11. **A fault found on the way, worth fixing first.** With two Nacre partitions on a drive, today's Nacre takes the
    one that comes first on the drive. If that is the new empty one, your files seem gone, and a virtual machine's
    build would even make a new volume in it. The old files are not touched, but it is a bad surprise (section 4.1).

## 2. What can be joined

| Case | Verdict | Why |
|---|---|---|
| **Two partitions of one fixed drive** | **Yes: this stage** | Useful where free areas do not touch. The drive's failure takes both parts, and it would take a single partition too, so the risk of losing the drive is the same |
| Two partitions on two fixed drives | **Not now** | More room, but either drive's failure loses the whole volume. Needs the second copy of the records (3.6) and a second driver, for which the kernel's tables have no place (6.4) |
| Two partitions of one USB stick | **Refused now** | Little use: we make the stick and can give it one partition. Technically it is the first case, so it can be allowed later with little work |
| Partitions on two sticks | **Refused** | Both must be in, always. One pulled is a volume that stops |
| A fixed drive and a stick | **Refused, and I advise never** | The everyday volume would stop when a stick is knocked out, run at the stick's speed, and read a stranger's medium in the program that holds your files |

**Where the first case helps.**

- *Free space in front of the Nacre partition.* On the laptop `C:` ends where the Nacre partition begins
  (`docs/design-laptop-write.md` 5, "the ones before the Nacre partition") *(read)*. Shrinking `C:` again frees space
  there. A volume's place for the first root ring is at its start, so it cannot grow that way.
- *Free space with another system's partition in between*, a recovery partition for instance.
- *Free space right behind the Nacre partition.* Growing the partition would be neater. Nacre cannot grow a volume
  today: the label holds its size and the second ring lies at its end (`fs/src/format.rs`, `Geometry`) *(read)*. A
  second partition there, joined, gives the same room with no further feature.

**Where it gives little.**

- It is not faster. Both parts are on one drive.
- It is not safer. It is a little less safe than one partition: another system's disk tool can delete either part, and
  then the volume does not open.
- If nothing is on the Nacre partition yet, delete it and make one large one instead.

## 3. The disk format

### 3.1 What is there

- The data area's addresses are **virtual**: a pointer holds `v`, and the block is `65 + v`
  (`docs/filesystem-format.md` 2; `fs/src/format.rs:253`) *(read)*. So blocks of another partition can be given
  addresses of their own, and no pointer that exists has to change. This is what makes adding cheap.
- Table 7 of the pool tree is reserved for a segment table *(read)*. Nothing writes it.
- The reserved bytes of the version 1 root are checked to be zero (`fs/src/format.rs`, `RootRecord::decode`) *(read)*.

**Two things in the code that differ from the earlier note.** It said that an old reader refuses a set `incompat` flag.

1. **A flag in the label is not looked at.** `Fs::open` judges the features of the newest *root* only
   (`fs/src/fs.rs:851`). The label's flags are read and stored, and nothing tests them *(read)*.
2. **New bytes in a version 1 root would be dangerous.** A root with anything in its reserved bytes is an error that
   `open` steps over as if the slot were empty (the `_ => {}` arm of the slot loop in `Fs::open`). An old Nacre would
   then take an *older* root, from before the joining, **and write on from it** *(read)*.

An unknown **version** is handled as we need: one such root in any slot ends the opening, and an unknown label version
does too, in either copy that is looked at *(read: the same function)*. So strands use a new version number, as format
version 2 does, and not a flag.

### 3.2 Three layouts weighed

| | A. Plain concatenation | B. Segment table | C. A short table of runs in the root |
|---|---|---|---|
| What | The parts' blocks are numbered one after the other, in order | Addresses cut into 64 MiB segments; table 7 maps each to part and block (`docs/filesystem.md` D6) | One entry for each part: its identifier, its first address, its length. First addresses are multiples of 64 MiB |
| Cost now | Least | Most: the table, finding it before the tree that holds it can be read, an allocator that knows segments | Small: at most four entries, in the root record itself |
| Adding a part | Yes | Yes | Yes |
| A run across two parts | Can happen: free runs that touch are merged (`fs/src/store.rs`, `release`), and a chunk could then lie on both | No | **No**: there is always an unused address between two parts |
| Removing a part later | Needs another format | Yes | Yes, by growing into B: the addresses already fit its segments |
| Mirroring later | Needs another format | Yes | The same |
| Existing volumes | Fit | Do not fit without an exception: their data area is not whole segments | Fit: the first part is the entry "address 0, its length" |

**Recommended: C.** It costs little more than A and keeps what B is for. A pointer never says which partition it means,
so a later format can move blocks between parts and change only the table.

### 3.3 The table of parts, and how it is found

**It is in the root record, so nothing has to be read to find it.** The record is 512 bytes, as now. Its format version
is **3**:

| Offset | Size | Field |
|---|---|---|
| 0 | 208 | As in version 1. `free` and `waiting` count all parts together |
| 208 | 88 | Zero. Kept for the object tree of format version 2 |
| 296 | 1 | Which trees: 1. (2, format version 2's, is refused until the file service serves that version) |
| 297 | 1 | Number of parts, 2 to 4 |
| 298 | 22 | Reserved, zero |
| 320 | 4 × 32 | The parts in order. Each: identifier (16), first virtual address (8), blocks in its data area (8). Unused entries are zero |
| 448 | 64 | As now: the MAC's place, then the hash of bytes 0 to 480 |

- **Order.** Entry 0 is the first part. Its identifier is the pool identifier, its first address is 0.
- **First address of entry *i*:** the end of entry *i−1* plus one block, rounded up to a multiple of 16,384 blocks
  (64 MiB). The addresses between are in no table and are never free. They cost addresses, not space.
- **Most parts: four.** That is what fits in the record. More would need a larger record.

**The label of an added part** has the same magic, size and hash as today's, and format version **3**:

| Offset | Size | Field |
|---|---|---|
| 8 | 4 | Format version: 3 |
| 40 | 16 | The strand's identifier: the pool identifier of the first part |
| 56 | 8 | This partition's size in blocks |
| 116 | 16 | This part's own identifier, random |
| 132 | 92 | Reserved, zero |

The other fields are as in version 1, and the geometry too: label, ring, data, ring, label. It costs the 130 blocks
(520 KiB) that every volume has.

**The first part's label is not rewritten.** It stays version 1, as it does for format version 2, for the same reason:
a second write would open a second window for a power cut and say nothing new.

**What a reader must refuse**, beside today's list: a count outside 2 to 4; an unused entry that is not zero; a first
address that is not the rule's; a length that is not the partition's size less 130; two equal identifiers; a pointer or
a free or waiting run that is not wholly inside one part.

### 3.4 Where roots go, and when a commit counts

**Roots that count are on the first part only**, in its two rings as now. There is one place that decides.

**Each added part gets a stamp:** a copy of the same root record, in the same slot of its own two rings, written
**before** the root. A stamp is never opened as a root. It answers one question: is this part as new as the first?

| Step of checkpoint `k` | Where |
|---|---|
| 1. New chunks and tree nodes | Any part |
| 2. Stamp `k` | Both rings of every added part |
| 3. Flush. All of it must succeed | Every drive that has a part |
| 4. Root `k` | Both rings of the first part |
| 5. Flush. **Now the commit counts** | The first part's drive |

- **Cost on one drive.** A flush covers the whole drive, whatever area a client holds (`docs/filesystem.md` 4.3, rule 7)
  *(read)*. So there are still two flushes a checkpoint, and two more 4 KiB writes for each added part. On the laptop a
  flush took 0.84 ms (`docs/storage-bench-laptop.md`) *(read)*; the two writes are small beside it *(guess)*.
- **The stamp can be made before the flush.** The code has to be reordered for it: today `checkpoint_now` counts the
  write epoch and builds the record *after* the flush *(read)*. The stamp must carry the new epoch, or it would not be
  the same bytes as the root.
- **The first root after an opening** keeps its special order: a flush before anything, then ring A, flush, ring B,
  flush. The copied root of a full volume (`copy_root`) gets a stamp too.

**One more rule: root `n` is on the medium before any stamp `n + 1` is written.** For roots that an instance wrote
itself this is so already. The root that it *read* when it opened may be in the drive's cache only (an earlier flush
failed, and reads still show it). So before its first stamp, an instance of a strand writes the root it read again, the
same bytes in the same slot: ring A, flush, ring B, flush. Opening still writes nothing; this is done at the first
checkpoint. It costs two more flushes for each opening that writes.

Without this rule, a flush that failed, a restart and then a power cut would leave stamp `h + 2` beside root `h`, and the
volume would be read-only for good. Today's format survives any number of roots lost in this way
(`roots_lost_in_a_row`, `fs/tests/crash.rs`) *(read)*, and a strand must too.

**Why the delay of freed blocks still holds.** A block freed at checkpoint `s` is written again only after root `s + 3`
is on the medium. There is one line of roots and one sequence, so the argument of `docs/filesystem-format.md` 7 carries
over, **if a failure of any part fails the whole volume**, and if an instance begins with a flush of every part. Both
become rules. The argument has to be written out again in the format document before the code.

### 3.5 What a power cut can leave

At opening let `h` be the number of the newest root record on the first part, whether or not its trees read. Let `s` be
the newest stamp on an added part. Each added part is judged by itself, and the worst answer is the volume's.

| Found | How it came about | What opens |
|---|---|---|
| `s = h` | The normal state | The volume |
| `s = h + 1` | The cut fell between step 3 and step 5 | The volume at `h`. The next checkpoint is `h + 1` again and writes over the stamp |
| A torn stamp or root | The cut fell into the write | As above: the one before it is whole, in another slot |
| `s < h` | No power cut. The part is an older copy, or the drive said "flushed" and did not | Read-only, and said (section 5) |
| `s > h + 1` | The first part is an older copy, or the drive said "flushed" and did not | Read-only, and said |
| No stamp reads at all on a part in the table | Damage, or another partition's content | Read-only, and said |
| A ring does not read, with a device error | The drive. It says nothing about age | If the other ring answers, its answer counts. If not: read-only, and the error is said, not "older copy" |
| Stamp `h` is there and is not the same bytes as root `h` | Two copies of the volume were both written on | Read-only, and said |
| `s = h + 1`, and stamp `h` reads in neither ring | Damage: a cut does not touch the slot before | Read-only, and said |

So neither a power cut nor a flush that failed leads to a refusal, as long as the drive keeps what it called flushed.
That sentence is a test (section 9).

**A partition that is prepared for this volume and is not in its table** is judged by its stamps too. Joining writes stamp
`k`, then root `k`, and stamp `k + 1` only when root `k` is on the medium.

What is counted is the slots that are **not zero**, readable or not: both rings are all zero before every try, so a
damaged stamp errs on the safe side.

| Slots that are not zero | Meaning | What happens |
|---|---|---|
| None, or one (in either ring or both) | The joining was cut before it counted, or nothing but its own first checkpoint was ever made | The volume opens without it. It may be joined again |
| Two or more | **It was joined, and may hold files.** The first part is an older copy, or its newer roots do not read | The volume opens read-only. The partition is **never** taken again |
| A ring does not read | Not known | As if it had been joined |

The second row is what keeps a second `join` from wiping live files.

### 3.6 Is a second copy of the records needed?

"Records" are the trees: names, places, versions. Today there is one copy of them. `docs/filesystem.md` D6 wants two,
also on one drive, in stage F2, which is not built *(read)*.

| | Needed? | Why |
|---|---|---|
| Parts on **one drive** | **Not for strands** | A bad block or a dead drive does the same harm as to a single partition. The second copy is worth having for every volume, and strands do not change that |
| Parts on **two drives** | **Yes, before it is allowed** | The chance of losing everything is about the sum of the two drives' chances. With a copy of the records on each, the names stay readable when one dies, and so do files that lay wholly on the other |

The earlier note said that no joined volume may be built without the second copy. That was said of two drives, and I
keep it for two drives.

### 3.7 An older Nacre, and a volume that is not joined

| What an older Nacre meets | What it does *(read, not run)* |
|---|---|
| The first part of a strand | The label is version 1. The first root of version 3 in any slot ends the opening: "the pool on it is of format version 3, which this service does not serve" (`files/src/open.rs:50`). Nothing is written or formatted |
| An added part | The label is of version 3: the same words, nothing formatted |
| An added part with a damaged first label | It finds the second label, of version 3: the same words. With both damaged: `Foreign`, never formatted |
| A stick with two Pearl partitions | `Mixed`: not served, as today (`fat/src/find.rs`) |

**One gap, as narrow as it can be made.** If *every* root of version 3 on the first part were unreadable, in both
rings, an older Nacre would open the last root from before the joining, and could write. To narrow it, joining writes
four roots before it says "joined": then eight blocks would have to be damaged, and after that each checkpoint adds
two more. A new Nacre is not fooled even then: it finds stamps of several numbers on the added part, and only reads (3.5).

**A volume that is not joined** keeps root version 1, and not a byte of it changes. The golden image
(`fs/tests/data/golden-v1.txt`) must pass untouched.

### 3.8 What later stages would need from the format

| Later | How | What is ready now |
|---|---|---|
| Taking a part out | Move its segments to free segments of the other parts, and change the table. Files and versions are not touched | Addresses that are not places, and the 64 MiB grid |
| Many runs, as moving makes | The table grows out of the record: into a few blocks that the root names by part, block and hash | A new version number. A table outside the addressed space needs no "bootstrap segments" |
| Mirroring | An entry names two places; each needs the number at which it was last complete, and a lasting note of who was missing | The stamps on every part are the beginning of it |

None of it is designed here. The point is only that each is a new table and not new pointers.

## 4. Making a strand, and adding a partition

**There is one operation: add an empty partition to a volume that is there.** A new strand from two empty partitions is
an ordinary new volume on one, and then the other added. That leaves one path to build and to test.

### 4.1 First: the partition that is taken by mistake

`nacre_store::choose` takes the **first** partition of the Nacre type (`store/src/lib.rs:50`), and the table is sorted by
place on the drive (`gpt/src/lib.rs`, `partitions_capped`) *(read)*. On the laptop the new partition would lie in front
of the old one. Between making it and joining it:

- `full` takes the new, empty one and finds no volume: **the files seem gone**;
- a virtual machine's build, which may format, makes a new volume in it if it is all zero;
- the laptop's writing build sees two Nacre partitions and writes nothing (`SeveralNacre`, `nvme/src/guard.rs`).

The old volume is not touched in any of these. **The cure is a small step of its own, useful without strands:** the
storage manager looks at the labels of all Nacre partitions, takes the one that holds a volume, and allows formatting
only if the drive has exactly one Nacre partition. If two hold a volume it takes the first, as today, and names the
other in the log. A label of a version it does not know is not "a volume it can take", and it forbids formatting. Until a drive's owner uses a Nacre that has this, no second partition
should be made on it. An old stick started later still shows "no files", which the document for the owner must say.

### 4.2 The steps

Before the first write Nacre checks:

- the volume is open for writing at its newest root, and has written a root of its own since it was opened;
- the partition has the Nacre type and is on the same drive;
- it overlaps nothing, is not marked read-only, and is at least 64 MiB;
- it holds **nothing of ours** (below);
- the strand has a place free.

**"Nothing of ours"** has to be wide, since step 1 destroys what this check misses. The first 65 and the last 65 blocks
are read. The partition is refused if any of them

- begins with the magic of a label, of **any** version, known or not, and whether its hash is right or not;
- begins with the magic of a root record, in any slot, also when both labels are gone;
- does not read.

Two exceptions, so that a joining that was cut can be tried again: a partition prepared for this very volume, by a label
whose hash is right, that 3.5 allows to be joined; and a label with our magic and a *wrong* hash (torn in step 3) when
both rings are zero in every block. A label with a right hash that is not for this volume stays refused. A volume smaller or
larger than the partition is found by its start. What is *not* found: a volume whose start was overwritten and whose end
lies elsewhere. Another tool has then already destroyed it in part, and only the question (4.4) stands before the rest.

| Step | Written | A power cut after it leaves |
|---|---|---|
| 1 | Zeros over the new partition's two label blocks. Flush | The volume as it was. The partition is nothing |
| 2 | Zeros over its two rings. Flush | The same |
| 3 | Its two labels of version 3. Flush | The volume as it was. The partition says "prepared for NACRE-4F2A, not joined" |
| 4 | One checkpoint whose root has version 3, the table with the new part, and its blocks in the free table | Before its last flush: as after step 3. After it: **joined** |
| 5 | Three more checkpoints (3.7), forced, since a checkpoint with nothing changed writes nothing. Then the answer "joined". No other request is served before it | Joined |

**What is rewritten of the volume:** a few nodes of its own tables, and four roots. No file, no folder, no version. The
time does not depend on how much is on it.

**A power cut undoes it up to step 4, and nothing undoes it after.** It can be done again after a cut at any
write, where the stamps show that it never counted (3.5). If the partition has a good label for this volume, the second
try skips step 1 and zeroes only the rings: the label must stay, as it is what allows the next try.

**A full volume can be joined too**, which is when people want it. The checkpoint of step 4 needs room for a few nodes,
and it may take it from the new part: nothing counts until the root is there. *(guess: the allocator has to be given
the new run before the nodes are placed; to be settled in the format document.)*

### 4.3 Why the partition need not be blank

`may_format` wants a partition without a label to be zero in every block *(read)*. Space that came from Windows is not
zero. For joining I follow `make-stick` (`docs/design-pearl-sticks.md` 7): the person is shown the partition and types
its size and a word. Old data in it belongs to no root; it is free space and is written over in time.

What protects against the wrong partition, in order:

1. **The type.** Only a partition that somebody gave the Nacre type can be named. Windows' partitions have other types.
2. **An EFI system partition is never opened.** That rule stays.
3. **The gate.** On the laptop the driver refuses every write outside the areas built into the image (6.3).
4. **A partition that holds anything of ours is refused** (4.2), with no override. Nacre does not erase a volume to make
   room for another. Who means to must clear the partition with the other system's tool.
5. **The question**, which shows what is there, and which only a typed size and word answer.

### 4.4 Who may do it, and what is asked

An internal drive's partitions can be reached by no tool of ours on another computer, so **Nacre itself must be able to
join**. The host tool gets the operation first, for image files only, because it is where it can be tested best.

At the prompt the person names the volume and the partition's number:

```
> parts
The drive has 2 Nacre partitions:
  4   30.0 GiB   no volume
  5   20.0 GiB   NACRE-4F2A, 3.1 GiB free
> join NACRE-4F2A 4
Partition 4 of the same drive: 30.0 GiB, holds no Pearl volume. Something else may have been there before.
Joining makes NACRE-4F2A 50.0 GiB. What is in partition 4 now is LOST. No file of NACRE-4F2A is changed.
This cannot be taken back. From then on both partitions are needed: if either is deleted, all files are lost.
Older versions of Nacre will not open it. What programs changed before now can no longer be undone with undo.
Type the size of partition 4, 30.0 GiB, then JOIN:
```

Anything else ends it, with nothing written. Only the console asks; a program that the shell runs cannot. The word is
`join` and not `strand`, because it says what happens.

**Making the partition** stays with the system that owns the table. Nacre writes no partition table on a fixed drive.

### 4.5 Taking a part out: later

It needs the moving of 3.8, and as much free space on the other parts as the part holds. The space must be free in whole
pieces of 64 MiB, which an old and full volume may not have. Until it is built the way out is: copy the files to another
volume. The question above says so by "cannot be taken back".

## 5. A part that is missing, old, copied or foreign

| What is found | What happens | In words |
|---|---|---|
| A part is not there | The volume does not open. Nothing is written | `NACRE-4F2A is made of 2 partitions and 1 is missing: the second, 30.0 GiB. It cannot be opened without it.` |
| Only an added part is there | The same | `Partition 4 is the second part of NACRE-4F2A. The first is not on this drive.` |
| A part is older than the volume | Read-only | `NACRE-4F2A can only be read: its second partition is an older copy. Files that were changed since may not read.` |
| The first part is older | Read-only | `NACRE-4F2A can only be read: its first partition is an older copy than the second.` |
| Two copies were both written on | Read-only | `NACRE-4F2A can only be read: its partitions are from two different copies.` |
| Two partitions say they are the same part | The volume does not open | `There are two copies of the second part of NACRE-4F2A. Remove one.` |
| A part is prepared, not in the table, and never was (3.5) | The volume opens without it | `Partition 4 was being joined to NACRE-4F2A and is not. Type join again, or leave it.` |
| A part is not in the table, and **was** joined (3.5) | Read-only. `join` refuses it | `NACRE-4F2A can only be read: partition 4 was joined to it, and its first partition is an older copy that does not know it. Do not erase partition 4: it may hold files.` |
| A part of a volume that is not here | It is ignored and named in `parts` | `Partition 4 belongs to a volume that is not on this drive.` |

**Why not open without the missing part?** Files, and the records of where files are, lie on both parts. Without a
second copy of the records nobody can say beforehand what would still read. The host tool can later get a "read out what
can be read" for an emergency; it is not part of this stage.

**Is anything ever misread?** No. Every block is checked against its hash, so an old block is an error and never old
content shown as new *(read: `read_run`)*. The stamps are there so that Nacre does not *write* to such a volume.

**What it does not stop:** a forger, who can write any stamp. And two copies of the *whole* drive, which are equal in
all their parts: that is today's limit of a copied volume too (`docs/design-volumes.md` 5.3).

**A way back to writing** when a part is an older copy: a person says so with the host tool's `rollback`, as for an older
root today. It erases the newer stamps first, flushes, and then the newer roots: a cut in between leaves a volume that is
read-only still, and the tool can be run again. It can go back only to a number whose root and stamps are both there. On
an internal drive that tool cannot be used, so there such a volume stays read-only. That is a real cost of this stage;
the summary says it, and it is part of decision 5.

**While running.**

| | |
|---|---|
| One part fails (a bad block, an error on a write or a flush) | The whole volume fails as a single one does today: no more writes, opened again at its newest root |
| The driver ends and comes back | `REWIRE` (`docs/restart-w2.md`) gives the service one range today. It must give all of them, in one call or not at all. A message carries four capabilities, so four parts just fill one, with no room for another. The service then flushes, opens, and compares the stamps again |
| A part is pulled | Cannot happen while all parts are on one drive |

**What else touches it.**

- **Who wrote it last** (`WRITER`, `docs/design-pearl-sticks.md` 7.2). It answers from the newest root, which is on the
  first part. Nothing changes. It is used for sticks, which cannot be strands now.
- **Versions.** They go on. Versions from before the joining name only blocks of the first part and read as before. The
  joining makes no version, since no file changed.
- **`undo`.** It does not undo a joining. And joining opens the volume again (6.2), which gives it a new generation, so
  the runs remembered from before are no longer undone (`docs/design-run-undo.md` 3) *(read)*. The question says so.
  `restore` still brings back single files.
- **`off`.** As now: a last checkpoint, then the driver flushes and shuts the drive down. One drive, one driver.
- **`eject`.** It is for sticks. A stick that holds a part is refused when it is put in, with its reason.

## 6. Structure and rights

### 6.1 Which program sees both parts

**One file service, with a small joining layer at the bottom.** Two file services cannot share one tree.

```
 file service:  requests, versions, trees, one free space
                  | virtual address
                joining layer:  address -> part and block; a flush covers every part
                  |
                one session at the driver, one range of the kernel for each part
```

- **In the crate `fs`:** the table, its checks, and the allocator's rule that no run leaves a part. The address is turned
  into a block in one function (`Geometry::device_block`), but the bounds are checked in five other places, which all
  assume one unbroken area (`fs/src/store.rs`, `in_range`, `read_run`, `read_ahead`, `write_run`; `fs/src/check.rs`)
  *(read)*. Each needs the table. Other places use the size of the data area as an amount (the reserve, for one): they
  need the sum of the parts.
- **Below it:** a device made of devices, behind the same trait `BlockDevice`. It sends a batch on to each part, and it
  flushes those written since the last flush. The host tests use it with two separate test devices.

### 6.2 Who finds the parts, and who gets what

- **The storage manager** reads the partition table today, and ends before the shell starts. It would also read the first
  and last block of each **Nacre** partition and nothing else, and sort them by the strand's identifier. That is a pure
  function of a few blocks: tested on the host and fuzzed.
- **The root task** keeps the places of the parts, as it keeps one today (`Extent`, `supervise_storage.rs:467`), for a
  restart of the driver. It also keeps the places of other Nacre partitions, for `join`.
- **The file service** gets one range of the kernel for each partition whose label names this volume, in the table or not.
  It compares them with the table in the root. One too few: it does not open. One that is not in the table: 3.5 decides.
  That one's range is read-only.

**Nobody gets a window on more than the named partitions.** The driver binds a file service's session to **one** run of
blocks (`PIN`, `blk/src/call.rs`) *(read)*. It must learn a short list, one for each part. I advise against one bound
from the first part to the last: everything in between, Windows too, would be inside it. The list has room for two
entries today (`PINS_MAX`); two instances of four parts each need eight.

**Joining at the prompt** goes the way `eject` goes: the shell asks the root task, and never holds a range. One rule of the
driver decides the rest: **a session that is open is never widened** (`Pins::pin` refuses it, on purpose) *(read)*. I keep
that rule. So the session is ended and a new one opened:

1. The person has answered the question. `join` is refused while a program that was handed files is running.
2. The root task has the file service make everything durable (`QUIESCE`). If that fails, nothing more is done.
3. It releases the session, binds the service's badge anew to all the areas, and hands over the ranges. This is the path
   of `REWIRE` with one difference: `REWIRE` refuses while the old driver still answers *(read: `rewire`,
   `user/src/bin/files.rs`)*, so a planned form of it is needed, which only the root task's badge may ask for.
4. The service opens the volume again, with a new generation, checks the new partition itself, and does the steps of 4.2.
5. The root task keeps the new place once the answer is "joined". If no answer comes, it asks the service what the volume
   holds, and does not guess. If the service refused before its first write, it repeats 2 and 3 with the old areas only.
   Once step 3 of 4.2 has begun, the new area stays with the service, and the volume's own root says whether it is joined:
   after a failed last flush the root may be there all the same.

*Weighed and left:* a second session for the new area needs no release, but takes more of the driver's four places and a
buffer for each part. Letting an open session grow would weaken a security rule to save a second.

### 6.3 The laptop's gate: a decision of its own

The writing build for the laptop holds one serial number and **one** run of blocks (`Gate`, `nvme/src/gate.rs:30`). At
start the driver compares it with the drive's table. It wants exactly one Nacre partition, exactly there, or it writes
nothing (`check`, `nvme/src/guard.rs`) *(read)*.

| | Today | With two areas |
|---|---|---|
| A write is let through if | It lies inside the one area | It lies wholly inside **one** of the areas. Never across, never between |
| The table must show | Exactly one Nacre partition, at the area | Exactly as many Nacre partitions as areas, each exactly at one |
| The numbers come from | The laptop's own report | The same. The report must list both |
| The finished image is searched for | One gate line | One gate line that names all areas |

**What gets weaker, plainly.** More of the drive can be written. A mistake in the second pair of numbers is as bad as
one in the first. What does not change: the numbers are fixed when the image is built, and nobody types them.

**What it asks of you.** Shrink `C:` with Windows' own tool, with a backup and the BitLocker key at hand. Make the
partition and set its type. Then a report, a new stick, and the run. **From the moment the partition exists, the
present writing stick only reads, and may show no files** (4.1).

### 6.4 Tables and memory, counted

| | Today in `full` | With a strand |
|---|---|---|
| Domains | 16 of 16 (`top_total` and `SHARES`, `user/src/bin/root.rs`) *(read, summed by hand)* | 16: no new program |
| Threads | 63 of 64, with the reserve for a restart | 63 |
| Sessions at the driver | 4 places | The same: one session for the file service |
| Kernel ranges | 1 for the service | 1 for each part, at most 4. Each takes a slot in three programs at most |
| Session buffer | One | One |
| The service's budget | 32, 48 or 64 MiB by the machine's memory (`docs/filesystem-service.md` 9) | The same. The table of parts is under 1 KiB |
| The map of free space | Held whole; grows with how scattered it is | The same rule. A larger volume can be more scattered. The largest measured is 20 GiB |

**Two drives would need** a second driver: one domain and three threads. There is no domain free. That alone puts them
after larger kernel tables.

## 7. What the person sees

| Where | What |
|---|---|
| The name | One, as before. Joining does not change it, nor the alias: both come from the pool identifier |
| `volumes` | One line: `NACRE-4F2A  Pearl, 2 partitions, 50.0 GiB, 33.0 GiB free` |
| `files`, `show`, `copy`, `run` | Nothing new |
| Free space | One number, the sum. A file may be larger than either part |
| Errors | They name the volume and, where it matters, the part: section 5 |
| `parts`, `join` | Section 4.4 |

`volumes` shows no size and no free space today, as far as I found; it would be new for every volume.

**In the coming UI a strand is one slab.** It looks like any other volume. That it has two partitions is a line in its
details, and a missing part is a state of the slab, not half a slab. The word "strand" is for the documents. A person
should never need it.

## 8. What others do

| System | What it does | Taken | Left |
|---|---|---|---|
| **ZFS** | Spreads data over all devices of a pool. Says that running without redundancy is "strongly discouraged" [1]. Adding has a dry run, `-n` [2]. Removing copies the data away and keeps a mapping table in memory [3] | Showing what would happen before it does | Addresses that are places, which is why it needs that mapping table *(memory)* |
| **Btrfs** | Adding is "instant and does not affect existing data"; a device that holds a file system has to be forced; removing "needs to move all data from the device" [4]. Keeps two copies of metadata by default, on one device too [5] | Instant adding; a table between address and place; two copies before two drives | Forcing over an existing volume |
| **LVM** | Joins partitions below the file system [6]. Opens with a part missing only when told to, "for recovery or repair" [7]. Moves data with checkpoints, so that it can go on after an interruption [8] | Refusing when a part is missing; the way to move later | A layer that knows nothing of files: the file system above must be grown separately *(memory)* |
| **APFS** | The other way round: one partition, the container, holds several volumes that share its free space [9] | One number for free space | It does not answer our question |
| **Windows Storage Spaces** | A "simple" space has no redundancy: "the failure of a single drive results in data loss" [10] | Saying that plainly before it is done | Pools, virtual disks and volumes as three things to understand |

Sources, read 2027-01-01 through a summarising reader, so quotations should be checked before they are used elsewhere:
[1] [zpoolconcepts(7)](https://openzfs.github.io/openzfs-docs/man/master/7/zpoolconcepts.7.html), [2] [zpool-add(8)](https://openzfs.github.io/openzfs-docs/man/master/8/zpool-add.8.html), [3] [zpool-remove(8)](https://openzfs.github.io/openzfs-docs/man/master/8/zpool-remove.8.html),
[4] [btrfs-device(8)](https://btrfs.readthedocs.io/en/latest/btrfs-device.html), [5] [mkfs.btrfs(8)](https://btrfs.readthedocs.io/en/latest/mkfs.btrfs.html),
[6] [lvm(8)](https://man7.org/linux/man-pages/man8/lvm.8.html), [7] [vgchange(8)](https://man7.org/linux/man-pages/man8/vgchange.8.html), [8] [pvmove(8)](https://man7.org/linux/man-pages/man8/pvmove.8.html),
[9] [Apple, file system formats](https://support.apple.com/guide/disk-utility/file-system-formats-dsku19ed921c/mac),
[10] [Microsoft, Storage Spaces](https://learn.microsoft.com/en-us/windows-server/storage/storage-spaces/overview).

## 9. Stages

Sizes are lines of code and of tests, all *(guess)*. For comparison: format version 2 is 1,734 lines
(`fs/src/version2.rs`), and the stick maker 1,438 (`fs/src/stick.rs`).

| | Stage | Size | Tested by |
|---|---|---|---|
| **S0** | The right partition is taken when there are two (4.1). No format change; useful alone | 150 + 200 | Host tests of the choice. A boot with an empty Nacre partition in front of the volume: the files are there, the empty one is unchanged |
| **S1** | The format document, accepted by you. Then the engine: table, stamps, the joining layer, adding, the checker | 900 + 1,300 | Host tests only (below) |
| **S2** | The host tool: `join`, `info` and `check` on image files | 250 + 300 | Host tests. An image made here is refused by the tool of the revision before S1 |
| **S3** | Nacre opens a strand that the host made: storage manager, ranges, the driver's list, restart, messages | 600 + 500 | Boots: read, write, `off`, start again; a missing, an old and a doubled part; the driver ended in the middle of a write |
| **S4** | `parts` and `join` at the prompt | 450 + 400 | Boots: join and fill past the first part's size; killed at each step of 4.2; a wrong size, a wrong word, a volume as the target: nothing written |
| **S5** | The laptop: two areas in the gate, the report, the stick script | 300 + 400 | The laptop's layout in QEMU with a second partition in front; every block outside the two areas compared. **Then your go, and the run** |
| Later | Taking a part out. Two drives, after two copies of the records and larger kernel tables. Two partitions of one stick | not counted | |

S0 to S4 are somewhat more work than format version 2 was. Each stage is merged when it passes, and is useful or
harmless alone. Until S3 nothing in Nacre itself changes but S0.

**Tests of the engine (S1).**

- **Power cuts.** `fs/tests/crash.rs` keeps every subset of the writes that no flush covered *(read)*. It gets a strand on
  **two separate test devices**, each losing its own subset, with one record of the order over both. So the order of 3.4
  is proved without leaning on "one flush covers the drive", and two drives later rest on the same tests. What is cut:
  ordinary work, adding at every step, and a second cut in the work after the first.
- **The rule of 3.5** as a test: no cut and no failed flush leads to read-only or to a refusal. `roots_lost_in_a_row` is
  run on strands, and must end writable as it does today.
- **Joined before, or not:** the first part put back to before the joining, and all its version 3 roots destroyed. Both
  must be read-only, and `join` must refuse. A joining cut at every write must be joinable again.
- **Old parts.** Each part put back to each of its earlier states: never a write, never wrong bytes.
- **The model** (`fs/tests/model.rs`) with a volume that is joined in the middle of a run.
- **No run crosses a part:** the checker refuses one, and a forged free table that has one is refused.
- **Fuzzing.** The fuzz target `fs` gets strand images and a second device. The sorting of partitions by their labels
  gets a target of its own.
- **Golden images:** version 1 unchanged, and a new one for a strand.

**In QEMU:** one NVMe disk with two Nacre partitions, and one virtio disk. A boot with two disks shows that parts on two
drives are refused. Killing QEMU does not lose what the host has taken, so these boots do not test a drive's cache; the
host tests do (`docs/design-laptop-write.md` 4).

**Time.** Pull request checks stay within 15 to 20 minutes: they get a small set of the cuts and the one boot that a
change touches. The long set of cuts and the other boots go to the daily run, and fuzzing to the nightly one. Everything
runs on GitHub's runners.

## 10. Decisions for the owner

| # | Decision | Recommended | The alternative |
|---|---|---|---|
| 1 | **Disk format:** a new version 3 for strands, with the table of parts in the root (3.3) | Yes. Volumes that are not joined do not change. The format document comes to you before any code | The full segment table now: more work and more risk, and nothing more for this stage |
| 2 | **Which parts:** only partitions of one fixed drive | Yes | Two drives as well: then the two copies of the records and larger kernel tables come first |
| 3 | **Limit:** 2 to 4 parts, each at least 64 MiB | Yes | More parts: a larger root record |
| 4 | **A missing part:** the volume does not open | Yes | Open for reading what still reads: needs the second copy to be honest |
| 5 | **An older or copied part:** read-only, never written. On an internal drive it stays so at this stage (section 5) | Yes: the files can be copied off | Refuse it altogether; or build a way back to writing at Nacre's prompt first |
| 6 | **Security rule:** `join` at Nacre's prompt, after the typed size and word, only for partitions of the Nacre type that hold nothing of ours. An open session is still never widened | Yes | The host tool only: then an internal drive can never be joined |
| 7 | **Security rule:** a partition with old data in it may be joined, and need not be all zero | Yes, since the person confirms it | Zero it first, as at the first set-up of the laptop: one more stick, and minutes of writing |
| 8 | **Security rule:** the laptop's gate may hold two areas (6.3) | Yes, as the last stage, with a go of its own | One area for ever: then strands are for virtual machines and future PCs only |
| 9 | **Sticks** in strands | No | Two partitions of one stick later; a stick with a fixed drive never |

**Questions.**

1. **May strands get a disk format version of their own (decision 1)?** I recommend yes. It is the base of everything
   else, and no volume that exists is changed.
2. **Is one drive enough for now (decision 2)?** I recommend yes. Two drives double the chance of losing everything, and
   no machine we use is known to have two.
3. **Do you want this for your laptop (decision 8)?** I recommend deciding it only after S4, when it has run in virtual
   machines. If the answer is surely no, I would build S0 and wait with the rest: no other machine of ours needs it.
4. **Is it acceptable that joining cannot be taken back at first?** I recommend yes, said plainly in the question on the
   screen. Otherwise taking a part out has to be built before `join` is offered.
5. **Shall S0 be built now, whatever you decide on strands?** I recommend yes. It is small, and it keeps a second
   partition from hiding your files.

## 11. What is not verified

- Nothing was run. What an older Nacre does (3.7) is read from the code; S2 and S3 must show it with real images.
- That the delay of freed blocks holds with two parts, and that a stamp is never more than one ahead (3.4), is argued
  here, not proved.
- That a full volume can be joined (4.2) is a guess until the allocator's part is written down.
- The cost of the stamps is an estimate. All sizes of work are guesses.
- How Windows places the free space when `C:` is shrunk, and whether another partition is in the way, was not looked at
  on the laptop.
- Whether a volume much larger than 20 GiB opens within the service's memory has not been measured, joined or not.
