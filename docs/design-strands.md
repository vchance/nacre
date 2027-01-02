# Strands: joining and separating partitions while Pearl runs

Status: **proposed**, 2027-01-02, third version. Design only: nothing of it is built, and no code, test or boot was run.
Written against `598e2f12`.

**The owner's words.** "At this stage strands should just be joining partitions together." Then: "the design has to
support both joining and separation and all while live at the same time"; "supporting prior pearl formats is not
required"; and of old volumes: "it doesn't need to do anything with an old volume. we control that".

A **strand** is a Pearl volume on one or more partitions: one name, one free space. Every volume is a strand; most have
one part. **Joining** adds a partition. **Separating** takes one out: its data first moves to the others, the volume
keeps every file, every version and its name, and the partition ends free. No mirroring, no copies of files, no choice
per folder.

**Marks.** *(read)*: read in the source or note named. *(guess)*: an estimate, or a conclusion nothing checked. *(memory)*:
general knowledge, not checked. **Words.** A **part** is one partition of a volume. A **place** is a block on a part. An
**address** is the number a pointer holds. A **root** is the small record that makes a checkpoint count.

## 1. Summary

1. **Join and separate, both while everything runs.** Files stay open. Programs go on reading and writing. Nothing is
   restarted, and `undo` of earlier runs keeps working.
2. **Joining takes moments,** whatever the size. No file is touched. A power cut leaves the volume as it was, or joined.
3. **Separating takes as long as moving the data takes:** on your laptop perhaps ten minutes for 20 GiB when nothing
   else happens, two hours or more when programs use the disk all the time (both estimates). It can be stopped. After a power cut, a restart or `off` it goes on by itself.
4. **Any part can be taken out, also the one the volume began on.** No part is special in the new format.
5. **It needs room, and says so first:** as much free space on the other parts as the leaving one holds, older versions
   included. Scattered free space will do. If there is too little, it says how much is missing and does not start.
   It never gives up older versions by itself to make room for the move. You can remove files or drop old versions, or
   join another partition first, and try again.
6. **Joining one while another leaves is allowed.** That is how a partition is replaced.
7. **What a person notices:** a single file operation may wait about 3 thousandths of a second longer during a move
   (estimate for your laptop). Real-time programs notice nothing unless they use files.
8. **One new disk format for every volume,** with no support for the earlier ones. That makes this design simpler, and
   about 1,700 lines of old code can go. We move the files on the laptop and on sticks by hand: the old version copies them
   to an ordinary FAT32 stick, and the new one copies them back. Their older versions stay behind. Nothing is cleared before
   you say yes.
9. **Parts on one fixed drive only, for now.** Two drives wait for a second copy of the file system's own records, since
   either drive's failure would lose the volume. Sticks are refused.
10. **All parts must be there.** If one is deleted by another system, the volume does not open. If one is an old copy of
    itself, the volume only reads, and a command at Nacre's prompt can make it writable again.
11. **Your laptop's drive is a decision of its own,** and the last stage. Its driver may write one area today. This
    needs two, and each new partition there needs a new stick and one start before it can be joined.
12. **A fault found on the way, to fix first:** with two Nacre partitions on a drive, today's Nacre takes the first one,
    also when it is empty. Your files then seem gone (9, stage S0).

## 2. What can be joined

| Case | Verdict | Why |
|---|---|---|
| **Partitions of one fixed drive** | **Yes** | Useful where free areas do not touch. Losing the drive loses a single partition too |
| Partitions of two fixed drives | **Not now** | Either drive's failure loses all. Needs the second copy of the records, and a second driver, for which the kernel has no place (7.4) |
| Two partitions of one stick | **Refused now** | Little use: we make the stick. Can be allowed later with little work |
| Partitions on two sticks; a fixed drive with a stick | **Refused** | One pulled is a volume that stops. The second would also let the everyday volume hang on a stick |

**What it is good for.** On the laptop `C:` ends where the Nacre partition begins (`docs/design-laptop-write.md` 5)
*(read)*. If Windows gives up more space, it is *in front* of the volume, and a volume cannot grow forwards. Joined, it is
usable. And it can be given back: separate it, and Windows can have it again. Joining is no faster, and a little less
safe than one partition, because another system's tool can delete either part.

## 3. The disk format

One new format. There is one version number, and anything else is, to Nacre, a partition with no volume it knows. The
magic words are new too, so an earlier Nacre does not take a new volume for its own. Trees, versions, the dead list, the
hashes and the free and waiting tables stay as in format version 1 (`docs/filesystem-format.md` 4 to 9), but for what is
said here.

### 3.1 Every part is alike

| On every part | What |
|---|---|
| First and last block | **Label**: magic, version, volume identifier, this part's own identifier, its size, the sizes of block, node and ring, a hash. Written once |
| After the first, before the last label | **Root rings** A and B, 64 slots each, as now |
| Between | Data |

- **The volume's identity** is the volume identifier. It is in every label and every root, so it does not hang on one part.
  Name and alias come from it and never change.
- **The root record** fills a 4 KiB slot and is hashed whole. It holds what it holds today, and **the table of parts**:

