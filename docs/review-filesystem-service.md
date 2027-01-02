# A hostile read of the file service, stage F3

2026-12-17. Read against `master` at `8fc1ed6`, by a reader who did not write
`docs/filesystem-service.md` (the "note") or the service. The note was a
proposal at this read. This read does not accept it. Where the note
and `docs/filesystem.md` differ, the note is what F3 builds.

Read for it: the note whole; `docs/review-2026-12-15.md` 12v; the crate
`files` (`proto.rs`, `service.rs`, `files/tests/service.rs`); the program
`user/src/bin/files.rs` and the client `user/src/files.rs`; the rights,
rename, history and commit paths in `fs` that the note says are fixed; the
root task's start of the service (`user/src/bin/root.rs`). The engine's
tests were run again this day: `cargo test -p nacre-files`, 9 passed. The
full host suite was not. The QEMU matrix was not run again.

"Read" means it follows from the code named. Nothing below is from a
throwaway test.

S-1 and S-4 were fixed in the commit that adds this document. S-2 and S-3
were corrected in the notes. The operation that sets "no history" on an
existing file is not built, and per-file versions stay with F2. S-5 is
fixed in the commit that accepts the note: a device error fails the pool.
The note was accepted that day (`docs/filesystem-service.md`).

Findings are **S-1** to **S-5**. Severities are the note's own: high is
data, secrecy or the service's life once more than one program uses it;
medium is a rule that cannot be implemented as written, or a promise the
code does not keep; low is an error of record, or a gap with a small
effect.

## What the note's "fixed" claims got right

Checked in the code, and still true:

- **F-1, F-4.** The service allocates each session's buffer from its own
  budget, revokes derived capabilities and clears the buffer before a place
  is given out again, and copies a request's bytes in once, with
  `user::guarded`, before it looks at them and before it waits out the
  checkpoint gap. The client touches that buffer only through `user::guarded`
  and on `Lost` drops the session. The service does not use the `ring` crate.
- **F-2, F-3.** One thread, one `RECEIVE`, no doorbell. The root task gives
  the service a budget of 6144 pages. The program reserves a 12 MiB heap as
  one object.
- **F-9.** A rename across two directories is refused unless the source
  handle's rights include the target's (`fs::ops::rename`).
- **F-12.** `COMMITS` and `RETAIN` require a handle of the volume's root
  folder, not fixed at a commit, with `ADMIN`.
- **F-14, F-15.** A request on a handle whose object is gone answers
  `REMOVED`. A handle fixed at a commit the pool no longer has answers
  `DROPPED`, not `CORRUPT`. `OPEN_AT` of a removed file still reaches its
  history, and that path checks `HISTORY`.
- **Grants.** A badge of 0, or one with the session bit set, opens nothing.
  A session's badge is bit 63, a counter and the place, and a request is
  served only when the whole badge matches an open session. Rights on a
  derived handle are the intersection, never a superset.
- **The marks that exist.** `SET_NEVER_PURGE` sets with `WRITE` and clears
  with `ADMIN`. A file created with `NO_HISTORY` answers `NO_HISTORY` for
  an older read.

These stay as the note says they are, and are not filed again: **F-7**
(export and attach), **F-13** (a new handle inherits the folder's rights
whole; no byte cap), **F-16** part 3 (any writer can fill the pool),
**F-19** (a removal is one item a chunk; the 4 MiB pool is what bounds it),
**F-20** parts 2 and 3, **F-21** (the conflict log forgets after 65,536
keys, `fs::LOG_KEYS`), **F-31**. S-1 is what the note relies on to bound
F-21, and that bound does not hold.

## S-1. Periodic work runs only when no request is waiting (High)

*Evidence.* `user/src/bin/files.rs`, the serve loop: `tick` and `reap` run
only in the `TimedOut` arm of `RECEIVE`. `Service::request` does not abort
old transactions, checkpoint, or retain. `Service::next_deadline` is never
sooner than 10 ms from now, so a `RECEIVE` returns a waiting request, and
does not time out, whenever a client calls again inside that window.
`files/tests/service.rs` does call `tick` itself, which is why
`transactions` and `checkpoints_by_the_clock` pass.

