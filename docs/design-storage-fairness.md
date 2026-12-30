# One client cannot harm the others' files

Status: built. The fifth of the features approved on 2026-12-24. It closes the
review's F-16 part 3, the byte cap of F-13, and the conflict log of F-21
(`docs/review-filesystem-f3.md`). The format on the disk, the kernel's ABI and the
20 ms between checkpoints are as they were.

## 1. How much may be stored through a grant

Any client that could write could fill the pool, and the pool then drops the
oldest versions of everybody's files. Now whoever makes a grant may put a cap in
it: bits 32 to 62 of its badge are how many MiB may be stored through it
(`proto::capped`). 0, which every grant so far has, is any amount. A client cannot
change the badge of the capability it holds.

- **Counted: what the disk is given to store, not what is kept.** Writing the
  same block a hundred times, each time to the disk, counts a hundred times,
  because each may push a version out of history. Nothing is given back for a file
  removed.
- A commit counts the blocks of its content. The nodes of the trees are counted
  when a checkpoint has written them: all it wrote, but no more than the grant's own
  changes can have needed. That most is a path of each tree and a leaf of each for
  every item changed. A name is in one tree only, but counts as two leaves in either
  format: far apart in a large folder of long names, each can split a leaf or need a
  node above for itself. Objects
  that a transaction makes with one number after the other lie side by side, so they
  count twice their bytes and one leaf of each tree for each such run. Numbers are
  given out before the commit, so what another transaction makes in between ends the
  run: two transactions filled in turn hide nothing in each other. In a pool of format 2 also the places of all chunks of a
  changed file, which are copied for its version before. How many it really takes
  depends on where in the trees a change is, so it is not known earlier.
- **Until then a client is held to that most.** If what waits for the checkpoint may
  need more than the cap has left, the next commit answers `LATER`, and the
  checkpoint is made at the end of the 20 ms gap and not after 5 seconds. Then the
  commit fits or answers `NO_SPACE`, unless the same grant changed something else
  first. Requests of others that wait for a checkpoint are not delayed by this.
- What is changed again before the next checkpoint is counted once.
- A commit with nothing waiting may pass what is left, or nobody could use the last
  of a cap, but one that may need more than a whole cap answers `TOO_LARGE`. The work
  can be split. So about twice the cap is the most, and three times with removals.
  Measured with a cap of 2 MiB: single changes ended at 1.0 to 1.2 times, removals at
  2.1. A large transaction may be refused that would have fitted: 1 MiB allows about
  60 files changed in one (in format 2 half as many), or 30 small files made, and 16
  MiB about 500 made; more in a folder made with them. The worst found, with names
  spread over a folder of 30,000 long ones, was 2.05 times the cap, and 3.0 with
  removals.
- `user::files` asks again by itself on `LATER`, every 20 ms and for about a second.
  This is not the retry that `docs/design-restart.md` forbids (decision 6): there
  no answer came and the change may have been made, here the service answered that
  it did nothing.
- In a pool of format 2 a client cannot change a file at all if the places of its
  chunks, 512 bytes for each as if none were missing, are more than its cap.
- **A client may pay for nodes that others would have made it share.** In a pool of
  1,500 files, one that writes a byte every 20 ms beside a client that asks for a
  checkpoint each time used up 2 MiB after 63 writes; alone, with a checkpoint every
  5 seconds, after 14,633. The other way, sharing the nodes out, let one client hide
  its changes among another's: 7 times the cap.
- Taking away also makes new nodes. So that a client at its cap can still remove
  files, it has as much again as its cap for changes that do only that. Cutting a
  file is one of them at the end of a chunk or to nothing; elsewhere the last chunk
  is written anew.
- The count is of the grant, over all its sessions. A commit that would pass the
  cap answers `NO_SPACE` and stores nothing; a transaction is aborted by that.

