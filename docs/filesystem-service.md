# The file service, stage F3: the protocol

Status: **accepted**, 2026-12-17. The proposal was committed the same day
(`77b0db5`). The hostile read is `docs/review-filesystem-service.md`, by a
reader who did not write this note. It found S-1 to S-5. S-1 and S-4 were
fixed before acceptance. S-5 is fixed in the commit that accepts the note:
a device error fails the pool (section 10; since 2027-01-02 not one block that
does not read for a reader). S-2 and S-3 were records. The
code is the crate `files` (package `nacre-files`), `user::files`, and the
program `user/src/bin/files.rs`. The engine runs under `cargo test`. The
QEMU matrix passed on `e493254` (run 49991334200) and on `7e9a64b` (run
50039155469). A later commit says in section 12 whether a run covers it.

This is stage F3 of `docs/filesystem.md` (the "note") in the smaller form the
owner settled after the hostile read `docs/review-filesystem-f3.md` (the
"review", findings F-1 to F-31): the file service as a program, on a pool in
memory, for a few clients. It replaces the note's sections 11, 12.1 to 12.3
and the F3 row of its build plan for this stage. `nacre_files::proto` is
this document as code, and the two must not differ.

Decisions it builds, all in `docs/review-2026-12-15.md`: 12k (history on by
default; nothing about keys), 12l and the review's F-5 (no mapping in F3),
12o, 12p (two marks on a file), 12q (versions go oldest first), 12r (age
only on a confirmed clock), 12s (history follows the file; a folder shows
what it held), 12t (a removed file answers "removed"), 12u (the service pays
for session memory; `user::guarded`).

## 1. What it is

One program, one thread, one pool. The pool is `nacre-fs` on a block device
that is 4 MiB of the service's own memory (1024 blocks), formatted at every
start: nothing outlives the service in F3, and the device proves the
protocol, not durability. Up to **eight sessions**. A request is one `CALL`
and is run to its end before the next is received.

What is deliberately not here is section 11.

## 2. The kernel as it is, and what the service does about it

| The kernel (ABI 3.6) | What F3 does |
|---|---|
| 31 capability slots a domain (F-2; 63 since ABI 4.5) | A stated number of sessions; two slots a session; the heap in one memory object (section 9) |
| No `BIND`: one thread cannot wait for calls and for doorbells (F-3) | There are no doorbells. Every request is a call, so the one thread waits in `RECEIVE` alone, with a deadline for its periodic work. No receiver thread, no rings |
| Memory a client pays for goes when the client does (F-1). The `ring` crate is on guarded access (`docs/ipc.md` decision 52); this service does not use it | The service allocates every session's buffer **from its own budget** and derives the client a capability. It maps no memory that anyone else pays for, and gives no such memory to `ring::Region`: it does not use the `ring` crate at all |
| A client can change shared memory at any moment | The service copies a request's bytes out once, with `user::guarded::copy_in`, into memory of its own, and looks only at the copy. The answer's bytes are written with `copy_out`. No reference or slice is ever made to a session's buffer |
| A service can end under its clients | The client library touches the buffer only through `user::guarded` (it is the service's memory, so for the client it is memory someone else pays for) |
| No capability says "this program has ended" | Each session carries a *token* (section 4) |

**Why calls and not rings** (the review's section 6 had rings and a receiver
thread). Rings buy two things: no system call a request under load, and
requests in flight while the service works. The second needs the core to be
a state machine, which it is not (F-22): one thread runs one request to its
end either way. The first is real, and costs here a thread, a mailbox, a
notification, doorbell slots, and a ring library on guarded access on
*both* sides, because the client maps memory the service pays for. On a
pool in memory a call is cheap beside a checkpoint. Rings come back with
the block service (F4). The `ring` crate has moved onto guarded access
(decision 52); what remains is a device worth not waiting for. The request
format below is words and a buffer, as a ring descriptor is, so that the
operations need not change then.

**`user::guarded`.** The service calls `guarded::arm()` once, before it
serves, and nothing else in it calls `recover`. Its guarded copies are all
on its own memory, so a `Lost` there is its own bug: by the rule of
`rt/src/guarded.rs` it ends (it panics with the address). It waits on no
unmap notice and makes no notification for one, because it maps nothing
that can be taken from it. The **client** follows the same rule from the
other side: `user::files` arms once, and on `Lost` inside the session's
buffer it deletes the buffer's capability, forgets the session and answers
`Gone`; outside the buffer it ends. It never waits for a notice.

## 3. Capabilities and grants

The root task (later the storage manager) makes the service's endpoint `E`,
gives the service all of it, and deletes its own capability, keeping only
one with `SEND` and `GRANT` to derive clients' capabilities from: so that
when the service ends nothing holds `E` open, and a caller is told `GONE`
(`docs/ipc.md` 4.16) instead of waiting for ever.

A client is started with a capability to `E` with `SEND` and `GRANT`,
**badged with its grant**. In F3 the grant is: the low 11 bits are the
rights (`nacre_fs::Rights`: read, write, append, look up, list, create,
remove, history, map, grant, admin) the client has over **the volume's root
folder**; the bits above tell clients apart in a log; bit 63 is clear. A
capability with no badge opens nothing. A client cannot change a badge
(`docs/ipc.md` 4.4). A grant on a folder below the root, by a table from
badge to folder, waits for the manifest and the storage manager; nothing in
the protocol changes for it, since everything a session does starts from
handle 1.

Rights only shrink: a handle looked up through a folder has the folder
handle's rights, and nothing gives a handle a right its source lacked. Two
rules of the core that matter to a client: `LINK`-like additions of a name
never add rights, and since this stage **`RENAME` across two folder handles
needs the source handle's rights to include the target's** (F-9, fixed in
the core). History is a right like the others (`HISTORY`): a grant without
it gets no version list, no older version and no folder as it was (12s.4).

### 3.1 A grant made by a client (`DERIVE`)

A program is handed folders and files by a grant that the shell has the service
make (`docs/design-posix.md` 8.1). `DERIVE` names handles of the asking session,
each of which carries `GRANT`, and the rights wanted of each: at most read,
write, append, look up, list, create and remove, and never more than the handle
has. The service answers with a capability badged for the new grant. A session
opened through it has those objects as its handles 1, 2 and so on, which it
cannot release, and nothing else: no root of the volume, and no way up.

- **One session at a time.** An `OPEN` through it takes the place of the session
  before, so that its holder cannot take the others' places. All derived grants
  together hold at most 6 of the 8: the rest is for the grants the root task
  gave.
- **It lasts until `UNDERIVE`**, asked by a session of the grant that made it,
  until the program that made it ends (the service keeps the token of its
  session), or until the service ends. Its sessions go with it. At most 16 are
  kept.
- **A never-purge file is not derived to be written** (`NEVER_PURGE`): what a
  program wrote to it would be kept for good. A folder that holds one is.
- **The top folder is not derived**: it holds every name, also the shell's own.
- **What its sessions are refused** whatever the rights: history (no right to
  it), mapping, `DERIVE`, the never-purge mark (set, cleared or made with),
  `INFO`, `VOLUME` and the other requests on the whole volume. `SYNC` is not
  refused. Commit numbers and the pool's generation are in its answers, as in
  everyone's.
- **A cap** of 0 to 2^20 - 1 MiB may be put on what is stored through it,
  counted as for any capped grant (`docs/design-storage-fairness.md`). A capped
  grant derives none, since what the new one stored would not count against it.
- The grant is of the objects and not of their names: a folder moved is reached
  where it went; one removed answers `REMOVED`, and a new one of its name is not
  reached. After the pool was opened again, one that was never written is gone,
  as a session's handle is.
- The badge holds the instance, so that after a restart of the service no old
  capability matches a new grant.

## 4. Sessions

`CALL E: OPEN (version)`, on the grant's capability, moving one capability:
the **token**. The answer moves two: the session's endpoint (`E` again,
with `SEND` only, badged for the session) and the session's buffer (read and
write). Its words: the buffer's size, flags (`EXPERIMENTAL`, `READ_ONLY`,
`ROLLED_BACK`), the service's generation, and how many handles a session
holds. Handle 1 of the new session is the grant's folder.