| For each part | Size |
|---|---|
| Identifier | 16 |
| First address, and number of data blocks | 8 + 8 |
| State: in use, leaving, emptied, out | 1 |
| Reserved | 31 |

The record also holds the number of moved blocks (3.3) and the next free first address. There is room for 16 entries. **The
limit in use is four**, leaving ones included.

- **Addresses.** An address is a part's first address plus an offset. First addresses are multiples of 64 MiB, with at least
  one unused address before the next, so no free run ever reaches over two parts. A first address is **never given out
  twice**, also after its part has left. 64 bits are plenty.

### 3.2 When a commit counts

**The root is written to every part, and it counts when it is on all the parts it names.** In this section "names" means
as in use, leaving or emptied. A part that is "out" gets no record and is not needed.

| Step of checkpoint `n` | |
|---|---|
| 1 | Chunks and nodes, on any part. Flush |
| 2 | The same root record `n` in both rings of every part it names. Flush. **Now it counts** |

On one drive these are two flushes, as today, and two more 4 KiB writes for each further part.

**Opening, in this order.**

1. **Is a part missing?** Look at the newest record on any part that is here. If it names a part that is not here, that part
   is missing, whatever older records say. This comes first: a root from before a joining does not name the part that
   joined, and would else pass for a whole volume.
2. **Which root counts?** The highest number whose record is the same, byte for byte, on all the parts that it names. One
   ring of a part is enough. Call it `h`.

**One rule keeps this tight: record `n + 1` is written nowhere before record `n` is on the medium of every part.** For
records that an instance wrote itself, the flush shows it. The record it *read* at opening may be in the drive's cache
only, after a flush that failed. So before its first own root it writes the one it read again, the same bytes: ring A,
flush, ring B, flush. That costs two more flushes for each opening that writes. Opening still writes nothing.

| Found at opening | How it came about | What opens |
|---|---|---|
| `h` on all, nothing newer | Normal | The volume |
| `h` on all, `h + 1` on some, or two different `h + 1` | Cuts during step 2. `h + 1` was never confirmed to anybody | The volume at `h` |
| Anything newer than `h + 1` on a part of this volume | A part is an old copy, or two copies were both written on, or the drive said "flushed" and did not | Read-only (section 6) |
| No root counts at all | A part is a copy more than 64 roots old | Read-only, if the trees of some root read. Never "no volume" |
| `h` counts, and its trees do not read | Damage, as today (`OlderRoot`) | Read-only, at the newest root that reads |
| Both rings of a part do not read | The drive | Read-only, and the error is said |
| A part is missing (1 above) | Deleted, or not on this drive | Nothing |
| A part is missing, and the root one before the newest counts on the parts that are here | A joining that was cut, or only just done, and then the new partition was deleted. The two look the same | Read-only, at the root before the joining. `accept` is the way out |

"Read-only" shows the newest root whose trees read **and that names no missing part**. It may be newer than `h`.

So neither a power cut nor a failed flush leads to a refusal, as long as the drive keeps what it called flushed. That
sentence is a test. What cannot be told from a cut: a part put back to exactly one checkpoint earlier. The volume then opens one
checkpoint back, and is whole, because blocks freed by `h + 1` are not written again before three more roots.

**The delay of freed blocks** (`docs/filesystem-format.md` 7 and 8) holds as today if two rules are kept: a failed write or
flush on any part fails the whole volume, and an instance flushes every part before its first write. There is one line of
roots. The argument has to be written out in the format document before code.

### 3.3 The table of moved blocks

When a block is moved, the pointers to it must not change: every older version holds some, and every hash above them
would change. So a **moved table** says where an address is now.

| Key | Value |
|---|---|
| `07`, old address | new place, number of blocks |

- It is consulted only for addresses of a part from which something has moved, or that is no longer in the table of parts.
  If a present part's address is not in it, the address is its own place. If a gone part's address is not in it, that is damage.
- **No chains.** A new place belongs to the table and to no pointer. If it must move again, the entry is changed.
- **The pool tree's own nodes are never in it.** That tree keeps no history, so its nodes are simply written anew
  elsewhere. Therefore the table can be found: the root names the pool tree directly.
- An old address in the table is **held**: neither free nor waiting, and not given out, until nothing points to it.
- When the last version that uses an address goes, its entry goes. **Both** the new place and the old address then go to the
  waiting table, with the usual delay: roots from before the move name the old one directly. The old address does so only
  while its part is in use or leaving. Later it is simply forgotten: it is never given out again.
  New writes never need it. So the table shrinks as files are rewritten and old versions dropped.
- It is not kept in memory. It is read like any part of the pool tree, through the cache of nodes.

Every block is then exactly one of: free; waiting; a pool-tree node; used at its own address by a kept version; held;
or the new place of a moved one. The checker proves it.

### 3.4 Ways weighed