**The count is in memory.** It starts again at 0 when the file service does, by a
reboot or a restart. To outlast that it would have to be on the disk, which is a
change of the format and the owner's to decide. What it bounds is a program that
goes wrong or bad while it runs.

## 2. Whose transaction conflicts

To say `CONFLICT` the pool remembers which keys changed. It remembered the last
65,536 and called every older transaction a conflict, so one busy client could
make all long transactions of the others fail, for ever.

- Each key is now remembered once, with the last commit that changed it and the
  grant it was made through. Attributes and content are not remembered beside
  their file's record, which changes with them. So a file written again and again
  takes one place, and one of any size is removed with two.
- A grant may have 8,192 keys in the log that another client's open transaction
  could still need, over all its sessions. Before a commit would pass that, what no
  transaction needs is forgotten, then what only the client's own transactions
  need. If that is not enough the commit answers `FULL`, and nothing has changed:
  the transaction stays open and can be tried again.
- The file service's heap is bounded, so the log is 4 MiB, and what grants may
  have in it that a kept transaction could still need is bounded in bytes too.
  Past a bound the commit answers `FULL`, stays open, and is taken once that
  transaction is no longer kept, at most 10 s. The bounds apply once the log
  holds 1 MiB, and always leave what a kept transaction needs inside the 7/8 of
  the log that is never dropped:
  - A grant that has a session and was there before the oldest kept
    transaction is sure of 256 KiB: about 1,090 files with short names, made
    one at a time.
  - All other grants, those without a session and those that came since, have
    one such part among them.
  - What a grant needs above its part comes from 1 MiB that all share, and one
    grant never has more than 640 KiB: 5,120 keys with names of up to 23 bytes,
    4,096 of up to 55, or 1,077 of 255.

  Where no transaction is kept, a commit is taken whatever its size. Less than
  without a bound in memory: single creations beside another's transaction are
  sure up to about 1,090 and not 4,096, and of several transactions of the most
  items beside a kept one the fourth gets `FULL`. A grant that first changes
  something while others flood has no sure part until the flood's transactions
  are no longer kept.
- So a client that changes more than 8,192 keys beside its own open transaction
  can make that transaction conflict. Before, it took 65,536 changes.
- **Clients with the same grant are not protected from each other here:** when one
  has used the share up, the others are refused too. Root gives its file clients one
  grant today; when there is more than one of them that needs this, each must get a
  number of its own.
- The share is the grant's, so closing a session and opening another gives no new
  one, and a client of another grant does not begin with what the last one in its place
  used. The
  log holds eight shares. With more than eight grants changing thousands of files
  within the same 10 seconds it could still overflow, and then old transactions
  conflict as before.
- **This protects a transaction for its first 10 seconds.** After that it can be
  made to conflict again, as before, until it is aborted at 30. Without that
  limit a client that always holds a transaction open would hold every other one
  to 8,192 keys in 30 seconds, which is the same harm the other way round. With it
  the bound is about 800 keys a second, for as long as somebody holds one.

A conflict is never missed for want of memory: whatever is forgotten that a
transaction might need makes that transaction conflict.

## 3. Not here

- What a handle from `CREATE` may do (the other half of F-13).
- A bound on the log in bytes: with the longest names, eight full shares are about
  20 MiB, as the log was before. One client alone now makes about 3 MiB of it.
- Fair shares of the service's time, of the eight sessions, or of the pool
  between grants with no cap.
- Only a test program has a grant with a cap yet (`filegreedy`). The shell is the
  only client beside the tests, and it is the user's own.

## 4. Tests

- `fs/src/conflict.rs`: random clients beside a log that forgets nothing. No
  conflict is missed, and no protected transaction conflicts for want of room.
- `files/tests/fairness.rs`: a greedy client and a normal one, for both parts; what
  is counted beside what the pool lost; the ways round the cap; a file of more
  chunks than the log has places; and the idle client that tries to hold the others
  up.