- **The session's badge** is bit 63, a number that counts up and is never
  used again, and the place (0 to 7). A request through a badge that is not
  an open session's answers `NO_SESSION`: no kernel `REVOKE` of the endpoint
  capability is needed, and none is kept in a slot (F-7's rule, used here
  for sessions).
- **The buffer** is 64 KiB of the service's memory, one memory object a
  place, allocated and mapped at start. Before a place is given to a new
  session the service `REVOKE`s every capability derived from its own (the
  last client's mapping goes with it) and clears the bytes.
- **The token** is the right to send to an endpoint of the client's on
  which nobody receives; `user::files` makes one a program. The service
  never delivers anything through it: it tries a `SEND` with a deadline
  that has passed. A client that is there answers `TIMED_OUT`. When the
  client's domain ends, however it ends, its capabilities go, the endpoint
  has no receiver left, and the same try answers `GONE`. An `OPEN` whose
  token does not answer `TIMED_OUT` is refused (`INVALID`). A client that
  hands in a token it does not hold the receiving end of hides only its
  own death, and the idle rule below still finds it.
- **A session ends** when the client calls `CLOSE`; when an answer finds
  nobody waiting (`REPLY` says `GONE`: the client ended or its deadline
  passed while it was served); when its token says the client has ended,
  which the service asks of every session before it waits for a request
  and before it refuses an `OPEN` for want of a place; and, when every place is
  taken, when it has not been used for 60 seconds and a newcomer asks (the
  one unused for longest goes). With the session go its handles and its
  open transactions, of which nothing reaches the volume.
- More sessions than places, and none to take back: `FULL`.

Nothing of a session lives in memory the client pays for (F-4): handles,
transactions and their changes are the service's, counted against the
limits of section 8, which also bound what all sessions' transactions hold
together.

## 5. Requests

A request is a `CALL` on the session's endpoint. The label is the operation,
with `DURABLE` (bit 8) where it applies; four words `a b c d`; names and
data in the buffer, from its first byte. The answer's label is a status
(section 7), with four words; what it returns in bytes is in the buffer,
from its first byte. "txn" is a transaction of the session, or 0 for "this
request alone".

| # | Operation | Words in | Buffer in | Words out | Buffer out |
|---|---|---|---|---|---|
| 1 | `OPEN` (on the grant) | version | | buffer bytes, flags, generation, handles | |
| 2 | `CLOSE` | | | | |
| 3 | `INFO` | | | generation, head commit, free blocks, flags | |
| 4 | `LOOKUP` | folder, txn, path bytes | path | handle, kind | |
| 5 | `CREATE` | folder, txn, name bytes, kind \| marks ≪ 8 \| chunk shift ≪ 16 | name | handle, –, commit, generation | |
| 6 | `REMOVE` | folder, txn, name bytes | name | –, –, commit, generation | |
| 7 | `RENAME` | folder, txn, folder to, name bytes \| new name bytes ≪ 32 | both names | –, –, commit, generation | |
| 8 | `LIST` | folder, txn, bytes of the name to start after (at most 255) | that name | entries, bytes, more | kind (1), length (1), name, for each |
| 9 | `STAT` | handle, txn | | size, kind \| marks ≪ 8 \| links ≪ 32, changed, created | |
| 10 | `READ` | file, txn, offset, bytes | | bytes read | the data |
| 11 | `WRITE` | file, txn, offset, bytes | the data | –, –, commit, generation | |
| 12 | `APPEND` | file, txn, –, bytes | the data | offset it went to, –, commit, generation | |
| 13 | `TRUNCATE` | file, txn, size | | –, –, commit, generation | |
| 14 | `SET_NEVER_PURGE` | file, txn, 1 or 0 | | –, –, commit, generation | |
| 15 | `BEGIN` | | | txn | |
| 16 | `COMMIT` | txn | | –, –, commit, generation | with `DURABLE`: 16 bytes of the commit's id |
| 17 | `ABORT` | txn | | | |
| 18 | `RELEASE` | handle | | | |
| 19 | `OPEN_AT` | handle, commit | | handle, kind | |
| 20 | `VERSIONS` | handle | | entries | changed, commit (0: in none yet), size: 8 bytes each |
| 21 | `AT_TIME` | handle, wall seconds | | commit, or 0 | |
| 22 | `COMMITS` | root folder | | entries | commit (8), wall seconds (8), id (16), for each |
| 23 | `SYNC` | generation, commit (or 0, 0) | | –, –, head commit, generation | |
| 24 | `RETAIN` | root folder, share in percent | | dropped, left, clock refused | |
| 34 | `VOLUME` | | | bytes, the volume's number, states given up for room, generation | the pool's identifier (16), then the volume's name |
| 35 | `LIST_STAT` | folder, txn, bytes of the name to start after, most bytes of answer | that name | entries, bytes, more | state (1), kind (1), marks (1), name length (1), links (4), size (8), changed (8), created (8), name, for each |
| 36 | `DERIVE` | –, –, bytes, cap in MiB | handle (8) and rights (8), for each of 1 to 8 | the grant's number, –, –, generation; **a capability moves with the answer** | |
| 37 | `UNDERIVE` | the grant's number | | bytes, –, –, generation | for a grant that could change something, or a watch, the 2048 bytes of the filter of what others changed (`docs/design-run-undo.md` 2) |
| 38 | `PAST` | folder, commit to look below or 0, path bytes | the path | entries, bytes, commit to go on below or 0, generation | commit (8, 0: now), wall seconds (8), changed (8), size (8), object (8), kind (1), marks (1), 6 zero, for each |
| 39 | `GONE` | folder, commit to ask with or 0, bytes of the name to start after | that name | entries, bytes, commit to ask with next or 0, generation | last commit (8), size (8), kind (1), name length (1), 6 zero, name, for each |
| 41 | `COMPARE` | folder, commit a, commit b or 0 for now, lengths | path in a, path in b, name to start after | entries, bytes, more, generation | folder in a (8), folder in b (8), length of the last name looked at (1), 3 zero, that name; then the entries |
| 42 | `WRITER` | the root folder (`HISTORY`) | | sequence, flags (1 this start, 2 written here, 4 rolled back, 8 read only), wall seconds, generation | the pool identifier (16), the boot identifier of the writer of the newest root (16), its wall seconds (8) |
| 43 | `PARTS` | | | bytes, free blocks, blocks for data, generation | identifier (16), where it begins on the drive in bytes or all ones (8), blocks (8), blocks still to move (8), state (8), for each partition |

`PARTS` says which partitions the volume is made of (`docs/design-strands.md`
7.5), and is what the shell's `parts` prints. The state is the one in the
volume's root (1 in use, 2 leaving, 3 empty, 4 out), or 0 for a partition that
has a label of the volume and is no part of it. Who may ask it is as for
`VOLUME`.

`COMPARE` answers the names of one folder that differ between two commits, or
between a commit and now, and every name that is a folder: for each side kind,
marks, object, size, the commit that changed it and the one that made it
(`files/src/changes.rs`). A side with no folder at its path has none. It looks at
128 names at most, and stops at the service's drive reads as a listing does. With
the top bit of the last word the one name given is answered whether or not it
differs. With the bit below it too, the third word is a transaction: "now", the
folder's path included, is read in it, so that its commit answers `CONFLICT` if
the name or the path changed since, and what that notes counts against the
transaction's limits. Paths are at most 1024 bytes and the one name holds no
`/`. It needs `HISTORY`, `LIST` and `LOOKUP`, which no derived grant has.

`PAST` says what a path from the folder named: with 0 first what it names now,
then in each kept commit, one entry for each run of commits that name the same
object unchanged, with the run's oldest commit. Nothing is said for commits in
which the path names nothing. `GONE` says names that the folder had in a kept
commit and has not now; a name may come again. A top bit in the commit it
answers means that the answer ended inside that commit: ask with it as it is,
with the name of the last entry. An entry whose commit is 0 is only such a
name. Of a pair of commits only the folder's own entries are compared. A cursor
whose commit has been given up goes on with the next newer kept one. What was removed since the last checkpoint is not there, so
ask for `SYNC` first. Both look at 128 commits at most for one request, both
need `HISTORY` (`GONE` `LIST` too) and a folder that is not fixed at a commit,
and a derived grant never has the right.

`VOLUME` is what a volume's name is made of (`docs/design-volumes.md` 4). Any
session may ask it: neither is a secret. A pool holds one volume, number 0.
The third word is how many of the oldest kept commits have been given up to
make room since the pool was opened; the shell's `volumes` says it when it is
not 0. A derived grant gets no answer to `VOLUME`, and so none of this.

`LIST_STAT` is `LIST` with what `STAT` says of each name, so that a listing
does not take three requests a name. It needs `LIST`; what it says beyond the
name and kind needs `LOOKUP`, as a `LOOKUP` of the name would, and without it
every entry's state is `DENIED` and its numbers are zero. An entry's state is
otherwise `OK`, or what `LOOKUP` and `STAT` of that name would have answered
(`CORRUPT` for a damaged one; the others are still listed). A drive that does
not answer fails the request, as it does a `STAT`. Only whole entries are
given, at most 512 and at most the bytes asked for, which are at least 287
(`INVALID`). The answer also ends, with more to come, once the request has
read the drive 64 times, so that others are not kept waiting for names
scattered over it; it always has one entry at least. The answer is in the session's buffer, which is the service's own
memory, so nothing a caller does while the request runs changes what is read.

A list longer than one answer is continued from its last name, in `LIST` and
`LIST_STAT` alike. Names come in byte order and each at most once. A name that
is there all the while is listed; one added, removed or renamed meanwhile may
be or not, and a renamed file may be listed under both names. Each request
goes on from a later name than the one before it, so a list ends unless names
are added past it as fast as it is read. In a transaction the list is the
transaction's, and to see a folder as it was at one commit, open it with
`OPEN_AT`.

Kinds: 1 a file, 2 a folder. Marks: 1 `NO_HISTORY`, 2 `NEVER_PURGE`. A chunk
shift of 0 is the default (128 KiB). A path is names joined by `/`, walked
downward from the handle; there is no `..`, no leading `/` and no way up.

Rules, each of which the engine's tests hold it to:

1. The service copies the request's bytes out of the buffer once, into its
   own memory, and validates only its copy. How many bytes a request brings
   follows from its label and words alone (`proto::input_len`); a request
   that says more than the buffer holds answers `TOO_LARGE` and nothing is
   read.
2. Every request names handles of its own session; the right is checked on
   the handle before the core is asked.
3. Requests on the whole volume (`COMMITS`, `RETAIN`) need a handle that is
   the volume's root folder, not fixed at a commit, with `ADMIN` (F-12). A
   grant with `ADMIN` on anything else gets `DENIED` for them.
4. Past a limit of section 8: `FULL`, and nothing is done; except that a
   transaction grown past its limit is aborted, since it cannot be shrunk.
5. An operation the service does not know: `UNSUPPORTED`. A malformed one:
   `INVALID`, `BAD_NAME`, `BAD_HANDLE` or `TOO_LARGE`. None ends the session
   or the service.
6. A message that is not a call, or that brings a capability nobody asked
   for, changes nothing; the capability is deleted.

### 5.1 The owner's rules, as a client sees them

- **A file removed while another program has it open (12t).** Every request
  on a handle first asks whether the handle's object is still there, in the
  view the request has. If it is not, the answer is `REMOVED`: for a read,
  a write, an append, a truncation, `STAT`, and for a folder a listing or a
  name made in it. A new file of the same name is another object, and the
  old handle stays `REMOVED`. History keeps the old version: `VERSIONS` on
  the handle lists it and `OPEN_AT` opens it, for a holder with `HISTORY`.
  (This closes F-14 the way the owner chose: the core is unchanged; the
  note's section 7 promise is withdrawn.)
- **History follows the file (12s.1).** `VERSIONS` and `OPEN_AT` go by the
  object, wherever it was named when each version was made. F-10 is
  therefore the rule and not a leak; what limits it is the `HISTORY` right.
- **A folder shows what it held (12s.2).** `OPEN_AT` on a folder handle
  gives a handle fixed at that commit; `LIST` and `LOOKUP` through it see
  the names it had then. A file moved out later is still listed there, one
  moved in later is not. `AT_TIME` turns a wall-clock time into the newest
  commit made at or before it (commits with no wall time are not counted).
  A handle fixed at a commit changes nothing: it has no changing right.
- **A commit that is gone.** A handle fixed at a commit that has since been
  dropped answers `DROPPED`, never `CORRUPT` (F-15, alternative (b): the
  service does not hold commits for open handles in F3).
- **No history (12p.2).** `CREATE` with mark 1. Only the current content
  exists; through a handle fixed at a commit, `READ` answers `NO_HISTORY`
  (the name and the size it had are still shown), and `OPEN_AT` and
  `VERSIONS` of an older form answer `NO_HISTORY`. The format fixes the
  mark when the file is made (`docs/filesystem-format.md` 6.1 and 12.16).
  The owner (12v.4) requires it to be settable on an existing file at any
  time. F3 does not do that: `CREATE` is the only way. Closing the gap may
  copy the file until per-file versions exist. That copy is not in this
  spike.
- **Never purge (12p.3, 12q).** `CREATE` with mark 2, or `SET_NEVER_PURGE`
  later: setting needs `WRITE`, clearing `WRITE` and `HISTORY` (owner,
  2026-12-31, in place of `ADMIN`; the shell is not given `ADMIN`), and a derived
  grant does neither. Such a file is **kept**: `REMOVE` of its last name
  answers `NEVER_PURGE`, a derived grant cannot `RENAME` it either (a folder that holds it can still be
  renamed, and the file goes with it), and no
  commit that alone holds a version of it, from
  before the mark or after, is dropped, to make room or by retention;
  `RETAIN` counts it among "left". The owner (12v.3) does not want that
  pinning: a kept version should hold that file's data only. The change is
  a format change with F2, and it does not block this spike.
- **Purgeable by default (12p.1).** Nothing to ask for: a file with neither
  mark can be purged when purging exists. `PURGE` itself needs keys and is
  stage F2 (12k: nothing about keys in F3).
- **When the pool is full (12q).** The core drops commits, oldest first,
  never the newest, never a pinned one, never one that holds a never-purge
  version; with nothing left to drop the write answers `NO_SPACE` and the
  service goes on. No clock is asked.
- **Retention (12r).** The service runs a pass every 60 seconds and on
  `RETAIN`. A request runs the pass when it is due, and so does the wait
  when no request is waiting, so a busy client cannot postpone it. It gives
  the core the wall clock and whether it is confirmed;
  the core drops nothing by age otherwise, nor when the clock is behind the
  newest commit's stamp, and at most the share a pass (10 percent by the
  service's own clock; what `RETAIN` names). **No clock is confirmed.** F3
  first took "confirmed" to mean that the clock was set (`TIME_SET`, source
  `SET`), meaning a time service. Since the shell's `date set`
  (docs/design-tls.md T3) anybody who types can set it (and the root task sets
  it at every boot as a test); the disk service has the clock to read since 2026-12-31 (`docs/design-time.md`), and with a confirmed `SET` a year typed forty ahead would thin the history
  (the reviewer's host test: 101 commits to 33 in ten passes, and only the head
  after thirty), and putting the date back would not bring it back. So the program (`nacre_files::service::Clock::from_wall`) makes every
  reading unconfirmed, whatever its source, and there is no way to confirm: **age
  drops nothing in this system today**: `apply_retention` (`fs/src/history.rs`),
  which the periodic pass and `RETAIN` both call, refuses on an unconfirmed
  clock whenever the policy has a tier with an age, and the default policy
  (`Retention::DEFAULT`) has them, so with it `RETAIN` drops nothing either
  (`clock_refused` is its third answer). A policy with no aged tier asks for
  no clock and would drop by count; none is set by anything today. There is no
  separate rule for a full disk in these functions (a full disk answers
  `NoSpace`; it drops nothing). What stays is the explicit drop of a named
  commit by someone who holds the right to. The commits are still stamped with
  the time read, right or wrong. If a trusted time service is built, the way
  to confirm is its design, not a reading of `SET`. See the questions.

## 6. Transactions and durability

- Transaction 0 in a request means "this request alone": it begins and
  commits inside the request, so it cannot conflict (F-21). Without
  `DURABLE` the change is all-or-nothing and durable at the next
  checkpoint; with it, the answer comes after the checkpoint.
- `BEGIN` answers a number of the session's, never used again in it.
  Changes made with that number are seen by requests that carry it and by
  nobody else until `COMMIT (txn)`, which answers `CONFLICT` if another
  commit changed what the transaction read or wrote (two transactions that
  write one file conflict, whatever bytes: format note 12.8). A number that
  names no open transaction answers `ABORTED`.
- A request inside a transaction can answer `CONFLICT` too: the transaction
  sees what it changed over the pool as it now is, and another commit can
  leave the two not fitting together (a record that says a file is small
  enough to lie in the tree, over a file that no longer is). That is the race
  its `COMMIT` would report, not damage. A read leaves the transaction open; a
  change ends it, so a `COMMIT` after it answers `ABORTED`. Either way the
  client does the whole transaction again. `CORRUPT` in a transaction means
  damage: it is what is said when nothing that the transaction changed was
  changed by another. A transaction that only reads is never told `CONFLICT`
  in its place.
- A transaction is aborted by the service when its session ends, when it is
  30 seconds old, when the pool is opened again after a failure, when it
  grows past its limit (`FULL`), and when an operation inside it fails in a
  way that may have left it half done (an error reading the pool). Every
  request does that aging before the operation, so a client that keeps
  calling cannot hold a transaction open past the age. A
  refusal (`DENIED`, `NOT_FOUND`, `EXISTS` and the like) leaves it open and
  unchanged.
- **Every sequence number comes with a generation** (F-18): the count of
  times this service has opened the pool. `SYNC (generation, commit)`
  makes a checkpoint and answers `OK`, or `LOST` if the generation is not
  the service's, or if the commit word is not 0 and that commit is neither
  in the pool nor the unsaved commit this checkpoint will write. The number
  was then acknowledged before a reopen, or never, and may not have reached
  the device. `(0, 0)` means everything so far. A durable `COMMIT`
  also leaves the first 16 bytes of the commit's id in the buffer: the id
  names the commit for good, the number only within a generation.
- **At most one checkpoint in 20 ms, shared by the commits that wait for
  it** (S5, `docs/design-storage-perf.md` 4.13). A request that makes one
  (anything with `DURABLE`, and `SYNC`) is applied and answered only after
  a checkpoint, which is made no sooner than 20 ms after the last began
  (F-16, part 2: a client asking for durable changes makes at most fifty
  checkpoints a second, not thousands). Every durable request that arrives
  before then waits for the same checkpoint and is answered with it: all
  durable or all `FAILED`. After an idle period the checkpoint is not
  held: a lone commit costs the service's own time. The service goes on
  taking other sessions' requests while commits wait. A commit that waits
  is already applied: other sessions read its data before it is durable,
  and a transaction that conflicts with it answers `CONFLICT` even if the
  group's checkpoint fails and the commit never lands. `NO_SESSION` for a
  call that waited (its session was closed or evicted) means the outcome is
  unknown. Changes that are not durable are made so within 5 seconds,
  on the next request or when the service waits with nothing queued.

## 7. Status codes

| # | Name | Meaning |
|---|---|---|
| 0 | `OK` | |
| 1 | `INVALID` | Malformed; nothing was done |
| 2 | `UNSUPPORTED` | The service does not know the operation |
| 3 | `DENIED` | The handle lacks the right |
| 4 | `NOT_FOUND` | No such name, or commit |
| 5 | `EXISTS` | The name is taken |
| 6 | `NOT_DIR` | |
| 7 | `IS_DIR` | |
| 8 | `NOT_EMPTY` | |
| 9 | `BAD_NAME` | Not a valid name or path, or not UTF-8 |
| 10 | `TOO_LARGE` | For a file, or for the buffer; a commit that may need more than a whole cap of its grant |
| 11 | `NO_SPACE` | The pool is full and nothing more may be dropped |
| 12 | `CONFLICT` | |
| 13 | `FULL` | A limit: sessions, handles, transactions, a transaction's size |
| 14 | `REMOVED` | The handle's object was removed |
| 15 | `NO_HISTORY` | The file keeps none |
| 16 | `DROPPED` | The handle's commit was dropped |
| 17 | `PINNED` | |
| 18 | `NEVER_PURGE` | |
| 19 | `READ_ONLY` | The pool takes no writes |
| 20 | `CORRUPT` | What was to be read failed its hash, or a block of it does not read; this request alone |
| 21 | `FAILED` | The pool failed; see section 10 |
| 22 | `NO_SESSION` | Closed, or taken back |
| 23 | `ABORTED` | The transaction was aborted, or never was |
| 24 | `LOST` | Acknowledged before a reopen |
| 25 | `BAD_HANDLE` | |
| 26 | `VERSION` | The client's protocol version is not the service's |
| 27 | `LATER` | Nothing was done; the same request may be made again after the next checkpoint (`docs/design-storage-fairness.md`) |

The client library adds what the kernel says of the call itself
(`TimedOut`, `Gone`) and `Gone` for a buffer that is no longer there.

## 8. Limits

| What | Limit | Past it |
|---|---|---|
| Sessions | 8 | `FULL` at `OPEN` |
| Derived grants, and the roots of one | 16 and 8 | `FULL`; `INVALID` |
| A session's buffer, and so one `READ` or `WRITE` | 64 KiB | `TOO_LARGE`; a read is cut to it |
| Handles a session | 32, the grant's among them | `FULL` |
| Open transactions a session | 2 | `FULL` |
| Items a transaction changes | 4096 | `FULL`, and it is aborted |
| Bytes a transaction holds: its changes' keys and values, and what it read as the heap holds it | 2 MiB | the same |
| What a session's transactions hold that no other can take | 640 KiB | comes out of what all share |
| What all sessions' transactions hold past their 640 KiB | 3.5 MiB | `FULL`, and the transaction is aborted |
| A path | 1024 bytes | `TOO_LARGE` |
| Entries of one `LIST` or `LIST_STAT` | 512 | the rest is asked for from the last name |
| Drive reads of one `LIST_STAT` | 64, and what the entry that passes it takes | the same |
| Names one `COMPARE` looks at | 128 | the rest is asked for from the last name |
| A transaction's age | 30 s | aborted |
| Checkpoints | one in 20 ms | the request waits, with the others that arrive in the gap |

What a transaction read is kept until it ends, for the check at its commit:
each key once, and each listed range once. It is counted as the heap holds it:
in the whole pages of 4 KiB it lies in (`fs/src/paged.rs`). Reads and refused
requests add to it as changes do, so it is checked after every request in a
transaction; a request that finds damage says so, and if the transaction is
then past a limit it is aborted all the same. For the two limits on what
sessions hold, its changed items count the same way, in pages, a value over
1 KiB in pages of its own. The pages need not be full: of keys that are only
added they are at least a third full on average, whatever the order, and full
where the keys rise; an item replaced by a shorter one leaves its room. A transaction that has read, listed and changed
something holds three pages at least. A list starts after a name of 255 bytes
at most (`BAD_NAME`).

What is promised: each open session has 640 KiB for its transactions whatever
the others do, and all transactions of all sessions are counted at 8.5 MiB at
most, in pages, one request more. The other 3.5 MiB is first come, first served: one session with
two large transactions can hold nearly all of it for their 30 s, and do it
again. A session itself is not promised: one program can open all eight. These
are limits on transactions, not on the service's heap as a whole, and an
allocation that fails ends the service.

Nothing a transaction keeps is in a block of the heap under 2 KiB, for such a
block, once freed, serves only its own size (`rt/src/blocks.rs`): a session
that filled transactions with one kind of thing, ended them and filled others
with another left every size's blocks behind, which no limit counted. Pages
serve whoever asks next. Measured in host memory with the heap's own books
(`files/tests/heap_attack.rs`), each session with two full transactions of each
kind in turn; "in blocks" is as it was when each key and value had its own:

| Sessions | Kinds in turn | In blocks | In pages |
|---|---|---|---|
| 7, may only list | lists after names of 5, 20, 50, 110 and 240 bytes | 17.2 MiB | 8.1 MiB |
| 7, may only list | the same, and 255 bytes | 22.8 MiB | 8.1 MiB |
| 7, may write | those six, and new files of 500, 1 000, 2 000 and 60 000 bytes | 36.2 MiB | 8.5 MiB |
| 1, may write | the same | 18.8 MiB | 4.4 MiB |

These are the whole heap of the service in that run, not the transactions
alone. The other things the service holds in small blocks keep that property of
the heap; their bounds are their own.

The byte and item counts are `Txn::size` in the core (F-19, the part F3
needs: a transaction's memory is bounded; removal of a large file is one
item a chunk and so bounded by the pool's 4 MiB here, not yet for a real
disk). What is committed and not yet written is bounded by the pool's free
space.

## 9. Slots and memory

Of 31 slots (63 since ABI 4.5): the budget; `E`; the wall clock; one reply object; one
notification that is never signalled (waiting on it with a deadline is the
service's sleep); the pool's memory; eight buffers; eight tokens: 22. Two
more while an `OPEN` is answered, one for the window a token arrives in.
That left about six of 31, and the heap would take more than that if it grew
an object at a time, so the service maps its heap as one object of 12 MiB
at start (`user::heap::reserve`, new with this stage). Its budget pays for
the pool, the buffers, the heap and their tables.

The heap grows past that object by others, and near the end of the budget each
is the largest half that fits (`docs/limits.md`, "user::heap"). The test's copy
of the heap counts them against the slots the service has left at the worst
(`MOST_OBJECTS` in `files/tests/budget/mod.rs`). Their pages need not lie
together in memory, so a large one does not fail for that. None is made at the
start beyond the 12 MiB, which is the same in every budget; the kernel clears
one of 32 MiB when the heap first needs it (8,192 pages; how long that takes
was not measured).

### The budget, by the machine's memory

The root task looks once, before it starts anything, at what memory is free,
and gives the service one of three budgets (`FILES_PAGES` in
`user/src/bin/root.rs`). A restart of the service gets the same one.

| Free at the start | Budget | Machines of the matrix | Why |
| --- | --- | --- | --- |
| under 384 MiB | 32 MiB (8,192 pages) | 128 and 256 MiB of RAM | The least the service works in: all that the table below bounds, and 2 MiB and more to spare |
| 384 MiB or more | 48 MiB (12,288 pages) | 512 MiB | The rest is for the map of the drive's free space, which nothing bounds |
| 512 MiB or more | 64 MiB (16,384 pages) | 2 GiB and more; a PC or laptop | As above |

Above 32 MiB the service never has more than an eighth of the free memory, and
so of the machine's. On a small machine 32 MiB is more than that (a quarter of
128 MiB), and stays. Nothing else is scaled: every bound below is the same on
every machine, and no other program's budget changes.

### Who holds how much

An allocation that fails ends the service with every session, so each thing a
client can make it hold has a bound. In MiB:

| Held | At most | Bound by; past it |
|---|---|---|
| Open transactions, all sessions | 8.5 | `proto::TXN_SHARE`, `TXN_SHARED`; `FULL` |
| Mappings, 512 KiB a session | 4.0 | `demand::LIMIT`; `FULL` |
| Content committed and not written | 2.0 | `nacre_fs::DIRTY_LIMIT`; it is written |
| Tree nodes changed and not written, the pool's too | 2.0 | `nacre_fs::CHANGED_LIMIT`; a checkpoint |
| Clean tree nodes cached | 2.0 | `CACHE_BYTES`; the older half goes |
| The conflict log | 4.0 | `LOG_BYTES`, `OWNER_BYTES` a grant; `FULL` while another's transaction is kept, else the oldest go |
| Files read ahead, writes queued | 1.3 | `STREAMS`, the device's batch |
| Image, stack, session and drive buffers, page tables | 2.5 | 2.3 measured in a boot |
| **Sum** | **26.3** | of 32, the smallest budget |

`files/tests/memory.rs` fails if the sum and 2 MiB do not fit the budget, and
then fills these on the programs' heap (`heap/`). Filled, it had 20 MiB live
and had used 26 MiB of heap: the heap does not merge small blocks, and a list
that grows leaves its old place behind.

Giving up history, for space or by retention, writes what it has freed
whenever more than 8,192 runs of blocks wait to be written down, so commit
after commit of a file whose chunks lie apart does not add up. A commit is
given up in one change, since on the disk no commit is half given up, and each
run it frees is held until that change is written. So **the service keeps a
commit that alone would free more than 16,384 runs**: it counts them before
anything changes, gives up what else it can, and says once that it keeps the
commit. Writes find the drive full (`NO_SPACE`) sooner for it. Neither
deleting files nor time brings that space back; a host that opens the pool
without the bound can give the commit up, and should then
make checkpoints until nothing waits: the runs it frees are otherwise the
service's to take up, 16,384 a checkpoint (tried with 150,000). It happens to a file of very many
pieces that was removed, once retention has thinned the commits of the
removal's pieces.

Blocks on their way to reuse are held in memory until a checkpoint writes
them down. Every road by which they get there, and what bounds
each:

| Road | Bound |
| --- | --- |
| Chunks no kept commit holds (of a file without history, or written since the last kept commit), removed, cut off or written over by a change | A change brings at most 4,096 items (a transaction) or 2,048 chunks (a piece of a removal or truncation); after the change that takes what was given up and not written past 8,192, a checkpoint is made before the next |
| Chunks written over, found as a checkpoint writes the new data | The data not yet written: 2 MiB, and one transaction's 2 MiB |
| Nodes of the trees replaced | The changed nodes held: 2 MiB, then a checkpoint |
| History given up, for space or by retention | A checkpoint between commits when more than 8,192 runs wait |
| One commit given up | 16,384 runs, or it is kept |
| Runs whose wait is over, made free | 16,384 a checkpoint; the rest wait for the next |

Nothing else frees blocks: a rename replaces nothing, the end of a grant or
session drops transactions that have written nothing to the pool, a name of a
file that has others frees nothing, and nothing removes a volume.

**Others wait while one request is worked on.** The service takes one request
at a time, so a removal or truncation made in pieces, with the checkpoints
between them, holds every client for all of it: 0.7 s for 75,000 single-block
pieces on a development machine, with the drive in memory, and longer on a
real one. Cutting such a change into
several requests of the service's own loop, with others served between them, is
work for later.

Not bounded by any of this: **a pool with its free space in very many pieces**.
The map of it is in memory, in sorted slices kept full (`fs/src/runs.rs`):
about 8 bytes a free or waiting run just after opening, 9.6 to 12 as it
changes (measured on the map alone at 75,000 to 600,000 runs taken and given
back at random, run 52985661911, with what the heap gives each block counted
and about 48 bytes a slice for the tree of slices, which may be twice that:
0.3 bytes a run more at most), and at most about 16 (calculated: a slice that
loses an entry below 159 takes from its neighbours or goes into them, so it
costs at most its 2 KiB block for 129 entries or more; not so the two slices at
a map's ends, neighbours more than 16 TiB apart, or a map of a few runs). Before the slices were kept full it was 13
to 16 in use (run 52985165267), and each operation took about as long or longer. It
grows with the runs. A checkpoint writes the changed nodes of the pool's tree
early past 32 of them (`docs/design-checkpoint-memory.md`), so what it holds
no longer grows with them.
**Memory is still not bounded in every case**: the map grows with the runs,
whose number nothing limits. A larger machine gives it more room and no bound.
`files/tests/bound_full.rs`, with the daily run, holds everything at once (the
conflict log, every session's mappings and transactions, content not yet
written) and gives up a commit of nearly 16,384 runs on a drive of 591,000:
in the 48 MiB budget the heap used at most 30,840 KiB of the 46,592 it
may map, and in the 64 MiB budget (`bound_full_most.rs`) 30,840 of 62,976
(measured, run 52966402111; the load stops at about 30 MiB, so it does not
reach the end of either budget, which only `heap/tests/blocks.rs` covers; `bound_commit.rs`, transactions only, 22,940 of 30,208 in
32 MiB). From about where it no longer fits with 4 MiB to spare:

| Budget | Runs, about (calculated) |
| --- | --- |
| 32 MiB | 170,000 to 210,000 |
| 48 MiB | 1,200,000 to 1,500,000 |
| 64 MiB | 2,300,000 to 2,800,000 |

The larger figure takes 12.7 bytes a run, the smaller 16, the most the map
comes to; both take 23,400 KiB for the rest. 12.7 and
23,400 are from two measurements of this load in a larger budget: 27,376 KiB
at 315,000 runs (run 52959206758, the test's `RUNS` at 320,000 on a branch
since deleted) and 30,840 at 591,000 (run 52959203809), made before the slices
were kept full; the same load at 591,000 now takes 30,648 (run 52985665241):
its runs are mostly made in order, where nothing was to be had. Nothing has been run
near the figures of the table. In a simulated year about 200
runs came of each MiB of a database written at random in chunks of 4 KiB. Nor the
list of kept commits (8 bytes and its place each) or each grant's count of what
it stored.

A change of the service's own that drops more than 2048 chunks of one file (a
truncation, a removal) is made in pieces, each a commit: a loss in the middle
leaves the file shorter, or a removed one still named. In a client's
transaction, which is one commit, one that drops more than 4096 is refused.

The service runs in the best-effort class with no CPU budget (F-8): a
budget and period would stop it in the middle of a checkpoint with every
session waiting.

Identifiers (F-8): the pool's and the boot's are not secrets, and are made
from the clocks at start. The service holds no entropy capability.

### The shell's memory

The owner approved on 2027-01-01 both limits that this raises: the shell's
budget grows to about half of what is free, with at least 384 MiB left to the
rest of Nacre (beside the file service's 64), and `--mem` may ask for most of
it. Before, the budget was 16 or 64 MiB and `--mem` 56M at most.

A program's budget comes out of the shell's, and so does the program's file
while it is read. The shell's budget, its own use included, grows with the
memory that is free when root starts it (`console::shell::pool_pages`, tested on
the host):

- under 512 MiB free: 16 MiB;
- from 512 MiB free: **half of what is free, and never so much that less than
  448 MiB stay free** (the file service's 64 MiB, and 384 MiB for drivers, the
  network, programs of the system, restarts and what the kernel takes as they
  run), rounded down to a multiple of 2 MiB. At 512 MiB that is the 64 MiB of
  before; from 896 MiB up it is half.

| Free at the start | The shell's budget |
|---|---|
| 256 MiB | 16 MiB |
| 512 MiB | 64 MiB |
| 1 GiB | 512 MiB |
| 2 GiB | 1 GiB |
| 4 GiB | 2 GiB |
| 8 GiB | 4 GiB |
| 16 GiB | 8 GiB |
| 64 GiB | 32 GiB |

The free memory is the machine's less the firmware's and the kernel's: a
machine of 1 GiB has about 940 MiB free and a budget of 470 MiB, one of 4 GiB
about 3.7 GiB and 1.85 GiB. Root passes the budget's size to the shell in its
argument (`link::shell::POOL_SHIFT`), so the shell has no number of its own;
`help` and `stats` say it and what is free of it.

`--mem` takes 64K and up, with K, M or G. It is not bounded by a constant: a
start that asks for more than is free says how much is free, of how much. The
shell's own use, and the program's file while it starts, come out of the same
budget.

What the budget has beyond 16 MiB is kept for programs asked for with `--mem`:
those are paid from it first, and the others share the first 16 MiB, the
shell's own use included. A program started without `--mem` starts only if what
is kept and not yet taken would still be free beside it. So it may start where a
shell of 16 MiB would refuse it, because the running programs that were asked
for took nothing from the 16. The TLS helper's 2 MiB is not checked in this
way. A policy file's `memory` counts as asked for once the person has confirmed
that file (a yes to the screen that shows the amount, or an entry of
`policy allow` whose pins match), as `--mem` does, and stays at 16 MiB at most.

Nothing is overcommitted and nothing is swapped. A budget is taken from its
parent when it is split, whole, whether the program uses it or not, so a program
that was let start has its memory until it ends; a shortage is said at the
start. Several large programs therefore share the budget by what they asked
for: on 4 GiB, with a budget of 1.85 GiB, a second `--mem 1G` is refused while
the first runs, whatever the first really uses. The shell's budget is held for
good, and the file service's is taken whole when it starts, so a full one takes
nothing more from the others. The pages of a budget are cleared when a program
allocates them, 512 at a time and preemptibly (not when the budget is split),
and a budget that is destroyed goes in steps (`docs/teardown.md`).

The boot `x86-full-limits-restart` (1 GiB) keeps a program of 440 MiB while a
driver is ended and started again; `x86-full-posix-limits-gigabytes` (4 GiB)
writes 1 GiB in a program and finds the same memory free after it ended.

A program file may be 8 MiB; libraries (together) and the files of `--read`
(together) stay at 4 MiB each. In a shell of 16 MiB a program file of more than
about 6 MiB, with its copy in the program's budget, does not fit and is refused
for want of room.

## 10. When things go wrong (F-20)

| Event | What the service does |
|---|---|
| The core fails the pool (a write or a flush failed, or damage was met while a change was applied) | The request answers `FAILED`. The pool is opened again **in place, once**: the generation goes up; every open transaction is aborted; sessions and handles stay (an object's id does not change); a handle to an object that was never written answers `REMOVED` from then on, since its number goes to the next object made; what was acknowledged and not durable is lost, and `SYNC` of it says `LOST`. The root read again is in doubt, as after any opening (see below) |
| That open shows no root as new as the pool had (both copies of the newest one read wrong) | No pool: every request answers `FAILED`, and nothing is written. A rewire holds the new driver's drive to the checkpoint the pool had. A restart of the service takes what it reads (`docs/filesystem-format.md` 7) |
| That open is refused, or the pool fails again before any checkpoint has succeeded since | The pool is opened read-only: reads go on, changes answer `READ_ONLY`, `INFO` and `OPEN` carry the flag, until the service is started again |
| Not even that | Every request answers `FAILED` |
| Any opening: the start of the service, the reopening above, a rewire | Nothing is answered as durable (`SYNC`, a `DURABLE` request, a commit a driver's loss interrupted) until this instance has made sure of the root it read (the take-over, `docs/filesystem-format.md` 7.3). The first such request after an opening therefore writes a second copy of that root even with nothing changed; that takes no block of the data area and is not a new checkpoint. Only after it are the blocks that wait for reuse free (`docs/filesystem-format.md` 7 and 8); the engine writes nothing for an opening that is only read (a boot does: the root task sends `SYNC` to the first start before ending it, `finish_first` in `supervise_storage.rs`, and so does `off`). A pool that is read-only can write no root: its `SYNC` answers `READ_ONLY` and an interrupted commit that landed is `FAILED` |
| Opening finds only an older root readable (12o.1) | Read-only, flag `ROLLED_BACK`. The service never passes the override. (Cannot arise in F3, where the pool is made at start; the engine has it for F4) |
| A read fails its hash | `CORRUPT` for that request; the session and the pool go on |
| A block does not read (a medium error), on a device that answers | `CORRUPT` for that request, as for a wrong hash, each time it is asked for; the session, the other files and the pool go on. A write over a part of the piece it lies in needs the rest and is refused too; the file can be removed, or cut to nothing and written anew, which takes other blocks. An open transaction whose change met it is given up. Where a commit or a checkpoint being applied meets it, the first row holds and nothing is answered `OK`. A write that the drive does not take is the first row too, also one that only waited and that a read handed over |
| The device fails a read in another way (it does not answer in time, it is gone, a stick's transport got out of step: whatever does not say that the medium itself does not read) | The pool is failed, as a failed write is. The request answers `FAILED` and the first row follows, or the wait for a new driver (`docs/restart-w2.md`). It is not `CORRUPT` |
| A client ends while it is served, or its deadline passes | The answer finds nobody; the session is closed and what it had open is aborted |
| A client ends between requests | Its token says so at the next wake-up, or when its place is wanted |
| The service ends | Callers are told `GONE` by the kernel; the client library answers `Gone` for a buffer that went. In F3 the pool goes with the service |
| The service itself is wrong about its own memory | It ends (a guarded copy on its own memory that fails is a bug, not an event) |

Part (2) of F-20's fix (a change that meets damage fails alone, with the
head as it was) is not built: any error while a commit is applied still
fails the pool, and the rule above is what bounds the harm. Part (3) (a
list of blocks that failed a write) is for F4.

## 11. Not in F3

- **`MAP`** and everything of the note's 12.4 (owner, 12l; F-5). Programs
  are loaded by reading, as now. Mapping comes with the pager work.
- **`DIFF` and `WATCH`**, scoped to a folder or not (owner, 12s.3; F-11).
- **Passing a grant to another program** (`EXPORT`, `TAKE`, `ATTACH`,
  `ACCEPT`, `REVOKE`, `DERIVE`; the review's 6.3). The design there stands
  and nothing here is in its way, but it is its own piece with its own
  tests and no client needs it yet. Until it exists a program's files are
  what its starter granted it. **F-7 is not fixed.**
- **Keys, encryption, `PURGE`** (12k: F2). **Quotas.** A grant can have a cap on
  the bytes stored through it since (`docs/design-storage-fairness.md`); through
  one without, a client with `WRITE` can fill the pool, and 12q then drops other
  clients' old versions.
- `LINK`, attributes, pins as requests, `USAGE`, setting the retention
  policy: the core has them, the protocol does not yet. Small, and left out
  only to keep this stage small.
- `SCRUB`, `CHECK` (minutes long; F-22 keeps them off the service's
  thread), locking, punching holes, `restore`.
- Rings, doorbells, more than eight sessions, more than one volume (F-23:
  the pool's one retention policy is the default tiers).
- A pool that outlives the service (F-6 is for F4).

## 12. How it is tested, and what is not proven

- **The core** (`fs`): the marks, the order of dropping, the clock rule and
  the share are in the reference model, the property tests, the checker,
  the scrub, and a power-cut scenario (`docs/filesystem-format.md` 11).
- **The engine** (`files/tests/service.rs`, on a device in memory): every
  operation; history by object and a folder as it was; a file removed
  under an open handle; the marks and a retention pass with a confirmed, a
  wrong and an unconfirmed clock; transactions, conflicts, aging and a
  session that closes with one open; the session limit, a place reused
  under a new badge, the idle rule; grants without a right; the handle
  limit; 30,000 random requests after which the checker and the scrub pass;
  a device that fails on a write, twice, and on a read. Blocks that do not
  read, in `files/tests/rewire.rs` and, in a boot, `x86-full-shell-bad-block`.
* **Fuzz** (`fuzz/fuzz_targets/files.rs`, target `files`, the nightly run):
  several sessions with their own rights against a small model of the volume,
  on a drive with a volatile cache, with faults, driver losses, restarts and
  power cuts.
* **Fuzz, damage** (target `files_damage`, the same source and model, the
  nightly run): the drive also reads wrongly (flipped bits, stale contents,
  another block's, zeros, noise; once, until written again, or for good), in
  labels, root records, trees and data, also while the pool is opened,
  opened again and rewired. Formats 1 and 2. What holds is in
  `docs/filesystem-format.md` 11.
- **On a machine** (`user/src/bin/files.rs`, roles 1, 2 and 3; the root task's
  `files`): create, read, write, rename, remove; a transaction, an abort and
  a checkpoint; an older version and a folder as it was; both marks and a
  retention pass; a file removed while open; a client whose budget is
  destroyed in the middle of a transaction; a client that opens all eight
  sessions, commits one file, leaves another uncommitted, and exits between
  requests, so the test's next `OPEN` is what takes the places back; an
  `OPEN` with no token and an `OPEN` whose token's receive end is gone,
  both answered `INVALID`; a caller whose deadline passes
  while it is served; nine sessions asked for. `scripts/test-matrix.py`
  owes the test's lines whenever the root task says it started the service.
  Those lines passed on `e493254` (GitHub Actions run 49991334200) and on
  `7e9a64b` (run 50039155469, 67 of 67 as expected; the two machines that
  failed a timing check are not gating under `--ci`). The same lines,
  including a client that exits between requests, passed on `62d272c`
  (run 50227983895, 67 of 67 as expected; five timing retries did not gate).
  The test kernel carries the image `files` since
  the owner allowed a seventeenth (`abi::boot::MAX_IMAGES`, 2026-12-17).
  The root task then has nine free slots until it gives up the boot seed
  and ten after; its part of this test holds eight at most, and starting
  the other programs nine.

The program now contains the token cases of section 4. A client exits
between requests with every place taken, and the test's next `OPEN` is
what must take those places back, without waiting out the 60-second idle
rule. An `OPEN` with no token, and an `OPEN` whose token's receive end is
gone, must answer `INVALID`. Those lines are in run 50227983895, named
above. Still not proven: that 12 MiB of heap
is enough; timing of the 20 ms gap on a slow emulator. F-31 (the power-cut
model extended with what each session was told) is not done: the pool is
memory, and the engine's failure test stands in for it until a device can
lose power.

## 13. The review's findings: where each stands

| Finding | State |
|---|---|
| F-1 a client that goes takes the service with it | Fixed by design: section 2 (service-paid buffers; guarded copies on both sides) |
| F-2 slots | Fixed for F3: section 9 |
| F-3 calls and doorbells on one thread | Avoided: no doorbells (section 2) |
| F-4 per-session state in client-paid memory | Fixed: section 4 |
| F-5 `MAP` in F3 | Taken out (owner) |
| F-6 the block service ends with the file service | Not F3 |
| F-7 export and attach | **Not fixed**: left out of F3 (section 11) |
| F-8 identifiers, the service's CPU, the ABI the note was checked at | Fixed: section 9; this note is written against ABI 3.6 |
| F-9 `rename` adds rights | Fixed in the core, with a test |
| F-10 a handle reaches its object's past | The rule, by 12s.1; `HISTORY` can be withheld |
| F-11 `DIFF`, `WATCH` | Out of F3 (owner); the back-reference is not needed for 12s |
| F-12 `ADMIN` acts on the volume | Fixed: rule 3 of section 5 |
| F-13 rights are inherited whole; `EXECUTE`; byte cap | **Not fixed.** A created file's handle has the folder handle's rights. The byte cap is built: `docs/design-storage-fairness.md` |
| F-14 removed with a handle open | Decided (12t) and built: `REMOVED` |
| F-15 a handle fixed at a dropped commit | Fixed as (b): `DROPPED`, never `CORRUPT`. The review recommended (a), holding the commit |
| F-16 a writer can destroy history | Part 1 answered by 12q (no protected window) and 12p.3 (never purge). Part 2 fixed: the 20 ms gap. Part 3 (byte cap) built: `docs/design-storage-fairness.md` |
| F-17 a wrong clock erases history | Answered by 12r, built in the core; and, since `date set`, closed in the program too: no clock is confirmed (section 5), tested by `a_clock_set_by_hand_years_ahead_drops_nothing` and the boot `x86-full-shell-tls-history` |
| F-18 a sequence number does not name a commit | Fixed in the protocol: generations, `LOST` (wrong generation, or a commit that is neither in the pool nor the unsaved one), the id on a durable commit. The core's `commit` still answers a number |
| F-19 a transaction's memory | Bounded: section 8. Range deletion as one entry is **not built** |
| F-20 one error fails the pool | Rule built: section 10. Parts 2 and 3 **not built** |
| F-21 what conflicts | Said: section 6. The conflict log no longer lets one client break another's transaction in its first 10 seconds: `docs/design-storage-fairness.md` |
| F-22 the core is called | Accepted for F3 and said (sections 1, 6); `READ` is capped at the buffer |
| F-23 one volume | Said: section 11 |
| F-24 to F-29 opening, the free table | **Not touched**: the core's opening rules, for the stage that has a disk |
| F-30 departures the format note lacked | The ones this stage touches are in the format note's section 12 (15 to 19). The rest **not done** |
| F-31 power-cut tests of the service's states | **Not done**: section 12 |

## 14. Questions for the owner

1. **The test cannot run until the kernel carries one more program.**
   *Answered (owner, 2026-12-17): 17 images.* `abi::boot::MAX_IMAGES` is 17
   and the test kernel carries `files`.
2. **Which clock counts as "confirmed".**
   *Answered (owner, 2026-12-17, 12v.2): keep what is built.* Only a clock
   set while the machine was running counts. A machine whose clock nobody
   sets keeps its versions until the disk fills. A firmware-vouched
   hardware clock would be an ABI change and is left for a later stage.
3. **A never-purge version should not pin other files' data.**
   *Answered (owner, 2026-12-17, 12v.3).* A kept version holds that file's
   data and nothing else. The code still keeps whole commits, so one
   never-purge version pins every other file's old data in that commit.
   The change is a format change with F2, before any real data, and it
   does not block this spike.
4. **"No history" can be set at any time.**
   *Answered (owner, 2026-12-17, 12v.4).* The interface must allow it on an
   existing file. F3 only allows it at creation. That is a gap, not the
   rule. Until per-file versions exist the implementation may copy the
   file. That copy is not in this spike.

## Eager version mapping extension

After the original F3 scope decision, the service gained two optional
operations. A client can use READ when an older server returns UNSUPPORTED.

* MAP_VERSION (25) takes an OPEN_AT file handle, zero, a byte offset and
  a length from 1 through 65536. Mapping requires MAP. Ordinary
  reads require READ independently. The
  service reads up to EOF into private storage, copies those bytes to fresh
  zeroed pages and moves a read-only capability into the caller's one-slot
  receive window. The first two answer words give the byte and page counts.
  A range with no bytes returns INVALID. No bytes go through the writable
  session buffer. The mapping is an independent copy of the historical data.
* UNMAP_VERSION (26) takes four zeros. It revokes the session's snapshot
  and all derived mappings. Closing or reaping the session does the same.
  A client must release its local slot with delete even after revocation.
  A second simultaneous snapshot returns FULL. A snapshot uses one extra
  service slot until release and one during transfer. The service reserves
  enough slots for remaining session tokens and OPEN replies.

The client library's `Session::version_mapping` returns a guard borrowing
the session. It copies data with recovery armed. Explicit release reports
errors, and dropping the guard makes a best-effort release. Closing through
the guard also closes the session. All three paths release the local slot.

This bounded copy does not implement the shared chunk cache or on-demand
faults. The file test checks the contents and padding, the one-map limit,
explicit revocation and close with a mapping outstanding.

## Demand mapping over the session buffer

The engine also accepts the following requests. These exercise FM1 with
copied pages. The caller requests a page explicitly and receives its bytes
in the existing buffer. There is no hardware fault endpoint, region
capability or writable alias of the service cache in this path.

| Request | Words in | Result |
|---|---|---|
| MAP (27) | file, mode, file offset, length | Session-local map number. Mode 0 requires a fixed version and mode 1 a live handle for a private map. Both require MAP rights and a nonempty, page-aligned range |
| MAP_PAGE (28) | map, 0, aligned offset, 0 | 4096 bytes, zero after EOF in the last page. A page wholly past EOF answers INVALID |
| MAP_STORE (29) | map, 0, offset, length | Copies bytes from the buffer into one private page. The range must fit in the file at first touch |
| WRITE_BACK (30) | map, 0, offset, length | Requires WRITE. Commits exactly the dirty bytes in that range together and answers byte count, 0, sequence, generation. DURABLE requests a checkpoint. No changes means sequence 0 |
| MAP_STAT (31) | map, 0, 0, 0 | Resident, dirty and locked page counts. No locking yet |
| UNMAP (32) | map, 0, 0, 0 | Drops the map and discards any private changes |

After MAP all offsets are bytes relative to the map. There are at most
HANDLES maps per session. Closing the session or recovering the pool drops
all of them. The first touch reads and verifies a filesystem chunk. A
private map retains that image even after a successful write-back. A
version map checks for dropped or withheld content again on a cache hit.
The session allows 512 KiB of chunk data and dirty tracking (a bit a
byte) combined.
When full it evicts the oldest fixed-version chunks first and answers
FULL if private chunks prevent the allocation. At the default chunk size
this holds four version chunks or three private chunks. There is no cache
sharing across maps yet. A failed write-back leaves changes available
for retry unless the pool itself had to be recovered. WRITE_BACK never
extends a truncated file.

### The private cache limit

This is intended behaviour. A private chunk, clean or dirty, is kept until
UNMAP or the end of the session, so private maps of one session can touch
only as much as the cache holds. MAP_PAGE or MAP_STORE that needs one more
chunk answers FULL; on these two requests FULL means only this. A fixed
version map gets the same answer when private chunks leave no room for its
chunk. The refused request changes no map and no file. Chunks already held
still serve reads and stores, and WRITE_BACK still works. WRITE_BACK frees
nothing: UNMAP of a private map frees its chunks, and discards changes not
written back. MAP itself succeeds on a range larger than the cache.

A clean private chunk is not evicted because nothing can promise to give the
same bytes again (`docs/filesystem.md` 12.4.3: from first touch the chunk is
the mapper's own):

* The head moves with any writer, and after the mapper's own WRITE_BACK the
  chunk need not equal any commit.
* The commit of the first touch does not last: a full pool drops old commits
  (12q), a `NO_HISTORY` file has none, the mark can be set later, and
  the mark can be cleared (`HISTORY` and `WRITE`).
* Comparing a version or a digest at reload finds a change but cannot undo it.
* The client's copy of a page is not an authority. The service cannot read
  it back, and MAP_PAGE must answer the same bytes if asked again.

One of these owner decisions would change this:

1. The private pages live in memory the client pays for, as 12.4.3 and
   12.4.11 design it, and the service stops holding them. No guarantee
   changes. It needs a transport where the client keeps the pages (the
   region and pager work), not copies over the session buffer.
2. A clean private page may be read again from the head. This weakens
   12.4.3: a touched page could then change until it is first written.
3. The core pins a chunk's blocks for as long as a map holds it, against
   `NO_HISTORY` and purging. This changes 12p and 12q and costs pool space.

Raising the 512 KiB only moves the limit.

The user library exposes these requests through
`Session::demand_mapping`. Its `serve_read` helper accepts a kernel fault
message for a fixed-version map starting at region page zero. It checks
the badge, read access and bounds, fills a caller-provided source frame,
maps it read-only and returns a retry message for the pager to send.
The caller owns the endpoint loop, source frame lifetime and region
teardown. The service cannot invalidate copies in that external source.
For private maps the client uses `page`, `store` and `write_back` directly.
