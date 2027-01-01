# Showing and undoing what a run changed

After a program that was handed something with `--write` has ended, the shell
says what changed in what it was handed, `changes RUN` lists it, and `undo RUN`
puts it back. This is undo and not a trial: the program's changes are real while
it runs, and what it sent over the network or copied elsewhere cannot be undone.

## 1. What exists

- Every checkpoint is a kept commit; `SYNC` answers its number and the pool's
  generation. A number names a commit only within one generation
  (`files/src/service.rs:2111`). `OPEN_AT` gives a read-only handle to a folder
  as it was (`:2019`), with `HISTORY`.
- `Fs::diff` holds every change of the whole volume in memory
  (`fs/src/history.rs:693`): not usable for one folder in the service. `PAST`
  and `GONE` are by path or name (`service.rs:464`, `:549`), and nothing says
  which object a name holds now.
- A handed folder is one derived grant (`service.rs:1972`,
  `user/src/bin/shell.rs:1601`) with no `HISTORY`, taken away after the program
  ended (`shell.rs:972`).
- `restore` writes one file's old content again beside it and renames over
  (`user/src/bin/shell/storage/past.rs:300`).
- No commit says who made a change.

## 2. The protocol

Nothing of the disk format or of the kernel changes. In the file service:

1. **`COMPARE` (op 41; 40 is `QUIESCE`, PR #331).** One folder in commit `a`
   against one in commit `b`, or as it is now. The two listings are merged by
   name; an entry is answered for each name whose object or change stamp
   differs and for each folder. Per side: object, size, change stamp, creation
   stamp, kind, marks; and the two folders' object numbers. With `ONLY`, one
   name is answered whether or not it differs; with a transaction, "now" is
   read in it, so that a commit fails with `CONFLICT` if the name changed.
   Needs `HISTORY`, `LIST` and `LOOKUP`: a derived grant has no `HISTORY`, and it
   says nothing `OPEN_AT`, `LIST` and `STAT` would not. **128 names** and the
   service's `list_reads` device reads a request, then `more`.
2. **Who else wrote.** For a derived grant with a changing right the service
   keeps a 2 KiB Bloom filter. Every change through **any other grant** adds:
   for `CREATE`, `REMOVE` and each end of `RENAME`, the key of (folder, name)
   *and of the object*; for `WRITE`, `APPEND`, `TRUNCATE`, `SET_NEVER_PURGE`,
   `MAP_STORE`, `WRITE_BACK`, of the object. Noted whether or not it succeeds.
   A transaction keeps its own keys from its first change, whether or not any
   filter exists yet, and adds them to every filter but its own grant's when
   `COMMIT` is asked for, whether or not it succeeds, so one begun before
   `DERIVE` and committed during the run does not escape. `UNDERIVE`
   answers the filter. A filter says "yes" for keys never added, never "no" for
   one that was: the shell says "may have". A `REMOVE` or `RENAME` through a
   handle without `REMOVE` adds nothing: it is refused. What remains: a grant
   with `REMOVE` and without `LOOKUP` fills the filter by a request that names
   nothing it can be shown, which is the safe side.
3. `DERIVE` with `a` = 1 makes a **watch**, whose filter is of every change but
   those of **the session that asked**. `undo` writes through that one session.
   Any other writer, of the same grant or not, is noted.

Why in the service: it alone sees every writer (other programs, the shell,
what the root task started).

## 3. A run

- **Before** the program starts, after `DERIVE`: if a handed path is to be
  written, `SYNC`: commit `b`.
- **After** it ended, however it ended, and after the sweep of its hidden files:
  `SYNC`: `e`, then `UNDERIVE`: the filter. A writer in between is in the
  filter, and its change is later than `e`.
- The shell remembers, **the last eight** runs that changed something, in
  memory: the job's number, name, `b`, `e`, the generation, the write paths, the
  filter.
- **Who else wrote is not known** when `UNDERIVE` did not answer with the filter
  (a lost answer, `NOT_FOUND` on a second try, a restarted service). Such a run
  is listed, never undone.
- **The generation** of `b`, of `e` and of every later answer must be the same.
  Otherwise the numbers may name other commits: the run is neither listed nor
  undone.
- The line: `changed 4 files in invoices: 3 renamed, 1 removed (run 12; ...)`.
  Where the filter holds one: `something else may have written there too`. With
  the filter so full that it says yes to anything: `too much else was written
  meanwhile to tell who wrote what`.
- Comparing at the end stops at Ctrl-C or after 20,000 names and says `not all
  was looked at; changes 12`.

### The comparison

The walk goes folder by folder over the handed paths. A handed *file* is its
parent folder with `ONLY` its name. Hidden temporary names are neither listed
nor undone. If a handed folder is not the same object at its name in `b`, `e`
and now, that is said and nothing of it is undone.

Files and folders are told apart by object and creation stamp, and a place by
**the object of its folder and its name**, not by its path. Folders are paired by
object: the contents of `H` are compared with those of the same object in `b`,
wherever it was, so a renamed folder is one rename and the files in it are not.
Only a folder with no partner is walked as made or removed.

- the same place and object, another stamp: **changed**;
- an object **created at or before `b`** at another folder or name:
  **renamed or moved** from where it was among the handed folders, and also
  changed if its stamp differs. If it was nowhere among them it was **moved in**
  from elsewhere, and is never removed;
- an object that was at a name in `b`, is nowhere now: **removed** (also when
  another took its name: `mv a b` is `a` renamed to `b` and the old `b`
  removed);
- an object **created after `b`**: **made**. Made at a name whose old object is
  removed: **replaced** (a save by writing anew and renaming over).

Telling "removed" from "renamed" needs the arrivals first, so the walk takes two
passes. Memory: only renames, moves and objects moved in are held (1,024, to fit the shell's heap; with
more, `undo` refuses and says why). Everything else is handled as the walk passes
it, so `undo` does all changes however many, and `changes` prints the first 200
and counts the rest.

## 4. Undo

`undo [RUN]`, without a number the latest remembered run, which it names. First:
`b` and `e` can be opened, the generation is theirs, who else wrote is known,
the renames fit, and there is room to write the old contents; else it says so
and changes nothing. It shows what it will do, removals first and by name, and
what it will leave and why, and asks; only `yes` is yes. `restore` does not ask,
but it changes the one file that was named.

**A change is put back only if what it left is still there, untouched, and no
one else may have touched any name or object of it.** "Untouched": the same
object with the same stamp as in `e`. Left alone and named otherwise, also: a
kept file (`keep off` first); a file that keeps no versions; a removal of a file
too large to remove in one transaction.

**Bring back before removing**: a program that "moved" `a` by copying it to `c`
and removing `a` must never leave a person with neither. Order, and what each
does:

1. **Removed folders** are made again, parents first.
2. **Renames and moves** are renamed back, no copy, in whatever order frees the
   old names (so `a`→`b`→`c` works). A made file that holds a needed name is
   removed here, and only such a one, and only where `e` had it: one renamed
   there since stays. A folder is moved back only if nothing in it was changed
   since `e` **by anyone but this undo**; what is already back does not count.
   Files that exchanged names (a ring of any length) are renamed in **one
   transaction**, through hidden names, so a stop leaves all or none; a file
   waiting for anything that does not itself wait is left, and so are folders in
   a ring.
3. **Changed** files (also after their move back), **replaced** and **removed**
   files get the content of `b`. A file that keeps no versions is not replaced.
   Each is written in the shell's own folder, `.nacre/undo-<object>`, and
   renamed into its place in the transaction that removes what it replaces: a
   machine that stops leaves nothing half written among the person's files. What
   it leaves in `.nacre` is removed when the next undo begins.
4. **Made files** are removed, last, and **none if any rename back or content
   of steps 1 to 3 was left**, whatever the reason.
5. **Made folders** are removed, deepest first, only if empty by then.

- **Each step looks and acts in one transaction** (`COMPARE` with `ONLY` in it,
  which reads the name and the object's record and nothing else of the folder),
  so a save made after the list was shown is not overwritten: `CONFLICT` is
  "left alone".
- **Already back** is not "changed since": the name holds what `b` held, the
  same object and stamp, or (a file written again, which is a new object) the
  same content. **Any folder at the name of a removed folder** counts as back,
  and its files go into it.
- **Ctrl-C and a full disk** leave each file whole, as the run left it or as it
  was; `undo` again does the rest. **After a power cut** each file is whole but
  the runs are forgotten: the rest is brought back with `restore`.
- **History can be given up during the undo** (writing makes room): a step that
  finds `b` gone says so and stops.
- **Undo is a new change**, and is remembered as a run of its own (with a
  watch), so it can be undone. All its writing is done through the one session
  that made the watch (not `Incoming`, which opens its own); if that session is
  lost, who else wrote is not known. Only the shell holds a watch's capability,
  and takes it away at the end: meanwhile it is one of the 16 derived grants.

## 5. What is said in help

`changes [run]` and `undo [run]`, with: "undo, not a trial: what a program sent
over the network or copied elsewhere stays. The last eight runs are remembered,
until the next start."

## 6. Tests

- Host, `files`: `COMPARE` (each difference, paging, the work bound, refused
  without `HISTORY` and to a derived grant); the filter: own writes not in it;
  each changing request of another grant; **a file moved in and renamed by the
  program**; **a transaction open at `DERIVE`**; a watch and another session of
  the maker's grant.
- Host, the walk and undo against the real service (`files/src/undo.rs`, which
  the shell drives): each rule above, a save between plan and step, a changed
  generation, not knowing who wrote, many changes, chains and exchanges, a
  renamed folder with a file made in it, a stopped undo taken up again (also
  after the folders were made), copy-and-remove on a full disk, undo of the
  undo.
- One boot machine: a test program renames, changes, removes and creates; the
  shell edits one file; `undo`; a restart; the files are checked from the host.

## 7. Left out

- **Remembering over a restart**: the records would be saved in `.nacre`, with a
  way to pin `b` and `e`, and a generation that says they are the same commits.
- Folders on a stick, `--output` (one file, which `versions` has), picking
  single changes out of a run, a run still going, a change of marks alone.
