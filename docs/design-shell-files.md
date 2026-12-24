# Files in the shell

Status: built. The third of the features approved on 2026-12-24.

## 1. What it does

A kernel built with `shell-files` (x86-64) starts the console, the virtio-blk
driver, the storage manager, the file service on the data partition, and the
shell. The shell has four commands more:

| Command | Does |
|---|---|
| `files [folder]` | the names in a folder, with sizes; a folder's name ends in `/` |
| `show <file>` | what is in it; Ctrl-C stops |
| `write <file> <text>` | the file holds that one line, whether it was there or not |
| `remove <file>` | removes a file, or an empty folder |

`list` was taken: it lists programs. Folders are not made here; paths into them
work.

## 2. Choices

- **In the shell, not programs it runs.** What the shell runs gets the console
  and a budget and nothing else. Commands as programs would need arguments, and
  each a grant of its own. So no program started at the prompt can reach a file.
- **The grant** is of the top folder, with read, write, look up, list, create and
  remove. It has no history, retention, mapping or passing on.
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

Without a disk, a partition of the pool type or a usable pool, the shell starts
without files and says so when asked. It starts after the disk's start has
succeeded or failed, so a disk that does not answer delays the prompt by the
driver's and the storage manager's own limits.

**No PC's drive is touched.** The kernel carries no NVMe driver, and refuses to be
built together with the features that have one. Files in the shell on the laptop
would need a stick that writes to its drive, which is a decision of its own.

## 4. Tests

- Host (`console/tests/shell.rs`): parsing, escaping, a system with and without
  files.
- QEMU (`x86-virtio-blk-shell`): a session that writes, replaces, shows, lists and
  removes files; QEMU is killed as soon as the last `write` is answered. Two more
  boots read what is there and what is not. After each, `nacre-fs check` passes on
  the host and reads the same file. Then a partition that is not ours: a shell
  without files, and not a byte written.

Not tested: a restart of the service in the middle of a command (the paths of the
library are, `docs/restart-r3.md`).
