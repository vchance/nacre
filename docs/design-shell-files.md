# Files in the shell

Status: built. The third of the features approved on 2026-12-24.

## 1. What it does

The kernel `full` (x86-64, `cargo x86-full`; the former `shell-files`,
`docs/design-one-kernel.md` 8.1) starts the console, the virtio-blk
driver, the storage manager, the file service on the data partition, and the
shell. The shell has six commands more:

| Command | Does |
|---|---|
| `files [folder]` | the names in a folder, with sizes; a folder's name ends in `/` |
| `show <file>` | what is in it; Ctrl-C stops it, as it stops `files` |
| `write <file> <text>` | the file holds that one line, whether it was there or not |
| `remove <file>` | removes a file, or an empty folder |
| `folder <path>` | makes one folder; the one it goes in must be there |
| `rename <old> <new>` | gives a file or a folder another name or place |

`list` was taken: it lists programs.

**Paths.** Names are joined by `/`; one at the start or the end is dropped, and an
empty name (`a//b`), `.` and `..` are refused. A name with a blank goes in double
quotes, in every command that takes one, `write` included. The quotes go around
the whole path (`"my things/notes"`), a `/` at its end too (`"my things/"`).
Quotes with no blank between them are part of the name. A quote that is not
closed by the next one, or with more of a word after that, is refused: a name
with a blank holds no `"`.

**A `/` at the end of where something goes** says that it is a folder. `write`
and `fetch` make files, so they refuse it, before anything is changed or any
connection made; no name is taken from the address. `show` and the stick's file
of `copy` refuse it too. `remove x/` and `rename x/ y` do nothing if `x` is a
file: the look and the change are one transaction. For where `copy` and `rename`
put something it says where to put it: `copy SMALL.TXT docs/` makes `docs/SMALL.TXT`, `rename a /`
moves `a` to the top folder. Without it, the last name is the new name, and a
folder of that name is refused, not moved into. `copy` keeps the name as it was
typed: a long name of the stick as that, a short name as the short name, and in
the letter case typed, which the stick does not mind. A name with a character
that is not printable ASCII is not kept: it could not be typed on a PC, so one
is to be given (`copy <on stick> docs/<name>`).

The kernel that writes a PC's drive (`full-nvme-write`) has no `folder` and
`rename` until the laptop run has succeeded (`docs/design-laptop-write.md`,
question 2).

## 1.1 Nothing is replaced by `folder` or `rename`

Both are one request to the service, durable when answered. `CREATE` and
`RENAME` look for the name and take it within that request, and the service
serves one at a time: if anything has the name, the answer is `EXISTS` and nothing
changes, so there is no moment between a look and the change. `rename` therefore
never replaces a file or an empty folder; to replace one, `remove` it first. A
folder moved into itself or below is refused by the file system itself, which
walks up from the new place. A rename across folders needs the source handle to
carry every right of the target's; both come from the shell's one grant.

`copy`, `write` and `fetch` still replace a file of that name, whole.

`folder`, `rename`, `write`, `fetch` and `copy` give nothing a name that begins
with `.incoming-`: a copy or a fetch removes what has the name it wants for the
file on its way. `show`, `files` and `remove` work on such a name, so that one
left over can be looked at and removed.

## 2. Choices

- **In the shell, not programs it runs.** What the shell runs gets the console
  and a budget and nothing else. Commands as programs would need arguments, and
  each a grant of its own. So no program started at the prompt can reach a file.
- **The grant** is of the top folder, with read, write, look up, list, create and
  remove, `GRANT` to hand a program less, and `HISTORY` for the commands of 5.
  It has no retention, policy or mapping.
- **A session for each command**, closed after it. A service that was restarted
  between two commands is not noticed, and an idle shell holds none of the eight
  sessions.
- **`write` is one transaction, durable** when `wrote N bytes` is printed: after a
  power cut the file holds the old line or the new one. If the service goes while
  the commit is under way, the shell says that the change may or may not be on the
  disk. It does not retry.
