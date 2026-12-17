# A hostile read of the file system notes, before stage F3

2026-12-16. Asked for by the owner (`docs/review-2026-12-15.md` 12o.3): a
read of `docs/filesystem.md` (the "note") and `docs/filesystem-format.md`
(the "format note") by someone looking for what is wrong, before the file
service is built on a RAM block device.

Read for it: both notes whole; the crate `fs` (the pool, transactions and
checkpoint in `fs.rs`, the operations and handles in `ops.rs`, history, the
store, the tests); `docs/ipc.md` 4.4 to 4.16 and its build plan;
`docs/limits.md` 1, 5 and 8; `abi/src/lib.rs` at ABI 3.5; the headings and
the as-built parts of `docs/iommu.md`, `docs/devices.md` and
`docs/queue.md`. Not read: the kernel's own code, `docs/realtime.md`,
`docs/faults.md`, the mapping design of 12.4 beyond what F3 touches.

Findings are numbered **F-1** to **F-31** with a hyphen, because F1 to F6
without one are the note's stages. Each has a severity:

- **Blocker**: stage F3 cannot be built as the note describes it until
  this is settled.
- **High**: data, secrecy or the service's life is at risk once more than
  one program uses the service.
- **Medium**: a rule that cannot be implemented as written, or a promise
  the code does not keep, with a bounded effect.
- **Low**: an error of record, or a gap with a small effect.

"Shown" means a throwaway test against the crate showed it on this day;
"read" means it follows from the code or the note named. The tests were not
kept: each finding names the fix that should bring its own test.

Count: 3 blockers, 10 high, 13 medium, 5 low.

## 1. The kernel as built, against what F3 assumes

The note checked itself against the kernel's *notes* at ABI 3.3 and says so.
Three of the things it relies on for F3 are designed in those notes and not
built.

### F-1. A program that goes away takes the file service with it (Blocker)

*Evidence.* The note, section 2 and 12.3: the client pays for a session's
rings and pools, and "a client dying removes its session's memory under the
service, which the ring library's guarded copies already handle
(`docs/ipc.md` 4.15)". `docs/ipc.md` 4.15: destroying a budget unmaps the
session memory from the service, and "a service thread that touches the
memory before it sees the notice faults inside its `RECOVER` range and gets
an error, not death". That is step 9 of its plan, and the status line of
that note says steps 9 to 11 are not built. ABI 3.5 has no `RECOVER` call
and `MAP` takes no notice. The `ring` crate has no guarded copy.

*Effect.* As built, a client that exits, or is ended, while the service is
reading its ring ends the file service by a memory fault. Every other
session dies with it and every commit not yet in a checkpoint is lost. No
malice is needed, only an exit at the wrong moment.

*Fix.* One of: (a) in F3 the file service allocates each session's memory
from its **own** budget and derives the client a capability, for a small
fixed number of sessions of a fixed size; the memory then cannot vanish
under it, and "the client pays" returns when step 9 exists; or (b) build
step 9 of `docs/ipc.md` before F3. Recommended: (a) for F3, (b) before F4.
The sentence in 12.3 was corrected in the note with this review.

*Since (2026-12-16).* The kernel's half of (b) is built: ABI 3.6 has the
unmap notice on `MAP` and the `RECOVER` call, and `user::guarded` the copy
routines. The `ring` crate does not use them yet (`docs/ipc.md`, decision
52), so the finding stands for a service inside the ring library, and (a)
is still what F3 should do (owner, `docs/review-2026-12-15.md` 12u.2;
what the file service must do meanwhile is listed in
`docs/review-recover-3-6.md`, "Deviation 6").

### F-2. Thirty-one capability slots a domain, sixteen domains (Blocker)