*Effect.* One client that calls faster than every 10 ms, which a tight loop
does, suspends everything the note schedules on the clock:

- A transaction is not aborted at 30 seconds. The note's bound on F-21 is
  this age: a client that holds a transaction open, and polls it, keeps
  every other client's older transaction exposed to the conflict log for as
  long as the service runs.
- A change made without `DURABLE` is not checkpointed within 5 seconds. It
  is checkpointed when the service is next idle for 10 ms, or when some
  client asks for a durable change.
- The 60 second retention pass does not run. Dropping to make room, inside
  a commit, still does: that path is the core's, not `tick`.
- A client that has ended is not reaped until that same idle gap, except
  that an `OPEN` while every place is taken does reap first. A dead session
  keeps its place through a busy period.

*Fix.* Run `tick` and `reap` at the start of every iteration of the serve
loop, with the clock read then, and keep the `RECEIVE` deadline for when
the queue is empty. Add a test that a transaction opened at time T is
aborted by a later request at T + 30 s with no call to `tick` from the
test. The engine's `tick` is the right work; `request` has to call it,
because a test of the engine never enters the program's loop.

*Fixed.* `Service::request` calls `tick` before the operation. The serve
loop ticks and reaps before it waits, and a timeout only goes around again.
`transactions` commits a 30-second-old transaction with no call to `tick`
and gets `ABORTED`. `checkpoints_by_the_clock` checkpoints by a later
`INFO`, the same way. The burst that grows a transaction to its byte limit
holds the clock still, so those writes are not thirty seconds.

## S-2. The note still asks questions the owner has answered (Medium)

*Evidence.* At the time of the read, `docs/review-2026-12-15.md` 12v items
3 and 4 against the note's section 5.1 and section 14, questions 3 and 4.

Item 4: "no history" can be set on an existing file at any time. The
implementation may copy until per-file versions exist. The F3 limit "only
at creation" is a gap, not the rule. The note then said the mark is fixed
when the file is made, and question 4 recommended keeping that.
`FileFlags::NO_HISTORY` and `create_file_flagged` say the same. The
protocol has `SET_NEVER_PURGE` and no operation that sets `NO_HISTORY`
later.

Item 3: a kept version of a file should hold that file's data and nothing
else. The owner does not want a never-purge version to pin other files'
old data. Timing is with the F2 format work, and it does not block this
spike. Question 3 then recommended accepting the pinning. The code still
does it: a never-purge version keeps the whole commit.

Questions 1 and 2 of the note are answered in 12v as well. The note recorded
the image limit and not the other three, so a reader of the note alone
would have accepted two rules the owner has rejected.

*Effect.* The spike matches the note and not 12v. That is the gap 12v
already names for "no history", and the deferred format change for
versions. Leaving the questions open in the proposal is how the wrong rule
gets built again.

*Fix.* In the note, replace questions 2, 3 and 4 with the answers in 12v.
Add the operation that sets `NO_HISTORY` on an existing file, done by
copying if that is what the format allows today, and test that an older
commit then answers `NO_HISTORY`. Do not treat per-file versions as part of
this spike.

*Record corrected.* Section 5.1 and section 14 now say what 12v says. The
operation is not built.

## S-3. Section 12 said the service had not run on a machine (Low)

*Evidence.* At the time of the read, the note's section 12 and
`docs/filesystem.md` said the service had not run on a machine, and that
the token's `TIMED_OUT` and `GONE` answers were untested. GitHub Actions
run 49991334200
(`workflow_dispatch`, commit `e493254`, the `f3-1` tree that this merge
contains) completed with conclusion `success`. The matrix script requires
the `filetest:` lines, including the client destroyed mid-write and the
caller whose deadline passed while it was served. The note's status line
now names that run.

