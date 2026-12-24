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

- **Counted: what is stored, not what is kept.** Writing the same block a
  hundred times counts a hundred times, because each may push a version out of
  history. Nothing is given back for a file removed.
- A commit counts the blocks of its content, its other items, and one block for
  the tree. So a byte at a time is no way round it.
- A change that only takes away counts nothing: a client at its cap can still
  remove files.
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
  session that made it. A file written again and again takes one place.
- A session may have 8,192 keys in the log that another's open transaction could
  still need. Before a commit would pass that, what no transaction needs is
  forgotten, then what only the session's own transactions need. If that is not
  enough the commit answers `FULL`. Its transaction stays open and can be tried
  again.
- **This protects a transaction for its first 10 seconds.** After that it can be
  made to conflict again, as before, until it is aborted at 30. Without that
  limit a client that always holds a transaction open would hold every other one
  to 8,192 keys in 30 seconds, which is the same harm the other way round. With it
  the bound is about 800 keys a second, for as long as somebody holds one.

A conflict is never missed for want of memory: whatever is forgotten that a
transaction might need makes that transaction conflict.

## 3. Not here

- What a handle from `CREATE` may do (the other half of F-13).
- Fair shares of the service's time, of the eight sessions, or of the pool
  between grants with no cap.
- No grant in the system has a cap yet. The shell is the only client beside the
  tests, and it is the user's own.

## 4. Tests

- `fs/src/conflict.rs`: random clients beside a log that forgets nothing. No
  conflict is missed, and no protected transaction conflicts for want of room.
- `files/tests/fairness.rs`: a greedy client and a normal one, for both parts, and
  the idle client that tries to hold the others up.
