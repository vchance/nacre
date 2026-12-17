# A hostile read of format proposal 14

2026-12-17. Read against `master` at `90dc443`, by a reader who did not write
`docs/filesystem-format.md`. Section 14 was a proposal at this read. This
read does not accept it. Version 1 is sections 1 to 13 of that file. The
owner's decision is `docs/review-2026-12-15.md` 12v.3 and 12v.4 only.

P-1 to P-8 are fixed in the commit that accepts section 14. The sentences
this read asked for are the ones now in that section.

Read for it: section 14; the version-1 rules it says it keeps (2.2, 5, 6,
6.1, 7, 8, 9, section 12 items 13 and 15 to 17, and 13);
`docs/filesystem.md` 12s; 12v.3 and 12v.4.

"Read" means it follows from the named section. Nothing below was run.

Findings are **P-1** to **P-8**. High means a version-1 reader can mount or
clobber the pool, a kept version loses its bytes, or a crash leaves a root
the rules tell a reader to follow that is neither the old pool nor the new
one. Medium means a rule cannot be implemented as written, or it breaks 12v
or 12s. Low means an ambiguity or a cost stated wrong.

## P-1. A second kept content of one file has no legal place to put its bytes (High)

*Evidence.* 12v.3: a kept version holds that file's data. Section 6 stores
each content in the commit that wrote it, so two kept commits can hold two
contents of one file.

Section 14.3: when a version's content sequence equals its changed-at, the
items are on that version, and no other version of the file has a `04` or a
`05` item. The 14.5 checker repeats it: the owner's items are the file's
only `04` or `05` items. A later change that does not change the bytes is
the only write the section describes, and that write stores no items.

Take a file that section 6 already allows. At snapshot 10 it has two
chunks. At snapshot 20 it rewrites the first chunk and keeps the second
pointer. Both snapshots are kept. The two contents are not equal, so each
would need its own items. The sentence above allows items on one version
of the file.

14.7 does not repair it. It does not rewrite chunk bytes. It stores each
kept chunk pointer on the one version that owns those bytes. The unchanged
chunk is one pointer and part of both contents. 14.3 stores each chunk
pointer once, and not on the dead list. The 14.5 partition stores a chunk
run by exactly one version of one file. Section 9 forbids copying a
pointer: the copy makes the block live again, and the dead-list rule then
frees it under the keeper that still names it. 14.3 says that ban still
holds for every pointer the root reaches. No sentence gives the second
content a new run of its own.

*Effect.* A pool that keeps two contents of one file cannot be converted
without losing one of them. An inline file rewritten in full is the same:
two `05` values, and only one version may have a `05`. A partial rewrite
is worse. If both versions store the unchanged pointer, section 9 frees
that run while a kept version still names it. If only one version stores
it, the other content is not what 12v.3 said to keep. The bytes are gone
from the root a reader follows. Free space does not save them. 14.7
refuses to copy the shared run, and the file may already fit.

*Fix.* In 14.3, the ban on a second `04` or `05` is per content sequence,
not per file. A file may have several content sequences, each with items
on exactly one version. A chunk run may be named by more than one version
of that one file, and by no other file, no snapshot, and no dead-list
item. Delete "stored once" and "exactly one version". Section 9's ban
stays for a pointer copied onto another file, into a snapshot, or onto a
run that is already dead or waiting. Free a run only when no remaining
version stores that address. 14.5 already says that, and the checker and
the partition must say it too. Conversion stores every held version's
pointers, shared runs included, and does not drop either content.

*Fixed.* A file may have several content sequences. Each sequence's items
sit on one version. A chunk run may be named by more than one version of
that one file, and by no other. A run is freed only when no remaining
version stores its address. Conversion stores every held content, a shared
run included.

## P-2. A converted snapshot node cannot have a birth sections 3, 4, 7, 9, and 13 all allow (Medium)