- **A file cannot drive the terminal.** Names and contents may come from anyone,
  so everything but printable ASCII (and in contents a line's end and a tab) is
  shown as `\xNN`: no escape sequence reaches the terminal. Text in other
  languages is not readable that way; the screen's font has no glyphs for it
  either.

## 3. How it starts

`root` starts the console, then the disk as the `block` kernel does, without its
tests and without the EFI updater. The first start of the file service makes a
pool if the partition is empty (all zero); a partition that holds anything else is
refused and not written. The second start is the supervised one
(`docs/restart-r5.md`), and the shell is its client. That client does not end, so
the driver and the service are restarted for as long as the machine runs, within
the supervisor's limits.

Without a disk, a partition table, a partition of the pool type or a usable pool,
the shell starts without files and says so when asked. It starts after the disk's
start has succeeded or failed. A storage manager that finds nothing to serve ends,
and the prompt comes then; only a disk that does not answer delays it by the
driver's and the storage manager's own limits.

`root` has 32 capability slots and needs four of them for a moment to start a
program. It gives up the images it will not start again on the way, and says how
many slots are free once the shell runs.

**No PC's drive is touched.** The kernel carries no NVMe driver, and refuses to be
built together with the features that have one. Files in the shell on the laptop
would need a stick that writes to its drive, which is a decision of its own.

## 4. Tests

- Host (`console/tests/shell.rs`): parsing, paths and quotes, escaping, a system
  with and without files. `nacre-fs` tests that `rename` replaces nothing and
  moves no folder into itself.
- QEMU (`x86-full-shell-folders`): `full` on a virtio disk with a stick and a
  network: folders are made, written, copied and fetched into, files and folders
  renamed and moved, each refusal tried; after each of two boots the host reads
  the whole tree. That `off` refuses both commands is in `x86-full-off` and
  `x86-full-off-nvme`, and that `full` on an NVMe drive answers them as `write`
  is in `x86-full-nvme-serve`.
- QEMU (`x86-full-shell-files`): a session that writes, replaces, shows, lists and
  removes files; QEMU is killed as soon as the
  last `write` is answered. Two more boots read what is there and what is not.
  This shows that the writes had left the guest, not that the drive was told to
  flush them: the host keeps what QEMU wrote. What a commit survives when unflushed
  writes are lost is tested on a simulated disk (`fs/tests/crash.rs`); that the
  driver passes each flush on to a real one is not tested. After each, `nacre-fs check` passes on
  the host and reads the same file. Then a partition that is not ours: a shell
  without files, and not a byte written; and a disk with no table, on which the
  prompt must not wait for a timeout.

That Ctrl-C stops a long `show` is tested where there is a long file
(`x86-full-shell-net`, `docs/design-shell-net.md`).

A command that waits for the service cannot be stopped until the service answers
or the supervisor gives it up: a request that was sent may still be done, and the
shell would have to say so of each. With a driver that never comes back that is
minutes.

Not tested: a restart of the service in the middle of a command (the paths of the
library are, `docs/restart-r3.md`).

## 5. What files held before

| Command | Does |
|---|---|
| `versions <file>` | what the name held, newest first: number, size, time |
| `versions [folder]` | the names that were in the folder and are not |
| `show <file> <n>` | the file as version `n` has it |
| `restore <file> [n]` | brings version `n` back; without `n`, a file that is not there |
| `info <file>` | size, times, how many earlier versions, marks |
| `access` | which running program was given which paths, each to read or to read and write, and which libraries |

**A version is what a path named in a kept commit**, and its number is that of
the oldest commit that has it so. A number never comes to mean something else:
the commit holds what it held, or it is gone and the shell says so. By path, not
by object, because a file that is replaced whole (`copy`, `fetch`, `restore`, a
program that writes a new file and renames it over) is a new object under the
old name, and a removed file has no object to ask.

**Two operations of the service** (`docs/filesystem-service.md`), both with
`HISTORY`: `PAST`, what a path named, commit by commit, and `GONE`, the names a
folder had, from the differences between kept commits. Each request looks at 128
commits at most and reads the drive a bounded number of times, so Ctrl-C is
heard and others are served in between. The shell gets `HISTORY` and no
`ADMIN`; no program it starts is given `HISTORY` (`DERIVE` refuses it).
`GONE` compares only the folder's own entries of two commits, a few names at a
time, and may end inside a pair: commits that lay far apart, because those
between were given up, are no more work for one request. One gap: an answer that
ends inside a pair goes on by the newer commit and a name, so if the older one is
given up before the next request, a removed name that only the commit before it
had, earlier in byte order, is missed by that listing. Where the volume takes
no writes, `versions` and `info` answer from what is saved and say so.

**`.nacre` is closed in the past too.** A path is walked down from the top of a
commit, and the parser refuses every path that begins with `.nacre`, now or
then; `.`, `..` and empty names are no names to the file system. What a file
held under `.nacre` is at no other path. What it held before it was moved there
is at its old path, as it was.

**`restore`** writes where `write` may and is refused where it is. The version
is written beside the file and put in its place by one durable transaction
(`Incoming`, as `copy`), of any size: a power cut leaves the old or the new. What
it replaces stays among the versions. It makes no folder: one that was removed
is made again with `folder` first. A removed folder's files are not listed, and
`versions` says so where it shows one; by path, `versions` and `restore` of each
work.

**The mark in `files`.** `*` means *changed since it was made*, and no more. It
costs nothing: `LIST_STAT` already says both times. It stays when the old
versions have been dropped for room. A file that `copy`, `fetch`, `restore` or a
program's rename puts in the place of another is a new one and has none, though
`versions` lists what the name held; marking it would take a second durable
commit for each replacement. A large file that was copied may have the mark
though the name is new. `versions` gives the exact answer.
The exact mark would need the differences of all kept commits: 38,699 reads in a
folder of 10,000 names with 10,102 commits, against 270 for `files`.

**`keep <file>` and `keep off <file>`** set and clear the never-purge mark
(`docs/filesystem-format.md` 6.1). A kept file is not removed or replaced:
`remove`, `copy`, `fetch`, `restore` and a program's `REMOVE` are refused, and
the shell says `NAME is kept: keep off NAME first`, before anything is fetched
or copied. Changing it in place works (`write`, a program that writes into it).
A program that saves by writing a new file and renaming it over the old one
removes the old one first, so it gets the error (`EPERM`) and the file is as it
was; nor does a program rename a kept file. A folder that holds one can still be
renamed, and the kept file goes with it: a program that may write above it can
put a folder and a file of its own at the old path, with the kept file and its
versions whole under the new one
(owner, 2026-12-31: the simple way; and that `keep off` needs `WRITE` and
`HISTORY` where clearing the mark needed `ADMIN`, which the shell is not given). Every version is held, so a kept file that
is written often fills the drive; then writes say the disk is full, and `keep
off` and `remove` still work. A copy of a kept file is not kept. `keep` needs
`WRITE`; `keep off` needs `HISTORY` too, which no program is given.

**What it costs** with those 10,000 names and 10,102 commits (measured on a
simulated drive, `files/tests/service.rs`, `long_history_costs`): `versions` or
`info` of one file 11,435 reads; `versions` of the folder 34,839. Both grow with
the number of commits and stop at Ctrl-C.

**Times** are those of the commits. The clock they are read from is not
confirmed by anything, and the shell says so.

Tests: host (`files/tests/service.rs`, `console/tests/shell.rs`) and QEMU
`x86-full-shell-versions`.
