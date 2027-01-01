# Showing and undoing what a run changed

After a program that was handed something with `--write` has ended, the shell
says what changed in what it was handed, `changes RUN` lists it, and `undo RUN`
puts it back. This is undo and not a trial: the program's changes are real while
it runs, and what it sent over the network or copied elsewhere cannot be undone.

## 1. What exists

- Every checkpoint is a kept commit; `SYNC` answers its number. `OPEN_AT` gives
  a read-only handle to a folder as it was in one (`files/src/service.rs:2019`),
  with `HISTORY`.
- `Fs::diff` compares two whole commits and holds every change in memory
  (`fs/src/history.rs:693`): not usable for one folder in the service.
  `versions`, `PAST` and `GONE` are by path or by name
  (`files/src/service.rs:464`, `:549`), and none says which object a name holds
  now, so renames cannot be told from a removal and a new file.
- A handed folder is one derived grant (`files/src/service.rs:1972`,
  `user/src/bin/shell.rs:1601`), which never carries `HISTORY`. It is taken away
  after the program ended (`user/src/bin/shell.rs:972`).
- `restore` brings one file back by writing it again beside itself and renaming
  over (`user/src/bin/shell/storage/past.rs:300`). The core cannot share blocks
  with an old commit (`docs/filesystem.md` 6.2).
- No commit says who made a change.

## 2. The protocol

Nothing of the disk format or of the kernel changes. In the file service:

1. **`COMPARE` (op 40).** `(folder, commit a, commit b or 0 for now, bytes)`.
   The buffer: a path as it was in `a`, a path as it is in `b` (either may be
   absent), and the name to start after. One folder's names, not those below:
   the two listings are merged in byte order, and an entry is answered for each
   name whose object or change stamp differs, and for each name that is a folder
   on either side. Each entry gives, for each side, object, size, change stamp,
   kind and marks. The answer also names the two folders' object numbers and
   the last name looked at. Needs `HISTORY`, `LIST` and `LOOKUP` on a handle not
   fixed at a commit: a derived grant has no `HISTORY`, so a program never gets
   it, and it says nothing `OPEN_AT`, `LIST` and `STAT` would not.
   **Work per request:** 256 names and the service's `list_reads` device reads
   at most, then `more`. The client walks the tree.
2. **Who else wrote.** For a derived grant with a changing right, the service
   keeps a fixed filter of 2 KiB (a Bloom filter). Every change made through
   **any other grant** adds the keys of what it changed: (folder, name) for
   `CREATE`, `REMOVE`, both ends of `RENAME`; the object for `WRITE`, `APPEND`,
   `TRUNCATE`, `SET_NEVER_PURGE`, `WRITE_BACK`. A key is added when the request
   is made, whether or not it succeeds or commits. `UNDERIVE` answers the filter
   in the buffer. A filter can say "yes" for a key never added, never "no" for
   one that was: so the shell says "may have", and never claims that a change
   is the program's when something else touched it.
3. `DERIVE` with word `a` = 1 makes a **watch**: a grant nobody is given, whose
   filter is of changes by every grant but **its maker's**. `undo` uses it.

Why in the service: it alone sees every writer (other programs, the shell,
programs the root task started). The shell knowing its own writes and jobs would
not be always true.

## 3. A run

- **Before** the program starts, after `DERIVE`: if any handed path is to be
  written, `SYNC`, giving commit `b`.
- **After** it ended, however it ended (exit, fault, `end`), and after the sweep
  of its hidden files: `SYNC` giving `e`, then `UNDERIVE` giving the filter. In
  that order, so that a writer in between is in the filter.
- The shell remembers the run only if `b` and `e` differ in what was handed: its
  number (the job's), name, `b`, `e`, the write paths and the filter. Eight runs,
  in memory; the oldest goes. A restart forgets them all.
- It then says one line, for example
  `changed 4 files in invoices: 3 renamed, 1 removed (run 12; `changes 12` lists them, `undo 12` puts them back)`.
  Where the filter holds one of the changes: `something else wrote there too:
  not all of this may be its doing`. A run that changed nothing says nothing.
- If the file service was lost or restarted, the filter is gone: the run is
  remembered as "who else wrote is not known". If `b` or `e` could not be had,
  it is said that the run's changes were not recorded.
- The paths are compared **by name**. If a handed folder is not the same object
  at that name in `b`, `e` and now (someone renamed or removed it), that is said
  and nothing of it is listed or undone.

`changes [RUN]` compares again and lists one line a change: made, removed,
changed, renamed (the same object at another name), and folders. It holds 512;
past that it says how many more there are.

## 4. Undo

`undo [RUN]`, without a number the latest remembered run, which it names. It
first checks that `b` and `e` can still be opened (history may have been given
up to make room), and that there is room to write the old contents without
giving up history; if not, it says so and changes nothing. It shows what it will
do and asks for `yes`. `restore` does not ask, but it changes the one file that
was named; `undo` changes files nobody named.

The rule: **a change is put back only if what it left is still there, untouched,
and nothing else may have made it.** "Untouched" is: comparing `e` with now, the
same object at the same name with no later change stamp.

| The run | Undo | Left alone and named |
|---|---|---|
| changed or replaced a file | writes the content of `b` again, as `restore` does | changed since; or may also be another's |
| removed a file | writes it again from `b` | something is at the name now |
| made a file | removes it | changed since |
| renamed or moved | renames it back (no copy) | changed, moved again since, or the old name is taken |
| made a folder | removes it if empty by then | it holds other things |
| removed a folder | makes it again, then its files | something else is at the name |
| any | | a kept file (`keep off` first); a file that keeps no versions |

- A file changed after it was renamed is left where it is: moving it would not
  lose the edit, but it is later work on that file.
- A rename that cannot be made (two names exchanged) is put back by writing both
  contents again.
- **Safe to stop.** Each file is one durable transaction, which looks again at
  what it replaces: a power cut, a full disk or Ctrl-C leaves each file whole,
  either as the run left it or as it was before. What is left can be undone by
  the same command; what is already back is not counted as "changed since". The
  whole is not one transaction: 2 MiB a transaction is too little for content.
- **Undo is a new change.** History is not rewritten, and the undo is remembered
  as a run of its own (with a watch, section 2), so it can be undone.

## 5. What is said in help

`changes [run]` and `undo [run]`, with: "undo, not a trial: what a program sent
over the network or copied elsewhere stays. Runs are remembered until the next
start."

## 6. Tests

- Host, `files`: `COMPARE` (every kind of difference, paging, the work bound,
  refused without `HISTORY` and to a derived grant); the filter (own writes not
  in it, every changing request of another in it, a watch).
- Host, the walk and the plan against the real service: every row of the table,
  later edits, a stopped undo taken up again, undo of the undo. The logic is in
  `files/src/undo.rs`, which the shell drives.
- One boot machine: a test program renames, changes, removes and creates; the
  shell edits one file; `undo`; a restart; the pool's files are checked from the
  host.

## 7. Left out

- **Remembering over a restart**: the shell would save each record (`b`, `e`,
  paths, filter) in `.nacre`, and would need a way to pin `b` and `e` or accept
  that they are given up. Not built.
- Folders on a stick (read only there), `--output` (one file, which `versions`
  has), single changes picked out of a run, and a run that is still going.
- A change of marks alone (`keep`) is not undone.