*Evidence.* 14.7 sets a new snapshot node's birth to the birth of the
version-1 node it replaces, so that section 9's intervals still name the
snapshots that reach it, and so a child is not born after its parent.
Section 9 uses the birth in the pointer, not a birth that lives only in
the node: a block whose pointer has birth `b` is reached by the commits in
`[b, death)`. Section 4 stores the same birth in the node as in the
pointer that names it. Section 13 refuses a node whose birth does not
match its pointer. Section 3 defines birth as the checkpoint that wrote
the block. Section 7 gives every pointer made in checkpoint `k` birth `k`.

Conversion is checkpoint `k`. Sequences do not change, so every kept
commit still has a sequence less than `k`. The new node is a new block,
written at `k`.

*Effect.* The three births cannot be one value.

- Pointer birth `k` and node birth of the old node: section 13 refuses the
  node. 14.7 then says the trees do not read, and a reader uses the
  version-1 root. The conversion does not stick. That is the kind reading.
  It does not lose the old bytes. It also means the text as written never
  produces a root a reader may follow.
- Both births `k`: section 9 sees no kept commit in `[k, death)`, because
  every kept sequence is less than `k`. The new snapshot node is freed in
  the same checkpoint that points a commit at it. After the reuse delay
  the blocks are written again. A folder listed as of an old snapshot is
  gone. That breaks 12s. The root a reader follows is not the old pool,
  and it is not a new pool whose snapshots still name the versions 14.5
  holds.
- Both births backdated: section 9 and section 13 can hold, and section 3
  and section 7 do not. The block was not written at that birth. The
  previous root still calls it free. 14.7 never says the pointer is
  backdated. It only sets the node's birth, which is the field section 9
  does not consult.

*Fix.* In 14.7, a snapshot node copied from version 1 carries the replaced
node's birth in the pointer and in the node. Say that section 3 and
section 7's "birth `k`" do not apply to that copy, and that a reader
accepts it. Section 9 then uses the birth the intervals were copied from.
Every node that is not that copy, including the whole object tree, still
has birth `k`. Do not "fix" this by giving the copied nodes birth `k`
without changing section 9. At birth `k` the rule frees them.

*Fixed.* A snapshot node copied from version 1 carries the replaced node's
birth in the pointer and in the node. Section 3 and section 7's birth `k`
do not apply to that copy. Every other node, including the object tree, has
birth `k`.

## P-3. A past attribute whose name is legal in section 6 does not fit in a key (Medium)

*Evidence.* Section 4: a key is at most 264 bytes. Section 6: an attribute
name is 1 to 255 bytes, and the current key is the object id (8), the byte
`02`, and the name. That is at most 264. 14.3 stores a past attribute as
the id, the byte `06`, the sequence (8), the byte `02`, and the name. That
is 18 bytes plus the name. A 255-byte name is 273 bytes. A name of 247
bytes or more, which section 6 allows, does not fit. The current key is
unchanged and still fits. The past key does not. Section 13 refuses a node
whose item bounds are wrong, and a key past the maximum is such a node.

*Effect.* Conversion cannot store that attribute on a held past version
without writing a node section 4 refuses. Dropping the attribute loses
what 14.5 says the version keeps. A version-2 reader that enforces section
4 refuses the object tree, and 14.7 then falls back to the version-1 root.
The same key is what a later checkpoint writes when a current attribute
becomes a past one.

*Fix.* Say in section 14 that a version-2 object-tree key may be 273 bytes,
and that section 4's 264 does not refuse those keys. Do not raise the
version-1 maximum. The leaf can hold the item: the node is 16384 bytes,
and the value is at most 4096.

*Fixed.* A version-2 object-tree key may be 273 bytes. Section 4's 264 does
not refuse those keys. The version-1 maximum is not raised.

## P-4. Conversion removes a file's attributes and never writes them anywhere else (Medium)

*Evidence.* 14.7 builds the object tree from the kept commits, then says
what is carried: chunk pointers, and inline bytes into the owner's `05`
item. The old node is not kept. The snapshot step keeps directory entries
and says file attributes do not stay. A stub replaces the object record.
The stub is the 64-byte record (section 6). Attributes are `02` items, not
fields of that record. 14.2: a snapshot holds no file attribute. 14.3 and
14.5: a held version has attribute keys, and `NEVER_PURGE` pins those
attributes. Directory attributes stay, because directory keys are section
6's and the snapshot step does not drop them.