| | For | Against |
|---|---|---|
| **Move whole 64 MiB pieces, change a table of pieces** (`docs/filesystem.md` D6; this note's earlier plan) | Small table, held in memory | Needs whole free pieces, which an old and full volume does not have. Copies free blocks too |
| **A moved table of runs of any length** | Any free block will do. Only used blocks are copied | One lookup more for moved blocks. The table stays as long as old versions do |
| Rewrite all pointers | No table | Every version would have to be rewritten, with new hashes and identifiers |

**Recommended: the second.** ZFS removes a device in this way and keeps such a table [1].

### 3.5 Room for a second copy of the records

Needed before two drives. A pointer to a node gets 8 reserved bytes, where a second place could stand. That costs about 6 %
more in interior nodes *(guess)* and nothing else. The second copy itself is not designed here.

### 3.6 What becomes simpler, and what code goes

| Goes | Why |
|---|---|
| A "first part" with the roots, and stamps on the others | Every part is alike |
| Three extra checkpoints after joining; the rules about what an older Nacre does | Not required |
| The feature flags and their rules; `FILE_FLAGS`; `refuse_version_2` | One version |
| Format version 2 beside version 1: `fs/src/version2.rs` (1,734 lines), its conversion, and the branches on the version in other files | No program makes such a volume (`docs/filesystem-service.md` 9) *(read)*. What it was for is in the list of 10.2 |
| The golden image of version 1 | A new one takes its place |

## 4. Joining, live

**There is one operation: an empty partition is added to a running volume.** The person has answered the question of 7.5.

| Step | Written | A power cut after it leaves |
|---|---|---|
| 1 | Zeros over the partition's two label blocks. Flush. Skipped if it has a good label for this very volume, from a try that was cut | The volume as it was |
| 2 | Zeros over its two rings. Flush | The same |
| 3 | Its two labels. Flush | The same. The partition is prepared |
| 4 | One checkpoint whose root names the new part, on **all** parts, with its blocks in the free table | Before the last flush: as after step 3. After it: **joined** |

- Steps 1 to 3 touch only the new partition. The service does them between requests. Step 4 is a checkpoint like those
  the service makes all the time. What programs have changed goes into one checkpoint before it, so that this one holds
  the joining and nothing else. The next checkpoint is an ordinary one.
- **A full volume can be joined.** Step 4 may put its nodes on the new part, since nothing counts before the root does.
- **A try that was cut can be repeated.** Before every try both rings are zero, and a second root is written to the new
  part only when the first one counts. So:

| On a partition that has a label for this volume and is not named in root `h` | Meaning | `join` |
|---|---|---|
| At most one slot number that is not zero | It never counted, so it holds no file | Takes it |
| Two or more, or a ring that does not read | It was a part once, and may hold files | **Refuses it** |
| A label with our magic and a wrong hash, and both rings zero | Cut in step 3 | Takes it |

**What `join` refuses otherwise:** another type of partition; an EFI partition; one that overlaps another or is marked
read-only; less than 64 MiB; one on another drive; one that holds a volume of this format, or any label or root with our
magic in the first or last 65 blocks. What else was on it is shown as "not known" and lost after the question. That
includes a volume of an earlier format.

## 5. Separating, live

### 5.1 Before it starts

The service counts, from tables it has in memory, and says:

- **used:** the blocks of the part that are neither free nor waiting nor held (moved already in a try that was stopped),
  older versions included;
- **room:** the free blocks of the other parts, less the reserve, less a bound for the moved table (64 bytes for each run to
  move, and for each free run it may be split over) *(guess)*.

If used is more than room, it does not start and says what is missing. It does not drop history: how much to give up is the
person's decision, with the commands for it. At least one part in use must remain. One part may leave at a time.

**What is left for programs** is said too, before it starts: the room, less what is to be moved. A program that fills it
makes the oldest versions go, by the rule that holds on every full volume, and then sooner than without the move. The move
itself never gives one up.

### 5.2 The steps

| State of the part | What happens | A power cut leaves |
|---|---|---|
| **Leaving** | One checkpoint sets the state. From then on nothing new is written to the part. Room for what is still to be moved is kept back from programs: to them the volume already has its later size | Leaving, or still in use |
| | **a.** Pool-tree nodes on the part are written anew elsewhere, at most 32 in each checkpoint | Some moved; the rest follows |
| | **b.** Entries of the moved table that point to the part: copied, entry changed | The same |
| | **c.** All other used runs, in order of address: copied, entry made | The same |
| | **d.** Compared: every copy is read and compared with the original, which is still there. One that differs is copied again, to a new place, since a root may name the first | Comparing begins again |
| | Checkpoints until nothing on the part waits | |
| **Emptied** | Its free entries are taken out of the free table, some in each checkpoint | Goes on |
| **Out** | One checkpoint, written to the **other** parts only, no longer needs it. **Now the volume stands without it** | Emptied, or out |
| | Three more checkpoints, so that no older root which may still be wanted lies on it | Out |
| | Its rings are zeroed, flush; **then** its labels, flush. The label is what the next start finds it by | Out. Clearing begins again. Torn labels over zero rings are a partition that `join` takes (4) |
| Gone | One checkpoint drops the entry. "Partition 4 is free" | Gone |

**Why a power cut at any write is safe.** A copy goes to free blocks and is written before the checkpoint whose table names
it, like any new data. The original is not touched until the part is out. At every root the table and the blocks agree.

**No record of progress is needed.** What is not in the table has still to be moved. After a start the service sees
"leaving" in the root and goes on.

**While it runs.** A file that is deleted or changed meanwhile frees its blocks wherever they are; that only leaves less to
move. A read asks the table and gets the copy or the original. The service does one thing at a time, so no request ever
sees a half-made move.

**Stop.** In the state "leaving" the part can be set back to "in use", in one checkpoint. What has moved stays where it is,
and its old addresses stay held until their versions go, so that much room is missing on that part. After "emptied", which
lasts seconds, it is too late to stop, and it says so.

**A bad block on the leaving part.** The move passes it by and goes on. At the end it names the files and versions that
could not be moved, and waits: still "leaving", nothing lost that was not lost before. The person can

- remove those files or versions, after which it finishes; or
- type that they are given up. A block of zeros then takes the place of each. It fails its hash, so reading it gives an
  error, as today, and never wrong content.

A bad block where a copy is written fails the volume as any failed write does today. It opens again, and the move goes on.

**What is left on the partition.** It keeps its type, has no label and can be joined again or given to another system. The
old content is **not wiped**: another system's tools could read it. `separate ... wipe` can write zeros over all of it; that
takes as long as writing the whole partition.

### 5.3 How fast, and how programs are spared

The move works in slices of 256 KiB. Basis: on the laptop the service wrote about 160 MiB/s inside the disk calls, a flush
took 0.84 ms, and a durable request 2.25 ms in the middle and 3.4 ms for the slowest tenth
(`docs/storage-bench-laptop.md`) *(read)*. Reading is taken to be as fast *(guess)*.

| | Value | What follows *(all guess)* |
|---|---|---|
| A slice: read and write 256 KiB | about 3 ms | The longest a request waits for the move |
| Nobody asks for anything | Slice after slice | About 80 MiB/s. 20 GiB in 4 to 5 minutes, comparing about as long again |
| Programs are at work | One slice in 50 ms | 5 MiB/s, at most about 6 % of the service's time. 20 GiB in about 70 minutes, and comparing on top |
| Checkpoints | Those that programs cause, and one after every 64 MiB moved | 2 to 4 ms for each, beside the 800 ms that 64 MiB take |

These figures hold for long runs. Where free space is in single blocks, a slice is up to 64 places and 64 entries, so a
slice is also bounded by its number of pieces (16 to begin with), and the move is then slower. All three numbers are settings
of the build and are to be measured. Afterwards, reading a moved block
costs up to three more node reads when they are not in the cache.

**`off`** finishes the slice, makes the last checkpoint and ends as now. It does not wait for the move. **The next start**
opens the volume, and the move goes on when 10 seconds have passed. `parts` shows it.

### 5.4 Both at once

**Joining while another part leaves: allowed.** A joining is three small writes to a partition nobody uses, and one
checkpoint. To the move it means more free blocks. Replacing a partition is therefore: join the new one, then separate the
old one. With too little room, a join in the middle also lets a move go on.

**Refused:** two parts leaving at once (each would count on room in the other); joining the partition that is just
leaving (`stop` is the way); a fifth part. With four parts in use, one must leave before another can come.

### 5.5 Splitting a volume into two

Not the same thing, and not cheap. Two volumes cannot share versions: a version is of the whole volume, and its blocks lie
on all parts. The way is: separate the partition, make a new volume on it, and copy the files wanted. Their history stays
behind.

## 6. A part that is missing, old or copied

| Found | What happens | In words |
|---|---|---|
| A part is missing, told by the newest record that is here (3.2) | The volume does not open; but for the last row of 3.2 | `NACRE-4F2A is made of 2 partitions and 1 is missing, 30.0 GiB. It cannot be opened without it.` |
| A missing part that was already "out" | It opens, and the entry is dropped | Nothing |
| The parts do not agree (3.2) | Read-only | `NACRE-4F2A can only be read: its partitions are not of the same time. Type accept NACRE-4F2A to look at what can be kept.` |
| Two partitions say they are the same part | The volume does not open | `There are two copies of one partition of NACRE-4F2A. Remove one.` |
| One with this volume's label that root `h` does not name, and nothing newer than `h + 1` on it | The volume opens without it | `Partition 4 was once meant for NACRE-4F2A and is not part of it.` |
| The same, with something newer than `h + 1` | Read-only, as in the third row | The same words |

Nothing is ever misread: each block is checked against its hash *(read: `read_run`, `fs/src/store.rs`)*.

**The way back to writing: `accept`.** Live separation does not help here: what an old part lost is nowhere. But the
hashes can show what is lost. Read-only, the volume is opened at the newest root whose trees read and that names no missing part. `accept` then

1. reads everything that root names, records and contents, and compares the hashes: a few minutes for 20 GiB *(guess)*;
2. refuses if a record does not read, since the volume's order would not be known. It stays read-only;
3. otherwise lists the files and versions that do not read, often none, and says what time the volume goes back to, and if
   that is before a joining, which partition is then no part of it any more;
4. after the typed word, erases every other newer root on all parts, flushes, and writes this one to all parts.

A cut in between leaves it read-only, and it can be typed again. Files that did not read stay as files that give an error.
So the state is no longer for ever, on an internal drive too. What stays: **a missing part is the end of the volume**, until
there is a second copy of the records, and then only for reading.

**While running.** An error on a write or a flush of one part fails the volume as today: it is opened again at its newest
root, with a new generation. That is so without strands too, and it is the one case in which `undo` of earlier runs is lost.

**Others.** `WRITER` (`docs/design-pearl-sticks.md` 7.2) answers from root `h`, as now. Versions from before a join or a
separation read as before. Neither makes a version, since no file changes. `eject` is for sticks, which are no strands now.

## 7. Structure, rights, what is seen

### 7.1 One file service, one session for each part

Two file services cannot share one tree. The joining layer is at the bottom of the service: it turns a place into a part
and a block, sends each write to its part, and flushes.

**Live joining and the driver's rule.** The driver refuses to widen an open session, on purpose (`Pins::pin`,
`blk/src/call.rs`) *(read)*. The earlier version of this note ended the session for that reason, and so cost open work and
`undo`. This is the way without it: **every part has a session of its own, with a badge of its own.** No session is ever
widened. A new area gets a new session, and only the root task can allow it.