*Evidence.* `abi::SLOTS` is 32, one of them the budget. `docs/limits.md`
1.2 and 8: capability spaces and an unlimited number of domains are stage
L6, which waits for locking stage 5; "domains stay at 16 until then"; and
locking is paused (the note's own 12.4.12, item 1). The note never mentions
either number.

*Effect.* Everything the service holds as a capability comes out of 31
slots: its endpoint, its notification, a reply object, the device, and for
each session its memory and the client's doorbell. That is about ten
sessions if a session is one memory object, fewer if rings and pools are
separate objects as `docs/ipc.md` 4.8 has them. A cache "built from memory
objects in chunk units" (12.4.13, section 13) cannot have a capability a
chunk. A client can hold only a handful of mapped objects. A kernel
capability kept for each exported grant, so that it can be revoked (11.2),
costs a slot each.

*Fix.* Design F3 for the slots there are: one memory object a session
(header, both rings and the pool at fixed offsets); a stated most number of
sessions; no kernel capability kept per export (F-7); no capability per
cached chunk (F-5). Say in the note that F3 is a demonstration of a few
clients until L6.

### F-3. One thread cannot wait for calls and for doorbells (Blocker)

*Evidence.* The note, 12.1: control is `CALL` on an endpoint, everything
else is rings with a doorbell, which is a notification. D18: F1 to F3 are
one thread. The note sees the problem only for page faults (12.4.4:
"without `BIND` the service needs a second thread only to receive faults").
`BIND` is stage QB of `docs/queue.md` 23, not built, and its lock protocol
is not written (12j.6). A `SEND` with deadline 0 is no substitute for a
doorbell: it is delivered only to a receiver already waiting
(`docs/ipc.md` 4.4), so it can be lost.

*Effect.* A one-thread service blocked in `WAIT` never answers "open a
session"; blocked in `RECEIVE` it never sees a doorbell.

*Fix.* One of: (a) a second thread that does nothing but `RECEIVE` on the
endpoint, put the message and its capabilities in a mailbox, `SIGNAL` the
main thread's notification and wait to be told the answer was sent. The
core stays on one thread, which is what D18 is for. (b) Build `BIND` first.
(c) Poll the endpoint with a short deadline. Recommended: (a).

### F-4. Per-session state cannot live in memory the client pays for (High)

*Evidence.* The note, 12.3 and the table of section 13: the handle table,
open transactions and pending completions are "charged to the budget the
client moved at open". Memory from that budget goes when the client's
budget is destroyed (`docs/ipc.md` 4.15). A guarded copy can protect a read
of a ring. It cannot protect a `BTreeMap` of handles or a transaction's
changes: every access to them would have to be a guarded one.

*Effect.* As written the rule cannot be implemented in Rust without the
service's own data vanishing under it.

*Fix.* The service's per-session state lives in the service's own memory.
"Charged" becomes a count: each session has limits fixed at open (handles,
open transactions, bytes and items in a transaction, pending completions)
and the service's budget is sized for the most sessions times those limits.
Only rings and pools are ever the client's.

### F-5. `MAP` of a fixed version in F3, and the cache's "shape", cannot be built as described (High)

*Evidence.* The note, 12.4.13 and section 24: in F3 the cache is built
"from memory objects, chunk units, clean chunks named by pointer", and
`MAP … VERSION, EAGER` hands the client "a read-only memory object". As the
kernel is: `MAP` and `MAP_INTO` map a whole object and `DERIVE` narrows
rights, not a range, so a capability to a cache object shows all of it; an
object a chunk is ruled out by F-2; an object a file version means the
client holds the service's pages for as long as it likes, which 12.4.11
does not pay for or bound until FM3 (`LOCK`). And the shape the pager needs
is not known: 12.4.4 gives a region at most **two** source objects, which
means one large cache object mapped by page ranges, not an object a file.
The note asks F3 to build the cache for a design (`docs/pager.md`) that its
own order writes *after* F3.

*Effect.* Whatever F3 builds here is either unsafe (shared pages nobody
bounds), or a private copy that is no different from `READ`, or thrown away
at FM1.

*Fix.* Take `MAP` out of F3. A program is loaded as now: the loader reads
the file into a memory object it owns and maps that (`user/src/spawn.rs`).
F3's cache is private memory of the service, bounded, keyed by the whole
pointer (address, hash and birth; an address alone is used again). The
cache is reshaped once, at FM1, against the pager note. Owner's question 2.

### F-6. The file service's end ends its block service, and a real disk is then gone until reboot (Medium, stage F4)

*Evidence.* The note, 4.2: the I/O pool is allocated from the file
service's budget and mapped by the block service. 17.4: a file service
that fails is restarted and "opens the pool as after a crash". By F-1 the
block service faults when that memory goes; by `docs/iommu.md` 12.2 a
function is handed out once a boot.

*Effect.* As built, a crash of the file service is the loss of the disk
until reboot, not a restart.

*Fix.* For F4: the I/O pool is paid for by a budget that outlives both
services (the storage manager's), as 4.2 already has for trusted-DMA
devices. Not needed for F3: the RAM device is a memory object the root
task keeps and hands to each new instance.

### F-7. Export and attach are not specified (Medium)

*Evidence.* The note, 11.2: `export` gives "an endpoint of the file service
badged for that grant"; "the receiver calls it to attach the grant to its
own session". Not said: how the service knows which session the caller
means (the badge names the grant, not the caller); what stops a badge
being used again for another grant while an old capability is still in
transit; how the capability reaches the exporter, since capabilities do not
travel in rings (`docs/ipc.md` 4.10); how "the kernel's own `REVOKE` on the
exported capability" is possible without the service keeping a parent
capability in a slot for every export (F-2).

*Fix.* Section 6.3 proposes: grant numbers are 64 bits and never used
again; the service checks its own grant table at every attach, so no kernel
revocation is needed; attach is a call that names a session and gives back
a number only that session can redeem on its ring.

### F-8. Small things the kernel's side leaves open (Low)

- **Identifiers when the generator is not seeded.** The pool identifier and
  the boot identifier are "random" (format note 2.1, 2.2; note section 14).
  `ENTROPY_READ` answers `NOT_READY` until seeded. Neither is a secret. Say
  that both may be drawn with `ALLOW_WEAK`, so that a clear pool can be
  made and opened on a machine with no seed; keys and nonces may not (9.1
  stands).
- **The service's CPU.** Reservations are built since the note was checked
  (ABI 3.4, 3.5). A checkpoint is one long computation in one thread. Say
  which scheduling class the file service runs in for F3; under a budget
  and period it is stopped mid-checkpoint with every session waiting.
- **The note was checked at ABI 3.3.** Its opening says so; `master` is at
  3.5. Nothing found wrong from that, beyond F-1 to F-3, which were true at
  3.3 too.

## 2. Access control

### F-9. `rename` adds rights (High; shown)

*Evidence.* `fs/src/ops.rs`, `rename`: needs `REMOVE` on the source
directory and `CREATE` on the target, and nothing else. A handle got by
`lookup` carries the rights of the directory it was looked up through. So
moving a name from a directory held with few rights into one held with
more gives the holder the second directory's rights over the object. Shown:
a holder of directory `a` with `REMOVE` alone (it cannot look up or read
anything there) and of directory `b` with `CREATE`, `LOOKUP` and `READ`
renames `a/secret` to `b/mine` and reads it. With a directory it gains a
whole subtree. If the file has another name elsewhere, that name's readers
now share it with someone who can write it.

The format note, 12.9, closes exactly this for `link` ("a name is a way to
reach the file with the directory's rights, and must not add any") and
leaves it open for `rename`.

*Fix.* `rename` across two directory handles needs the source handle's
rights to include the target handle's, as `link` does; within one handle it
needs nothing more. Fix in the core before the service offers `RENAME`.
Small.

### F-10. A handle reaches the past of its object, wherever the object then was (High; shown)

*Evidence.* `ops.rs`, `open_at`, and `history.rs`, `versions`: both go by
object identifier. Shown: a file is written under `private`, its content
replaced, and it is moved to `shared`. A holder of `shared` with `READ`,
`LOOKUP` and `HISTORY` looks the file up and opens it as of the first
commit: it reads the private draft. Opening `shared` itself as of that
commit rightly shows no such file.

*Effect.* `HISTORY` on a directory is `HISTORY` on everything that will
ever be moved into it, back to its creation. The note's rule (section 1, item 5: "a
directory handle reaches what is below it and nothing else") is true of
the present and false of the past.

*Fix.* A grant's reach in a commit is what was below the grant's own
directory *in that commit*. `OPEN_AT` and `VERSIONS` on a child check, in
the old commit, that the object is below the grant's root there, and
answer `NOT_FOUND` otherwise. For a directory that is a walk up its parent
identifiers (format note 12.7). For a file there is nothing to walk: see
F-11.

### F-11. `DIFF` and `WATCH` under a directory cannot be built as described, and the `diff` that exists shows the whole volume (High)

*Evidence.* The note, 6.2: "`diff (commit A, commit B, under this
directory)`… subtrees whose pointers are equal are skipped, so the cost
follows the size of the difference", and `WATCH` is built on it. The tree
is keyed by object identifier (5.2), so the subtrees skipped are ranges of
identifiers, not directories. `history.rs`, `diff`, compares two whole
commits and answers identifiers and entry names for every object that
changed (format note 12.11 lists the missing scope as "not in F1", as if
it were only unbuilt). To say whether a changed *file* is under a
directory there is nothing on disk: a file record has no parent (a
directory's has), and a file may have several names.

*Effect.* Offered as it is, `DIFF` tells any holder of `HISTORY` the names
and activity of the whole volume. Scoped by walking the directory in both
commits, it costs the size of the subtree, not of the difference, and
`WATCH` with it.

*Fix.* A format change, cheap now and dear later: a back-reference for
files. Either an item `(file id, kind LINK, parent id, name)` for each
name, or the parent identifier in the record for a file with one name and
a flag for more. Then "is this object below that directory, in this
commit" is a walk upward, and both F-10 and scoped `DIFF` are a cost of
the difference times the depth. Leave `DIFF` and `WATCH` out of F3 until
it is decided. Owner's question 5.

### F-12. `ADMIN` and `HISTORY` act on the volume; grants are on subtrees (Medium)

*Evidence.* The note, 11.1: `ADMIN` allows "retention, pins, quota,
`purge`, lock, salvage reads", on any handle that has it. `history.rs`:
`pin`, `unpin`, `drop_commit`, `set_retention`, `apply_retention`,
`commits`, `usage` take no handle and act on the volume. `commits` shows
every commit's note, whoever wrote it.

*Effect.* A grant of `ADMIN` on one directory, if the service passes these
through, is the power to drop every program's history.

*Fix.* Volume-wide operations are accepted only on a grant whose root is
the volume's root directory. A subtree grant with `ADMIN` may `purge`
below itself (F2) and nothing more. Say which in 11.1. The service, not
the core, enforces it; the protocol decoder's tests cover it.

### F-13. Rights are inherited whole, so common grants cannot be expressed (Medium)

*Evidence.* `ops.rs`, `create`: the new object's handle has the
directory handle's rights. A holder of `CREATE` without `WRITE` can make a
file and not write it; given `WRITE`, it can change every file there. So
"may add files, may not change the others" (an upload folder, a spool)
does not exist, though 11.1 lists `CREATE` and `WRITE` as separate rights
as if it did. Also: `EXECUTE` is named in 11.1's `MAP` row and is no right
bit in the table or the code; the grant limits of 11.1 (a deadline, a cap
on bytes written) are nowhere yet, and the byte cap is the only bound on
filling the pool until quotas (F2).

*Fix.* Decide and write down: the handle returned by `CREATE` carries
`READ`, `WRITE` and `APPEND` for the session that made it, whatever the
directory handle has (it dies with the session; a later lookup gets the
directory's rights). Give `EXECUTE` a bit or drop the word. Build the byte
cap in F3, since F3 comes before quotas.

### F-14. A removed object with a handle still open (Medium; shown)

*Evidence.* The note, section 7: "the object goes when no entry and no
open handle is left". `ops.rs`, `remove`: the object's items go with its
last name; a handle held meanwhile answers `NOT_FOUND` (shown).

*Effect.* The note promises what POSIX programs expect; the core does what
is simple. Keeping the object alive needs a list of nameless objects on
disk, and a rule for a crash while one exists.

*Fix.* Decide. Recommended: the core stays as it is and the handle answers
`GONE`; the old content is in history for those who may read it; the POSIX
layer (section 16) emulates open-and-removed files by renaming into a
directory of its own. Correct section 7. Owner's question 6.

### F-15. A handle or a mapping fixed at a commit does not keep the commit (Medium)

*Evidence.* The note, 11.1: a handle "as of commit C is immutable and can
be shared freely". `fs.rs`, `commit_record`: a dropped commit answers
`NOT_FOUND`, and retention or the reclaim of F-16 may drop it between two
reads of one file. With a cache keyed by pointer the service could go on
serving cached pieces of a dropped commit and fail on the rest, and a read
of a block used again fails its hash and looks like damage.

*Fix.* Decide one: (a) open fixed-commit grants hold their commit in
memory (retention and reclaim skip it), bounded by a count per session;
(b) they answer `GONE` when the commit goes. Recommended: (a) with a small
bound, and `GONE` past it or when space is needed and nothing else can be
dropped. Either way a dropped commit must never be reported as `CORRUPT`.

## 3. History and its promises

### F-16. Any program that can write can destroy history (High)

*Evidence.* The note, 11.2 and section 18: a program gone bad with full
`WRITE` "cannot touch history" without `ADMIN`. Against that: 6.3 and
`fs.rs`, `reclaim`: when a transaction does not fit, the **oldest**
unpinned commits are dropped until it does. So a writer that fills the pool
erases the versions from before it started, oldest first, which are the
ones wanted after ransomware. Second: `Durability::Durable` makes a
checkpoint, and every checkpoint that changed the volume is a kept commit.
The "at most one every 5 seconds" of 6.3 is not enforced anywhere, so a
client asking for durable commits makes thousands of commits a second
(measured in 24.1: 1,200 to 3,000). Each is two ring writes, a turn of the
64 slots every few tens of milliseconds (so the "last several roots" a
lying device is forgiven are milliseconds old), and a commit record the
checker walks in full. Third: F3 comes before quotas (F2), so nothing but
the pool's size bounds a writer.

*Fix.* (1) A floor: commits younger than a set age, or the newest N, are
not dropped to make room unless an `ADMIN` grant says so; the write gets
`NO_SPACE`. (2) The service groups durable commits: at most one checkpoint
in a set interval, the waiting commits answered together. (3) The grant's
byte cap of 11.1 in F3. Correct 11.2 and 18 to what is then true. Owner's
question 3.

### F-17. A wrong clock erases history (High)

*Evidence.* Format note 5.1 and `history.rs`, `retention_drops`: a commit
is dropped when `now - wall` is past the last tier. `now` is the wall
clock, which the note's own section 14 calls absent, wrong by a day, and
stepped by whoever holds `TIME_SET`. One retention pass with the clock a
year ahead (a bad battery clock, a mistaken time service) drops every
commit that is not the head or pinned. It cannot be undone. The note's
rule "ordering never uses the wall clock" (D17) is kept; nobody asked the
same of deletion. Where there is no clock, commits carry no wall time and
are never dropped by age, only by F-16.

*Fix.* Age for retention is counted on a clock that cannot jump: the time
the pool has been open for writing, summed over boots from the monotonic
clock and kept in the root record (a reserved field will do). It
undercounts while the machine is off, so history is kept longer, which is
the safe direction. The wall clock is used only to label. Owner's
question 4.

### F-18. A sequence number does not name a commit (High; shown)

*Evidence.* `fs.rs`, `commit`: an `Atomic` commit answers the sequence
number it "will be in". If the pool is reopened before the checkpoint (a
crash, a failed write, a rollback), the next checkpoint takes that number
again with other content. Shown: an atomic commit acknowledged as 5 is
lost and the next commit is 5. The note's `SYNC` ("wait until a given
commit is durable", 12.2) would then report a lost transaction durable.
The same holds for anything kept outside the pool that names a commit by
number: a manifest, a script, `@5` in the host tool, and after
`rollback --allow-rollback` every number above the root gone back to.

*Fix.* A commit's name outside one opening of the pool is its **id** (the
hash, format note 5.2), or the number together with the first bytes of the
id. Inside the service every answer that carries a sequence number carries
the service's *generation* too (a count of openings of the pool by this
instance, with the boot identifier), and `SYNC` of an older generation
answers `LOST`. `commit` and `checkpoint` in the core should return the
commit id.

## 4. Transactions, when the caller is not trusted

### F-19. A transaction's memory is unbounded (High)

*Evidence.* The note, 10.3: "Bulk data does not wait for commit. Chunks of
a large write go to disk as they arrive… A transaction's size is bounded
by its metadata." `fs.rs`: a transaction keeps every chunk it wrote, whole,
in memory (`Over::Data`) until it commits; committed chunks wait in memory
up to 64 MiB (`DIRTY_BYTES`); `ops.rs`, `erase` and `truncate`, put one
entry in the transaction for **every chunk** of the file, so removing a
1 TiB file is some eight million entries and as many deletions and
dead-list insertions inside one `commit` call. The conflict log keeps up
to 65,536 keys of up to 264 bytes. The note's target for the service
without caches is 4 MiB (section 21), and 12.3 promises a client cannot
make the service use memory it did not pay for.

*Fix.* Before F3: the core counts a transaction's bytes and items and
refuses past a limit the caller sets (`FULL`). A range deletion as one
entry of a transaction, applied in steps, so that removal of a large file
is neither refused nor a stall; or, more simply for F3, removal and
truncation of a file over a size are done by the service in several
transactions and are documented as not atomic. Writing chunks ahead of the
commit (what 10.3 describes) is later work; until then correct 10.3.

### F-20. One error on a write path fails the pool for everyone, and "reopen" is not defined (High)

*Evidence.* `fs.rs`, `mutate`: any error while a commit or a checkpoint
is applied sets `failed`, and every later call answers `Failed`. That
includes `Corrupt` or `Mismatch` from one damaged tree node on the path of
one client's write, not only a device that failed a write. The note, 8:
a failed read is `CORRUPT` for that object. 10.4: "a failed write is
retried elsewhere" (it is not; and after a reopen the allocator starts at
the front again, `store.rs` `alloc`, so the same bad block is the first
one tried); "every handle answers `FAILED` until it is reopened", without
saying who reopens, or what becomes of sessions, handles, open
transactions and commits acknowledged `ATOMIC`.

*Effect.* In a service: one bad sector in a directory that some client can
write is a way to stop the pool for all clients, again after every
restart.

*Fix.* (1) The service's rule for `FAILED`, section 6.6: reopen in place
once, new generation, open transactions aborted, handles kept; read-only
if it fails again. (2) In the core, a transaction whose application fails
on *reading* damage should leave the head as it was (apply to a copy of
the root, which copy-on-write makes cheap) and fail alone. (3) A list of
blocks that failed a write, kept at least in memory and for real devices
on disk, before F4. Record in the format note's section 12 that 10.4's
retry is not built.

### F-21. What conflicts is not what the note says (Medium; shown)

*Evidence.* The note, 10.3, 11.2 and section 15: appends commute; "many
writers to one file: different chunks do not conflict". Format note 12.8:
any two transactions that write one file conflict. Shown: of two appenders,
the second gets `CONFLICT`. So the append-only log with several writers
(11.2) retries on every collision. Also `fs.rs`, `conflicts`: a
transaction that began before the conflict log's floor always conflicts,
and any client can move the floor by committing 65,536 keys, so one client
can make every long transaction of the others fail, for ever.

*Fix.* A single operation outside a transaction never conflicts in a
one-thread service (it begins and commits within one request): say so, and
make `APPEND` outside a transaction the way to write a shared log.
Appends inside transactions: either keep the conflict and say so in 10.3,
11.2 and 15 (the note was corrected at 10.3 with this review; 15 was
not), or give the record's size a merge rule. The floor: per session, not
global, or bounded by time.

### F-22. The core is called, it is not a state machine (Medium)

*Evidence.* The note, section 1 (item 9) and section 22: the core "is handed completed
block reads and writes and emits new ones". Format note 12.10: in F1 the
device is a synchronous trait. `checkpoint`, `reclaim` (which makes
several checkpoints), `tree.nodes` (a count of every node, in `commit`
when space is short), a `read` of up to 16 MiB and `check` (9 to 140
seconds, 24.1) each run to the end inside one call.

*Effect.* In a one-thread service every session waits for the longest of
them. On a RAM device that is milliseconds for all but `check` and
`reclaim`; behind a real block service (F4) each device request is a
round trip the core blocks on.

*Fix.* For F3: accept it, say so, keep `check` and `scrub` out of the
service's thread, cap a `READ` at the pool buffer's size. Before F4:
decide whether the core becomes the state machine the note describes or
the service runs it on a thread that may block; that choice changes D18.

### F-23. F3 has one volume (Medium)

*Evidence.* Format note 5: "version 1 has exactly one volume". The note
puts build output, caches and databases in volumes "whose policy keeps no
history" (5.3, 6.3) and gives each volume a quota. With F3 before F2 every
client shares one history, one retention policy and one conflict log, and
the default policy keeps every commit for an hour.

*Fix.* The retention policy is chosen when the pool is made, from the
manifest. For F3's RAM pool use a short one that still exercises history
(for example every commit for a minute, one a minute for an hour). State
that per-volume policy waits for F2.

## 5. Crash consistency and the format

### F-24. The rule of 12o.1 does not cover root records that are destroyed (Medium)

*Evidence.* As built with this review (format note 7): an open for
writing refuses when the newest root record is whole and its trees do not
read. When the newest record itself fails its hash in both rings, it is
not a candidate, the root before it is used, and writing goes on, losing
every commit acknowledged since. `fs/tests/corrupt.rs`,
`root_records_and_labels`, expects exactly that for up to three records.
For one record this cannot be told from a power cut during the root
write, and must be allowed. For two or more it can: one power cut leaves
at most one bad slot, the one after the newest.

*Fix.* At opening, a slot that is neither zeros nor a valid record, in
both rings, anywhere but the position after the newest candidate, means
records were destroyed: refuse a writable open as for 12o.1, with the same
override. (Zeros are what formatting and the override leave.)

### F-25. A read-only open needs the free tables, and so can show an older state than it could read (Medium)

*Evidence.* Format note 7 and `fs.rs`, `load`: a root is the pool only if
its free and waiting tables load and add up. A read-only open uses neither.
So damage to one leaf of the free table makes the open fall back to an
older root, which a person then sees as "the newest files are gone",
though every file of the newest root reads.

*Fix.* A read-only open takes the newest root whose volume and commit
records read, and reports the space tables as unreadable. A writable open
needs them, as now; then the refusal of 12o.1 tells the person that the
newest state can still be read and exported. The checker's promised
rebuild of the free table from reachability (23.3, item 3) is not built
(`check.rs`: "nothing is repaired"); it is what would make such a pool
writable again without loss.

### F-26. The override gives up roots that may only be unreadable for now (Medium)

*Evidence.* `fs.rs`, `open`: any error loading a root's trees moves on to
the next root, a device read error included. With `allow_rollback` the
newer root records are then erased.

*Effect.* A loose cable during `rollback --allow-rollback` destroys the
way back to a newest root that was whole.

*Fix.* The override goes on only when the newer roots failed by hash or
by format (`Mismatch`, `Corrupt`); a device error stops it with that
error. The host tool should copy the 128 slots to a file before it erases
them. Small; do with F-24.

### F-27. A lost chunk reads as zeros, and nothing can see it (Medium)

*Evidence.* Format note 6: "bytes of the file that no stored byte covers
read as zero: a missing chunk". Statement 4 of 10.2: "never zeros in place
of data". The hashes protect against the device. They do not protect
against the writer: a bug that drops a chunk item (in a merge, a
truncate, a dead-list mistake caught late) leaves a legal sparse file. The
checker has nothing to compare with, and the scrub reads only what is
there.

*Fix.* The object record keeps the number of bytes its chunks store (16
reserved bytes are there). The checker compares it with the items. It is
one of the cheapest invariants available and it guards the promise most
likely to be broken silently. A format change: do it while the format is
experimental.

### F-28. The second label cannot be found on a device larger than the pool (Low)

*Evidence.* Format note 2.1: copy B is at block `N - 1`, and a reader
"takes copy A… else copy B (the last block of the device)"; "the device
must have at least `N` blocks". `fs.rs`, `open`, reads the device's last
block. An image file that grew, or a pool copied to a larger device, has
copy B where no reader looks, which matters only when copy A is damaged:
the case it exists for.

*Fix.* Require the device to be exactly `N` blocks for a writable open and
say so; or, when copy A fails, search for copy B from ring B's magic
backwards. The first is enough.

### F-29. The free table's settling has no argument that it ends (Low)

*Evidence.* Format note 8: "the writer repeats… until nothing changes".
`fs.rs`, `checkpoint_now`: 100,000 rounds, then `Corrupt`, which by F-20
fails the pool; and eight runs are kept back for the pool tree's own nodes
(`POOL_RUNS`), an estimate. The property tests have not hit either. No
reason is written for why they cannot.

*Fix.* Write the argument (the pool tree does not shrink while it settles,
each round can only dirty leaves not yet dirty, and their number is
bounded) and what bounds the nodes a checkpoint can need; or make the
bound a computed one.

### F-30. Departures from the note that the format note's list does not have (Low)

Format note 12 says each departure "is also recorded in the note at the
place it changes". Not so for these:

- Section 14: wall time is to be *derived* through a boot table, so that a
  corrected clock re-dates earlier commits. F1 stores wall seconds in each
  commit record and has no boot table (table 9 is reserved). `open_at
  (time)` with its three grades of certainty cannot be built on that.
- 10.4: a failed write is not retried elsewhere (F-20).
- 10.3: bulk data waits for the commit (F-19).
- Section 7: a removed object does not outlive its names (F-14).
- 6.3: the five-second floor between kept commits does not exist (F-16).
- 6.2: `versions` follows the object identifier. The note's own way to
  replace a file safely (10.1: write a new file, put it under the name)
  makes a new object each time, so the history of a document saved that
  way is one version long. Either offer "replace the content of this
  object" as the safe save, or give `versions` a form that follows a name.
- 21: "open a pool: independent of pool size" (12.12 has the cause; the
  target still stands unmarked).
- 12.10 was missing at section 22 and 12.8 at 10.3; both were added to the
  note with this review.

### F-31. The power-cut tests do not cover the service's new states (Low)

The crash oracle (format note 11.2) is about one caller and whole
checkpoints. F3 adds states it does not model: commits acknowledged
`ATOMIC` to one session and `DURABLE` to another in the same checkpoint;
a reopen in place with sessions alive (F-20); grouping of durable commits
(F-16). The model's "a crash sets the head back" is right for all of
them; what is new is what each *session* was told. Extend the model with
"what each caller was promised" before the service is trusted with it.

## 6. Stage F3: a protocol that can be built on the kernel as it is

This is a proposal for the note's sections 11 and 12, cut to what ABI 3.5
has. It assumes the recommended answers to the questions of section 8.

### 6.1 What the service holds

Slots, of 31: its budget; the RAM device (one memory object, given by the
root task, which keeps a capability so that a restarted service opens the
same pool); the unbadged endpoint `E`; the notification `N`; one reply
object; then two a session (its memory, the client's doorbell). Eight
sessions is 21 slots, with ten spare for capabilities in transit. Eight is
the stated limit of F3.

Two threads. The **main** thread owns the core and every session. It waits
in `WAIT` on `N` with a deadline: the earlier of the next checkpoint and
the earliest grant deadline. The **receiver** thread waits in `RECEIVE` on
`E`, puts the message, its badge and its capabilities in a one-place
mailbox, signals a bit of `N`, and waits on a second notification until
the main thread has replied. It touches nothing else.

### 6.2 Opening a session

A program is given, by whoever started it, a capability to `E` badged with
a grant number: its root grant, from the manifest.

`CALL E: OPEN (protocol version)`, moving the client's doorbell signal
capability. The service takes a free session, lays out one memory object
**from its own budget** (F-1): a header page, a submission ring, a
completion ring, a buffer pool, at fixed offsets and of fixed sizes for
F3. It replies with a capability to that memory, a signal capability for
`N` badged with the session's bit, the session's number, the limits, and
the flags `EXPERIMENTAL`, `READ_ONLY` and `ROLLED_BACK` (23.2, item 4, and
12o.1). Handle 1 of the new session is the root grant. More sessions than
there are places: `FULL`.

`CALL E: CLOSE (session)`. The service also frees a session when a signal
to its doorbell answers `GONE`, which it tries after each batch of
completions and at each checkpoint tick.

### 6.3 Passing a grant to another program

- `EXPORT (handle, rights, limits)` on the ring, needing `GRANT`. The
  service makes a child grant with a new number (64 bits, counted up, never
  used again) and answers the number.
- `CALL E: TAKE (session, grant number)`: the service checks that the
  grant is a child of one of that session's, derives `E` with the grant
  number as badge, and moves the capability in the reply. The exporter
  passes it on by IPC.
- The receiver: `CALL` on that capability, `ATTACH (my session)`. The
  service records "grant G is offered to session S" and answers. Then
  `ACCEPT (G)` on S's ring gives a handle. A caller that names somebody
  else's session offers that session a grant it may ignore; it gains
  nothing.
- `REVOKE (handle)` on the ring kills the grant and all below it, in every
  session: their handles answer `GONE`, transactions that used them abort.
  A capability still in transit attaches to a dead grant and is refused.
  No kernel `REVOKE` is used and no capability is kept per export.

### 6.4 Requests

A descriptor is 64 bytes as `docs/ipc.md` 4.8 has it: opcode, flags, the
client's tag, one buffer in the pool (offset, length), four words. Use of
the words: handle and transaction; file offset; length or count; one
spare. Names and paths, data to write, and room for an answer are in the
buffer. A completion: the tag, a status, the generation (F-18), and up to
three words (a new handle, a length, a sequence number), with the first 16
bytes of a commit id in the buffer where a commit is named.

Rules, each a thing the decoder's fuzzer checks:

1. The service copies the descriptor out, then copies the buffer out,
   each once, with the ring library's volatile copies, into its own
   memory. It never makes a Rust reference to shared memory. It validates
   only its copies.
2. A session's requests are run in the order submitted. Completions may be
   collected in any order.
3. Every request names a handle of the session, and the service checks the
   grant behind it (rights, deadline, fixed commit, byte cap) before it
   calls the core. Volume-wide requests need a grant on the root
   directory (F-12).
4. Limits fixed at open: handles, open transactions, bytes and items in a
   transaction, the longest path, the largest `READ` and `WRITE` (the
   pool's buffer size). Past any of them: `FULL`, and nothing is done.
5. A request the service does not know: `UNSUPPORTED`. A malformed one:
   `INVALID`. Neither ends the session.

First set, all of which the core has: `OPEN` (a path below a handle),
`CREATE`, `REMOVE`, `RENAME` (after F-9), `LINK`, `LIST`, `STAT`, `READ`,
`WRITE`, `APPEND`, `TRUNCATE`, `GET_ATTR`, `SET_ATTR`, `BEGIN`, `COMMIT`,
`ABORT`, `DERIVE`, `EXPORT`, `ACCEPT`, `REVOKE`, `CLOSE` (a handle),
`OPEN_AT` and `VERSIONS` (after F-10), `SYNC`, `INFO`; and with a root
grant with `ADMIN`: `PIN`, `UNPIN`, `COMMITS`, `USAGE`, `RETENTION`.

Not in F3: `MAP` and everything of 12.4 (F-5); `DIFF` and `WATCH` (F-11);
`PUNCH` and `restore` (not in the core); `PURGE`, `SCRUB`, locking (F2).

### 6.5 Transactions and durability

- Transaction 0 in a request means "this request alone", committed
  `ATOMIC` unless the flag `DURABLE` is set. It cannot conflict (F-21).
- `BEGIN` answers a transaction number of the session; `COMMIT (t, ATOMIC
  | DURABLE)`; `ABORT (t)`. A transaction is aborted by the service when
  its session closes, when a grant it used is revoked, at a reopen, and
  when it is older than a set age.
- An `ATOMIC` commit answers at once with (generation, the sequence number
  it will be in). `SYNC (generation, sequence)` answers `OK` when that
  checkpoint is durable, `LOST` if the generation has changed.
- A `DURABLE` commit answers when its checkpoint is durable, with the
  commit's id. The service makes at most one checkpoint in a set interval
  (proposed for the RAM pool: 20 ms) and answers all the commits waiting
  for it together (F-16).
- A checkpoint is also made every 5 seconds if anything changed.

### 6.6 When things go wrong

| Event | What the service does |
|---|---|
| The core answers `Failed` | Reopens the pool in place, once. The generation goes up. Every open transaction is aborted (`ABORTED` on its next request). Handles stay: object identifiers are stable. Commits acknowledged `ATOMIC` and not durable are lost, and `SYNC` says so. If the reopen fails, or the pool fails again before a checkpoint succeeds, the pool is read-only until the service is restarted |
| Opening answers `OlderRoot` | Opens read-only, flags every session `ROLLED_BACK`, and logs that a person must decide (12o.1). The service never passes the override itself |
| A read fails its hash | `CORRUPT` for that request; the session and the pool go on |
| A client's doorbell is `GONE` | The session is closed and its place freed |
| The service is restarted | It is given the same RAM device and its root endpoint by the root task; it opens the pool as after a crash; every session is gone and clients open new ones from their root grants (17.4) |

### 6.7 What the core needs first

Small, and each closes a finding: the rights check in `rename` (F-9); the
"below this directory in that commit" check for `open_at` and `versions`
on directories (F-10; files wait for F-11); a byte and item count on a
transaction with a limit (F-19); `commit` and `checkpoint` returning the
commit id (F-18); the retention floor (F-16) and the age clock (F-17), as
the owner decides; `ALLOW_WEAK` identifiers said to be allowed (F-8).

## 7. Verdict

**F3 can start, but not as the note describes it.** As written it needs
three things the kernel does not have (F-1, F-2, F-3), asks for a cache
shaped for a design not yet written (F-5), and would put in front of
untrusted programs a core that gives away rights on `rename` (F-9) and
history across grants (F-10, F-11), lets any writer erase history (F-16),
and can be stopped or exhausted by one client (F-19, F-20).

None of that is a fault in the idea, and the store itself came through
this read well: no way was found to make the format lose or mix data
through a power cut, and the three weak places found in opening (F-24 to
F-26) are narrow. The F1 code is stricter than the note in most places
where they differ.

What is needed is a smaller F3 and a short list of work before it:

1. The six owner's questions below, answered.
2. The core changes of 6.7.
3. The note's sections 11, 12 and 13 revised to the protocol of section 6
   here, with F-4, F-12 to F-15 and F-21 written in.
4. F3 itself, as in section 6: service-paid sessions, a receiver thread,
   at most eight sessions, no `MAP`, no `DIFF` or `WATCH`, a private
   cache.

Decisions that are engineering and not the owner's, with what this review
recommends, so that they are made on purpose: the receiver thread (F-3);
eight sessions of fixed size (F-2); per-session limits as counts (F-4);
attach by offer and accept (F-7); generations and commit ids in every
answer (F-18); the `FAILED` rule of 6.6 (F-20); the RAM device kept by the
root task (F-6); the retention policy of the RAM pool (F-23); the
scheduling class of the service (F-8).

## 8. Questions for the owner

Each has the recommendation first.

1. **A program that quits at the wrong moment can take the file service
   down with it today.** Recommended: for F3, the file service pays for
   the memory it shares with each program, for at most eight programs at
   once, so that this cannot happen; and the kernel piece that makes
   "the program pays" safe is built before the first real disk driver.
   The other way: build that kernel piece first and start F3 after it.

2. **Mapping files into memory in F3.** Recommended: leave it out of F3.
   Programs are loaded by reading them, as now. Mapping comes with the
   pager work, as one design, instead of a first version now that would
   be rebuilt then. Your decision for full mapping (12k.4) stands; this
   only moves its first step.

3. **When the disk is full: drop old versions, or refuse the write?**
   Recommended: keep a protected recent history (for example everything
   from the last day) that only an administrator can give up, and refuse
   the write. As it is, any program that can write can fill the disk and
   so erase every old version, which is the opposite of what versions are
   for.

4. **Should old versions be dropped by the calendar clock?** Recommended:
   no. Count a version's age by how long the store has actually been in
   use, which cannot jump. A wrong clock (a dead battery, a mistake) then
   cannot erase history. The cost: versions are kept longer than the
   calendar says when the machine has been off.

5. **What may a program that was given one folder see of the past?**
   Recommended: only what was inside that folder at that time. Today it
   can read older contents of a file from before the file was moved into
   its folder, and the list of changes covers the whole store. Closing
   this needs each file to record which folder holds it, a small change
   to the disk format that is cheap now and costly once real data exists.

6. **A file is removed while another program still has it open.**
   Recommended: that program is told the file is gone; anyone allowed to
   see history can still open the old version. The note promised the
   other behaviour (the file lives until it is closed), which older
   software expects; the compatibility layer can imitate it for that
   software without the store carrying the complication.