*Effect.* The only copy of a file attribute is in the version-1 leaf.
That leaf goes to table 6. Nothing in the conversion bullets writes the
attribute under the current `02` key or under `06`. After the delay the
leaf is reused. A kept version no longer has its attributes. 14.5's
checker, which wants them, does not match the procedure that builds the
pool.

*Fix.* In the conversion bullets, copy each held version's attributes to
that version's `02` keys, current or under `06`, in the same checkpoint
that drops them from the snapshot. The old node is retired only after that
copy is in the object tree.

*Fixed.* Conversion copies each held version's attributes to its `02` keys
before the node they came from is retired.

## P-5. `NO_HISTORY` on an existing file contradicts 14.5, the 14.5 checker, and 6.1 (Medium)

*Evidence.* 12v.4: the mark can be set on a file that already exists.
14.6 does that in one checkpoint, including a past version whose record
has `NEVER_PURGE`. 14.5 says the opposite in the same proposal: nothing
here deletes a never-purge version, and purge is where an administrator
gives one up. Section 6.1 says the same for version 1. Section 11 checks
it: a drop of a commit that alone holds such a version answers
`NEVER_PURGE`.

6.1: only the current content is gone. An older commit keeps the record,
the attributes, and the names, and shows the size. 14.6 cites 6.1 ("only
the current content exists, as in 6.1") and then says the attributes of
the dropped version answer `NO_HISTORY` because they were dropped with it.
14.2 gives them no place in the snapshot. 14.5 gives a `NO_HISTORY` file
no past version, so conversion of a file born with the mark does not keep
them either. Names stay (`03` items). Size stays (the stub). Attributes
do not.

The checker: table `0A` has an item exactly when a past version is named
by a kept snapshot. 14.4: the stub is what names the version. 14.6 does
not rewrite stubs, and it removes every `0A` item and every past version.
A kept snapshot still has the stub.

The free and follow sentences do not, by themselves, leave a reader on a
freed chunk. A snapshot holds no chunk pointer (14.2). 14.6 puts on table
6 only an address the new version does not store. An older name is told
`NO_HISTORY` when the current record has the mark or `08` is set, and it
follows no content pointer. That part can be implemented. The three
contradictions above cannot.

*Effect.* A file that already has a never-purge past version is a case
12v.4 requires. 14.5 refuses it. Following 14.6 instead deletes a version
14.5 and section 11 say is never deleted, and does not free the blocks if
the writer obeys 14.5. A reader cannot show the attributes 6.1 keeps.
The checker cannot pass a pool 14.6 just wrote: the stub still names the
version, and the `0A` item is gone. Section 11 cannot pass either. Its
oracle still answers `NEVER_PURGE` for the drop 14.5 says does not.

*Fix.* In 14.5, nothing deletes a never-purge version except 14.6 setting
`NO_HISTORY` on that same file. That drop removes `04`, `05`, and `0A`
for the file. It keeps the past record and the attribute items, so an
older name still has the attributes, the size, and the name, and a read
of content is `NO_HISTORY`. Delete "as in 6.1" from the sentence that
drops attributes, or stop dropping them. In the checker, a `NO_HISTORY`
file has no `04`, no `05`, and no `0A` item. A stub that 14.6 did not
rewrite is not damage and does not require `0A`. Say section 11's
`NEVER_PURGE` answer is version 1 only.

*Fixed.* Nothing deletes a never-purge version except 14.6 setting
`NO_HISTORY` on that same file. That drop removes `04`, `05` and `0A` and
keeps the past record and the attributes. A content read of an older name
is `NO_HISTORY`. The checker requires no `04`, no `05` and no `0A` for that
file, and a stub 14.6 did not rewrite is not damage. Section 11's
`NEVER_PURGE` answer is version 1 only.

## P-6. The free-space rule does not name the blocks conversion allocates, or the reserve (Medium)

*Evidence.* 14.7: the old nodes cannot be reused until the delay, so the
new snapshot nodes and the object tree have to fit in space the previous
root already calls free. If they do not fit, the writer does not start.
14.9 says the same of "the metadata". Section 8: a reserve of
`max(64, data blocks / 64)` blocks is kept from transactions that add
data, so removal and retention can always run. The reserve is not a
separate table. It is part of the free runs. A node is 4 blocks. Free
blocks in shorter runs do not place one, and nothing in version 1 joins
free space. The free and waiting tables are settled by allocating more
pool-tree nodes until the allocation stops changing.

14.7's list is the snapshot nodes and the object tree. It does not count
new pool-tree nodes (rewritten commit records, table `0A`, the rebuilt
dead list, the free-table fixed point). It does not say the reserve is
held back. It does not say "fit" means a run of 4 blocks, rather than a
count.

A never-purge file's chunk history is not a second copy. 14.7 does not
rewrite chunk bytes, and the runs stay allocated. Inline bytes are
carried into new `05` items, and the old nodes wait out the delay, so
those bytes are a second copy.

*Effect.* If the only free blocks are the reserve, 14.7 spends them,
because the root calls them free. Section 8 then has no reserve. A later
removal has to write a node before any block returns from table 6. With
nothing left, that removal cannot be recorded, and history that 14.5
would drop stays because the drop itself does not fit. If conversion may
not spend the reserve, 14.7 never says so, and "does not fit" is not the
test the writer runs. A pool can also have enough free blocks and no
4-block run, or enough for the named trees and not enough for the
pool-tree fixed point. The bullets then do not say whether a root is
written. A root written from a partial placement is the half-converted
root 14.7 says a crash does not leave.

A never-purge chunk history larger than the free space does not, by these
sentences, stop conversion, and it is not dropped to make room. A
never-purge inline history larger than the free runs does stop it. The
pool stays version 1, and those bytes stay in the old nodes. 14.9's
"metadata" hides that split. P-1 is the case where the bytes are lost
even when the room is there.

*Fix.* Name the blocks that must fit: new snapshot nodes, the object tree
(inline bytes and attributes included), and the new pool-tree nodes,
including the section 8 fixed point, in runs of at least 4 blocks. The
reserve stays free. If what remains is not enough, the writer does not
start and writes no root. Say that a chunk history is not copied, and
that an inline history is. Neither is deleted when conversion refuses.

*Fixed.* What must fit, in runs of at least 4 blocks, is the new snapshot
nodes, the object tree and the new pool-tree nodes, including the section 8
fixed point. The reserve stays free. Otherwise the writer does not start
and writes no root. A chunk history is not copied. An inline history is.
Neither is deleted when conversion refuses.

## P-7. `INLINE` is a flag of the asked version, and the bytes are not (Low)

*Evidence.* 14.3: a change that does not change the bytes writes a new
version with no inline item and no chunk pointer. The content sequence
names the owner. Flags are read from the version that was asked for.
Bytes are read from the owner. Section 6: `INLINE` set means a `05` item
and no chunks; `INLINE` clear means no `05`. The checker says size and
chunk shift agree. It does not say `INLINE` agrees.

*Effect.* An attribute change on an inline file writes a version with no
`05` and, if the flag is cleared because the items are not on that
version, a section 6 reader treats the file as chunked and reads a hole
as zeros. The bytes sit on the owner. If the flag is copied and left set,
the asked version has `INLINE` and no `05`, which is not a file section 6
describes. The proposal does not say which record is written.

*Fix.* Copy the owner's `INLINE` flag onto every version that shares its
content sequence. A reader chooses chunks or inline from the owner's
items only. The flags taken from the asked version are the two marks.

*Fixed.* The `INLINE` flag is the content owner's and is copied onto every
version that shares that content sequence. A reader chooses chunks or
inline from the owner's items. The two marks are read from the asked
version. The checker requires the version and its owner to agree on
`INLINE`.

## P-8. Section 11 still rejects the drop 14.5 requires (Low)

*Evidence.* Section 11: a commit that alone holds a never-purge version is
never dropped, and `drop` of it answers `NEVER_PURGE`. 14.5: that answer
is the version-1 answer, and `drop` of the snapshot does not answer
`NEVER_PURGE`. The marked version stays. Other files' blocks that nothing
else holds are freed. The proposal says section 11 is unchanged because
version 1 is unchanged. It does not say what a version-2 store is checked
against.

*Effect.* The only drop oracle in the format document fails a store that
does what 14.5 says. A store that passes the oracle does not do 12v.3.

*Fix.* Say section 11's `NEVER_PURGE` line is version 1 only. State the
version-2 check: the drop succeeds, that file's own blocks stay, and
blocks no remaining version holds are freed.

*Fixed.* Section 11's `NEVER_PURGE` line is version 1 only. The version-2
check is that the drop succeeds, that file's own blocks stay, and blocks no
remaining version holds are freed.

## Checked, and not a finding

- A version-1 reader does not mount or write a version-2 pool because the
  label stayed at 1. Section 13 refuses a root whose format version is not
  1. Section 7 ends the search on an unknown version and does not open an
  older root. The version field is at offset 8, so it is seen before the
  pointer at offset 208. A torn new root is not a candidate. The previous
  root is then the newest candidate, and conversion had not happened.
- A crash of one checkpoint does not leave a followed root half converted,
  or with `08` set while old content pointers are still followed. 14.7
  writes the new blocks, flushes, then writes the root, which is section
  7. A root that loads has that whole checkpoint. P-2 is the case where
  the new root must not load. It is not a half root the rules say to
  follow.
- Conversion does not allocate a block the previous root still names. New
  blocks come from what that root calls free, and the old volume nodes go
  to table 6 for the delay. P-2 is a later reuse of a block the new root
  still names.
- Pins store a sequence. Section 5, table `03`, value is a sequence of 8
  bytes, not a commit id. 14.7 leaves sequences unchanged and does not
  rewrite pins. Parent ids are inside the hashed record, so they change,
  and 14.7 recomputes them from the new records. That chain works
  oldest-first. The proposal says the old ids do not survive. It does not
  say an old id still names the commit.
- A snapshot lists the folder 12s describes. Listing reads `03` items and
  no others. Conversion keeps directory entries. A rename is a later
  snapshot; the old `03` items stay. Versions stay under the object id.
  Nothing in that rule adds a file the folder did not hold, or drops one
  it did. P-2 is the way those nodes can still be freed.
- A content sequence cannot cycle. It is at most that record's changed-at,
  so a link cannot point at a newer version and return.
- A chunk is not both on the dead list and in the object tree. Conversion
  does not enter a chunk address in the dead list, and 14.5 says a chunk
  there is damage. P-1 is a copied pointer freed under a live version, not
  a second list entry.
- Table `0A`'s drop bounds match section 9. `p < birth ≤ r` and
  `r < death ≤ n` are section 9's `p < b ≤ r` and `r < k ≤ n`. A version
  is visible on `[changed-at, death)`. Section 12 item 13 does not reuse
  an object id, so the file is in every snapshot in that interval. The
  bounds do not drop a version a kept snapshot still names, and they do
  not keep one the interval says is gone. P-5 is the `NO_HISTORY` checker
  line, not these bounds.
- Setting the mark does not, under 14.2 and 14.6's free sentence, leave an
  older name following a freed chunk, and it does free an address the new
  version does not store. The break is P-5, not that sentence.

## What had to change before this could be accepted

P-1 had to be fixed first, so two kept contents of one file can both be
stored, including a chunk run they share. P-2 had to name one birth for a
copied snapshot pointer and the node. P-3 had to admit the past attribute
key. P-4 had to copy attributes into the object tree before the old node is
retired. P-5 had to make 14.5, 14.6 and the checker the same rule. P-6 had
to count every block the checkpoint allocates, leave the reserve, and
refuse to start when the runs are short, without writing a root. P-7 and
P-8 went in the same pass. Those sentences are in the commit that accepts
section 14. This read did not itself accept the proposal.