That run is not this commit. `8fc1ed6` adds the 12v record and the merge.
The destroyed client in the test is inside `WRITE` when its budget goes, so
the path that ran is "the answer found nobody", which closes the session in
the serve loop. A client that ends between requests, which is the token
probe (`ended`: a `SEND` with deadline 0), is still not what that test
does. Section 12 was right about the probe and wrong about "has not run".

*Fix.* In section 12 and in `docs/filesystem.md`, say where the service has
run (`e493254`, run 49991334200). Leave the token probe as not tested until
a test ends a client that is not being served and shows the place given
back.

*Fixed.* Both notes now name that run. The token probe is still untested.

## S-4. `SYNC` does not look at the commit it is given (Low)

*Evidence.* The note, section 6: `SYNC (generation, commit)` answers `OK`,
or `LOST` if the generation is not the service's, because a commit number
only names a commit inside one opening of the pool. `Service::run` for
`SYNC` returns `LOST` when the generation word is neither 0 nor the
service's, then checkpoints. The commit word is not read.

*Effect.* `SYNC` of the current generation and a commit number from before
a reopen answers `OK`. The words it returns are the head and the
generation, so a client that checks those is not misled. A client that
treats `OK` as "the commit I named is in this generation" is wrong. The
engine test that expects `LOST` passes the old generation, which is the
path that works.

*Fix.* When the commit word is not 0, answer `LOST` unless that commit is
in the pool now. Keep `(0, 0)` as "everything so far".

*Fixed.* A commit the pool has, or the unsaved one this checkpoint will
write, is kept. Any other non-zero commit word in the current generation
is `LOST` (`transactions`). `(0, 0)` still checkpoints. The unsaved case is
what an atomic write names, and it is the commit `SYNC` exists to make
durable.

## S-5. A device error on a read is answered `CORRUPT` (Low)

*Evidence.* `status_of` maps `Error::Device`, `Error::Corrupt` and
`Error::Mismatch` to `CORRUPT`. `mutate` fails the pool when a change to
the head fails, and `request` then answers `FAILED` and opens the pool
again. A read does not go through `mutate`. A device error from a read is
returned as `CORRUPT`, and the pool stays up.

*Effect.* On the RAM disk a read does not fail unless the device is told
to. When one does, the client is told the bytes were damaged, and the
service keeps serving. The note's rule is that a hash failure is `CORRUPT`
and the pool goes on, and that a failed device is the section 10 path.

*Fix.* Map `Error::Device` to `FAILED` and take the section 10 path, or
say in the note that a failed read of the device is `CORRUPT` and the pool
continues. The two should be the same sentence.

*Fixed.* A device error fails the pool. The request answers `FAILED` and
the pool is opened again, as a failed write is. A hash failure stays
`CORRUPT` and the pool goes on (`a_read_meets_a_failed_device`).

*Narrowed, 2027-01-02.* For a block that does not read, on a device that
answers, it is the other of the two fixes: `CORRUPT`, and the pool goes on.
On a real drive one bad block of one file had every client's transactions
aborted and what was not yet durable lost each time it was read, and the
second time left the pool read-only. A device that does not answer, and
every failed write, still takes the section 10 path.

## Not filed

- A `DURABLE` bit on an operation that makes no checkpoint still holds the
  only thread for the gap. The note says to hold "anything with `DURABLE`".
  The stall is bounded by 20 ms a request. A client with no write right can
  impose it. It matches the note as written.
- `LIST` stores a name's length in one byte. `NAME_MAX` is 255, so the
  length fits.
- Dropping a `Txn`, which is what an idle eviction, a close and an aged-out
  transaction do, does not commit it. Nothing of it reaches the volume.
- If the 12 MiB reservation fails, the program prints and continues, and
  the heap then grows an object at a time, which is the slot use section 9
  exists to avoid. The budget is sized for the reservation, so this is the
  failure of that sizing, not a second design.
- The token a client can forge, one whose receiving end it does not hold,
  hides that client's death. The note says so. The idle rule and a full
  table are the backstops, and S-1 is when the idle rule waits.