1. The shell asks the root task, by the partition's number, start and size, which are what the person has confirmed (7.5). The
   root task takes only a partition of its record of free ones (below), and **first** notes that it may belong to the volume,
   for a restart.
2. It binds the badge of a free place to exactly that area (`PIN`), and gives the service a range of the kernel for it, in a
   new request that only the root task's badge may make (`JOIN`).
3. The service opens the session between two requests, checks the partition itself (section 4) and joins it. Its other sessions
   are not touched. The volume is not opened again, so the generation stays, and with it open files, transactions and
   `undo` (`docs/design-run-undo.md` 3 asks for the same generation) *(read)*.
4. After "gone" the service closes the session; the root task releases the badge and takes the range back.

The shell asks with a call on an endpoint that only it is given, after a signal on the notification that the root task's
supervisor waits on anyway (as `off` does). The supervisor waits at most a second for the call, so a shell that signals and
does not call holds nothing up. Programs are given neither capability.

**The record of free partitions** *(changed 2027-01-02)*. This note first had the root task look at the partition again at
`join`. It would have had to read the partition table itself: the storage manager has ended by then, and `full` has no free
domain to start it again (7.4). Instead the storage manager, which reads the table at the start anyway, tells the root task which
partitions of the Nacre type are in no volume: number, start and size. So the most trusted program has no parser for what
a drive holds. Nacre writes no partition table on a fixed drive. A table that something else changes after the start is
noticed at the next start, not before. What a partition holds is still checked at `join`, by the file service (section 4).

