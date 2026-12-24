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
  when a checkpoint has written them, and shared among the grants whose changes
  were in it, by how many files and names each changed. How many nodes a change
  takes depends on where in the trees it is, so it is not known before. A first
  version estimated it, and the review stored 57 times a cap with changes chosen to
  be far apart.
- What is changed again before the next checkpoint is counted once.
- So a client can pass its cap by what it changes between two checkpoints.
  Measured with a cap of 2 MiB: small writes, and making and removing files, ended
  at 1.0 to 1.1 times the cap, and transactions of 250 files spread over 20,000 at
  1.5 times.
- When several clients write at once the shares are fair only on average: one with
  few changes far apart pays less than it causes, and the others more.
- Taking away also makes new nodes. So that a client at its cap can still remove
  files, or cut one, it has as much again as its cap for changes that do only that.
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
- No grant in the system has a cap yet. The shell is the only client beside the
  tests, and it is the user's own.

## 4. Tests

- `fs/src/conflict.rs`: random clients beside a log that forgets nothing. No
  conflict is missed, and no protected transaction conflicts for want of room.
- `files/tests/fairness.rs`: a greedy client and a normal one, for both parts; what
  is counted beside what the pool lost; the ways round the cap; a file of more
  chunks than the log has places; and the idle client that tries to hold the others
  up.