- **It is bounded, and it is checked,** since it comes from a program that parsed a drive. The record has a fixed number of
  places. The root task takes an entry only if its number is not there twice, its size is not zero, and it ends, without
  overflow, within the drive as the driver gives its size. It must overlap no other entry and no partition in use,
  the EFI partition among them. One entry that fails makes the whole record void: nothing can then be joined until the next start.
- **It belongs to one drive.** It is void once the driver is started for another drive, or a stick is changed. A driver that
  was restarted must say the same drive size as before, or it is void too.
- **The person confirms exactly what is joined.** `join` shows the number and the size, says that what is on the partition
  is lost, and asks for that size and the word. The root task gets the same number, start and size, and refuses if they are
  not those of its record.

**What changes in the driver's code:**

| | Today *(read)* | Needed |
|---|---|---|
| Badge | One for each instance of the service | Instance and part. `needs_pin` must cover them all, and a badge with no bound must still be refused |
| `MAX_SESSIONS`, `PINS_MAX` | 4, 2 | At least 8 each: four parts, for an instance and its successor. Other clients of the driver (the storage manager, test clients) use places only in the first start, before the file service's supervised instance, and are released before it starts: seven at most with the first file service's four *(read, counted by hand)* |
| Who is told of a failed flush (`Unflushed`) | By badge. `RELEASE` of a badge ends its record | By instance, or one failure would be told once more by each other session. **Releasing one part's badge must keep the instance's record;** only the release of the whole instance ends it. Otherwise a failure not yet told would be forgotten, and a commit called durable that is not |
| Capabilities with one call to the service | It takes 1 | 4, so that `REWIRE` can bring all ranges of a new driver at once |

A flush covers the whole drive (`docs/filesystem.md` 4.3, rule 7) *(read)*, so one is enough for all parts.

### 7.2 What a pause is made of

| Moment | Who waits | How long |
|---|---|---|
| Joining, steps 1 to 3 | The file requests of that time | 520 KiB of zeros and three flushes, in one go between two requests *(changed 2027-01-02: slices would save a few milliseconds once in a volume's life, and need a joining that is half done beside requests)*. The service says in the log how long it took |
| Joining, step 4; each change of state | The same | One checkpoint, 2 to 4 ms, as at any durable write |
| A slice of the move | The same | About 3 ms |
| Programs that do not use files, real-time ones among them | Nobody | The service and the driver run in the best-effort class (`docs/filesystem-service.md` 9) *(read)*. To be measured, not assumed |

### 7.3 When something crashes in the middle

| | |
|---|---|
| The file service | Started again, as today, with the ranges of all parts and of a partition that was being joined. That one may have no label yet: then it is left out, and nothing is written to it. The root on the disk says what counts. A move goes on. Open work and `undo` are lost as in any crash of the service today; joining and separating add no case |
| The driver | `REWIRE` with all ranges, or none. The service flushes, opens the volume, and goes on. Lost before the checkpoint that joins: the service says that it has not joined and holds nothing of the partition. Lost in that checkpoint: the partition stays noted, and the rewire finds out |
| The root task gets no answer to a join | It does not guess: the partition stays noted as one that may be a part, until the next start, and the shell says that it is not known and to look with `parts`, which asks the file service. It takes a range back only when the service has said that it holds nothing of the partition |
| A partition has left, or was to join and did not, and the service still has it | The service signals the root task, which asks which one it is. The service closes it with that answer; then the root task takes back its range and its session at the driver, and it may join again. The service does the same after a start and after a rewire, so an end in the middle leaves nothing behind |
| The machine | 4 and 5.2 |

**At a start** the storage manager, which reads the partition table today, also reads the labels of the **Nacre** partitions
and nothing else, and groups them by volume identifier. It is a pure function of a few blocks, tested and fuzzed.
Nobody gets a range of anything but those partitions.

### 7.4 The laptop's gate, and the tables

**A decision of its own.** The writing build holds one serial number and one area (`nvme/src/gate.rs:30`), and writes nothing
unless exactly one Nacre partition lies exactly there (`check`, `nvme/src/guard.rs`) *(read)*. Needed: up to four areas. A
write must lie wholly inside **one** of them. The table must show exactly as many Nacre partitions as areas, each exactly
at one. The numbers still come from the laptop's own report, and are never typed.

- *Weaker:* more of the drive can be written, and a wrong second pair of numbers is as bad as a wrong first.
- *Live has a limit here:* a partition that is not in the image cannot be joined. So for each new partition there is one new
  stick and one start. And when a partition that left is given to Windows, the table no longer fits the image: the next start
  only reads, until the next stick.

| Counted for `full` | Today *(read, summed by hand)* | With strands |
|---|---|---|
| Domains, threads | 16 of 16; 63 of 64 | The same. Two drives would need one domain and three threads more: there are none |
| Kernel ranges | 1 for the service | 1 for each part |
| Memory of the service | 26.3 MiB at most, of the smallest budget of 32 (`docs/filesystem-service.md` 9) | 512 KiB for each further part's buffer: 27.8 MiB with four. The move uses these buffers |
| Free-space map | Held whole, grows with how scattered the space is | The same. The largest volume measured is 20 GiB |

### 7.5 What the person sees

```
> parts
NACRE-4F2A   20.0 GiB, 3.1 GiB free
  partition 5   20.0 GiB   in use
Not used:
  partition 4   30.0 GiB   in no volume that this Nacre knows
> join NACRE-4F2A 4
Partition 4, 30.0 GiB, becomes part of NACRE-4F2A, which then has 50.0 GiB.
What is in partition 4 now is LOST. No file of NACRE-4F2A is changed.
From then on all its partitions are needed: if one is deleted by another system, all files are lost.
Type the size of partition 4, 30.0 GiB, then JOIN:
> separate NACRE-4F2A 5
16.9 GiB move from partition 5 to the others, which have 29.5 GiB free.
Everything goes on meanwhile. Programs have 12.0 GiB until it is done: if they fill that, old versions go sooner.
parts says how far it is. Stop it with: separate NACRE-4F2A stop
Type yes to begin:
> parts
NACRE-4F2A   30.0 GiB, 12.6 GiB free
  partition 4   30.0 GiB   in use
  partition 5   20.0 GiB   leaving: 10.7 GiB still to move, about 6 minutes
```

- How long it takes is said by `parts`, from what was moved so far; before it begins nothing was measured.
- Too little room: `Partition 5 holds 16.9 GiB and the others have 9.0 GiB free: 7.9 GiB are missing. Nothing was changed.`
- Only the console asks. A program that the shell runs cannot join or separate.
- `volumes`, `files`, `copy` and `run` know one volume. Free space is one number. **In the coming UI a strand is one volume
  like any other;** its partitions, a move and a missing part are lines in its details.
- Nacre writes no partition table on a fixed drive. Making a partition or giving one back is done with the other system's tool.

## 8. What others do

| System | What it does | Taken | Left |
|---|---|---|---|
| **ZFS** | Removing copies all allocated space to the other devices in the background, and keeps a mapping table [1] | That way: section 3.3 | Keeping the table in memory |
| **Btrfs** | Adding is "instant and does not affect existing data"; removing "needs to move all data from the device" [2]. Metadata twice by default [3] | Both while mounted | Moving by whole chunks |
| **LVM** | Moves pieces with a checkpoint for each, and goes on after an interruption [4]. With a part missing, opens only "for recovery or repair" [5] | Going on after a cut; refusing when a part is missing | A layer that knows nothing of files |
| **APFS** | One partition holds several volumes that share its space [6] | One number for free space | It is the other way round |
| **Storage Spaces** | Simple spaces: "the failure of a single drive results in data loss" [7] | Saying so first | Three kinds of thing to understand |

Read 2027-01-01 through a summarising reader; check quotations before using them elsewhere:
[1] [zpool-remove(8)](https://openzfs.github.io/openzfs-docs/man/master/8/zpool-remove.8.html), [2] [btrfs-device(8)](https://btrfs.readthedocs.io/en/latest/btrfs-device.html), [3] [mkfs.btrfs(8)](https://btrfs.readthedocs.io/en/latest/mkfs.btrfs.html), [4] [pvmove(8)](https://man7.org/linux/man-pages/man8/pvmove.8.html), [5] [vgchange(8)](https://man7.org/linux/man-pages/man8/vgchange.8.html), [6] [Apple](https://support.apple.com/guide/disk-utility/file-system-formats-dsku19ed921c/mac), [7] [Microsoft](https://learn.microsoft.com/en-us/windows-server/storage/storage-spaces/overview).

## 9. Stages

Sizes are lines of code + tests, all *(guess)*.

| | Stage | Size | Shown by |
|---|---|---|---|
| **S0** | **The right partition is taken when there are two.** `nacre_store::choose` takes the first of the Nacre type (`store/src/lib.rs:50`) *(read)*. New: the one that holds a volume; if two do, the first, and the other is named in the log; formatting only if the drive has exactly one Nacre partition. No format change; useful alone | 150 + 200 | Host tests; a boot with an empty Nacre partition in front of the volume |
| **S1** | **The new format, one part.** The format document, accepted by you, with what you choose from 10.2. Labels, root record, table of parts. The old code goes | 600 + 700, less about 2,000 | All tests of the file system that exist, on the new format. A new golden image |
| **S2** | **Several parts and joining, in the engine and the host tool** | 700 + 1,000 | Host only |
| **S3** | **Separating, in the engine and the host tool** | 1,100 + 1,600 | Host only. The hardest stage |
| **S4** | **Nacre runs a strand:** sessions, badges, ranges, restart, `parts` | 800 + 700 | Boots with a strand made by the host tool; a missing and an old part; the driver ended in the middle of a write |
| **S5** | **`join` at the prompt, live** | 400 + 400 | Boots: programs write and read all through it; files opened before stay open; `undo` of a run from before |
| **S6** | **`separate` at the prompt, live:** slices, limits, stop, going on, `off`; before it starts it says how much room programs have until it is done, and that old versions may go sooner if they fill it | 600 + 700 | The same, with the service and the driver ended in the middle, and both operations at once. Waits are measured |
| **S7** | **`accept`** | 350 + 400 | Every old state of every part |
| **S8** | **The laptop:** the gate, the report, the stick script | 300 + 400 | The laptop's layout in QEMU, every block outside the areas compared. Then your go, and the run |

S1 to S7 are about three times the work of the first version of this note *(guess)*. No volume that matters is made in the
new format before S3 has passed, so that a fault of the format found there costs nothing.

**How the move is proved (S3).**

- **A model on the host:** a volume as a list of files and versions, with no blocks. Random writes, removals, drops of
  versions, pins, joins, separations, stops and reopenings. After each step every file in every kept version must be equal to the
  model's. `fs/tests/model.rs` does this today for one part *(read)*.
- **Power cuts at every write,** with every subset of what no flush covered, as `fs/tests/crash.rs` does *(read)*, on
  **separate test devices** that each lose their own subset. So nothing rests on "one flush covers the drive", and two drives
  later stand on the same tests. In long runs, cuts at seeded moments, with a second cut while it goes on.
- **Missing parts:** each part taken away at every point of a run, also right after a joining: once the joining counted, never writable.
- **After each cut:** it opens writable, the checker passes, and the move can be finished **and** can be stopped.
- **Failed flushes:** `roots_lost_in_a_row` (`fs/tests/crash.rs`) runs on strands and must end writable, as it does today.
- **The checker** learns 3.3: each block exactly one thing, no chains, no pool-tree node in the table, nothing on a part that is out.
- **Full and scattered volumes:** free space in single blocks only; exactly enough room, and one block too little.
- **Bad blocks** on the leaving part, in contents and in records.
- **Fuzzing:** forged roots, tables of parts and moved tables; several devices; the grouping of labels.

Killing QEMU does not lose what the host has taken, so the boots do not test a drive's cache. The host tests do. **Time:**
pull request checks stay within 15 to 20 minutes, with a small set of cuts and the one boot that a change touches. The long
cuts and the other boots run daily, fuzzing nightly, all on GitHub's runners.

## 10. Decisions

### 10.1 For the owner

| # | Decision | Recommended | The alternative |
|---|---|---|---|
| 1 | **Disk format:** one new format for every volume, with no support for earlier ones | Yes. The document comes to you first | Strands beside the old format: more code and a special first part |
| 2 | **Trees:** those of format version 1, which run today. Version 2's code is taken out | Yes | Finish version 2's trees first (10.2, line 2): later, and two kinds of risk at once |
| 3 | **Which parts:** one fixed drive, 2 to 4 partitions, each at least 64 MiB | Yes | Two drives: first the second copy of the records, and larger kernel tables |
| 4 | **Separating never drops older versions by itself** | Yes | It drops the oldest to make room |
| 5 | **Speed:** one slice of 256 KiB in 50 ms while programs use the disk | Yes, then measure | Faster, with longer waits |
| 6 | **A separated partition is not wiped** unless `wipe` is typed | Yes, and it is said | Always wipe |
| 7 | **Security rule:** `join` at Nacre's prompt takes a partition of the Nacre type after the typed size and word, also one with unknown content | Yes | Only partitions that are all zero |
| 8 | **Security rule:** a file service may hold one session for each part, each bound to its own area. An open session is still never widened | Yes | Live joining would not be possible |
| 9 | **`accept`** makes a volume writable again whose parts do not agree, after it has said what is lost | Yes | It stays read-only |
| 10 | **Security rule:** the laptop's gate may hold up to four areas | Yes, as the last stage, with its own go | One area: strands on virtual machines and future PCs only |

### 10.2 Other changes that wait for a format change

Only a list. Each is its own decision. Sizes are guesses for code without tests.

| | Change | Cost | Now? |
|---|---|---|---|
| 1 | A second copy of the records (`docs/filesystem.md` D6) | 800 lines; about twice the metadata written | Only the room (3.5) |
| 2 | A kept version holds its own file only; "no history" can be set later (12v.3, 12v.4): what format version 2 was for. Two known faults come first: attributes of a file without history are lost (shown by a test, `3c2e2eda`, not merged), and dropping history needs too much memory or time | 1,500 lines, and the faults | Not with strands |
| 3 | Who made a change, in each version (`docs/design-run-undo.md` 1: "No commit says who") | A few bytes a version, 150 lines | Could go in |
| 4 | Each file knows its folders, so that changes below one folder can be found quickly (`docs/review-filesystem-f3.md` F-11) | One more item for each name, 300 lines | Could go in |
| 5 | Each file record says how many bytes its chunks store, so that a lost chunk is not read as zeros (the same, section on "read as zero") | 8 bytes that are there, 100 lines | **I would** |
| 6 | The amount a program has written, kept over a restart (`docs/design-storage-fairness.md` 1) | One small table, 200 lines | Wait |
| 7 | A mark "copy of another volume, up to version n", for backups with history (`docs/design-pearl-sticks.md` 9) | Some bytes in the volume record; the feature is 2,000 lines | Only the room |
| 8 | The bound of the clock's error as a field and not in the note (`docs/filesystem-format.md` 5.3) | 16 bytes a version, 80 lines | Could go in |
| 9 | The magic words say Pearl (`docs/filesystem.md`, "Name") | Nothing, they change anyway | **I would** |
| 10 | Keys and encryption (`docs/filesystem.md` 9) | Large. The fields that pointers keep for it stay | Only the room |

I found no size too small: hashes of 32 bytes, addresses and file offsets of 64 bits, names of 255 bytes, 64 roots.

### 10.3 Questions

1. **One new format, with the running version's trees (decisions 1 and 2)?** I recommend yes.
2. **Which lines of 10.2 go in at the same time?** I recommend 5 and 9, and room for 1, 7 and 10. Each more makes S1 longer.
3. **Is one drive enough for now (decision 3)?** I recommend yes.
4. **Shall separating refuse when room is missing, and never give up older versions by itself (decision 4)?** I recommend yes.
5. **Shall S0 be built now, whatever you decide on the rest?** I recommend yes. Until then no second Nacre partition should
   be made on the laptop.

## 11. What is not verified

- Nothing was run. That a root counts when it is on all parts, that the delay of freed blocks holds, and that the move is
  safe at every write is argued here, not proved. S2 and S3 must show it.
- All times are calculated from one measurement of one drive, where reading was not measured by itself. The waits that
  programs see have to be measured in S6, real-time programs among them.
- How large the moved table gets on an old, scattered volume, and what that costs later reads, is not known.
- Freeing a moved block changes more of the pool tree than freeing another. Whether the reserve of a full volume still
  always allows a removal has to be worked out in the format document.
- Whether the service has enough free capability slots for four sessions and ranges was not counted.
- Moving the laptop's files by a FAT32 stick: today's `full-save` takes at most 16 files in one copy, each at most 4 MiB, and no
  folders (`docs/design-stick-write.md`, `docs/terminal.md`) *(read)*. Whether that is enough for what is there was not looked at.
- How Windows places the space when `C:` is shrunk was not looked at on the laptop.
- No volume much larger than 20 GiB has been measured.
