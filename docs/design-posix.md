# A POSIX layer in user space

Status: **accepted**, 2026-12-29, with the recommendations of section 13; `fork`
is a later option (6.1) and not refused for good. Nothing here is built. Written against
`eb117880` (`master`).

The question: how can Nacre run existing programs, for the most benefit, without
changing how the kernel protects programs from each other? The layer is a library
inside the program and, where needed, additions to ordinary services.
Capabilities, budgets, isolation, authority and teardown stay as they are.

Claims about the code were read in the source at that commit. Claims about other
projects cite section 14 as [n]. **(unverified)** marks what was not checked and
**(memory)** what is stated from general knowledge. Nothing was built or run for
this note.

## 1. Summary

- **No kernel change is needed** for Lua, SQLite, small tools, pipelines, sockets
  or curl. Section 11 lists what the kernel could add later, and what is lost
  without it.
- **Shared groundwork comes first**, in our own Rust: running a program from a
  file, a start block (arguments, environment, named handles), a descriptor table,
  exit status. A C library, a Rust `std` target and WASI all need these four.
- **Then C**, with picolibc for the parts that need no system (strings, stdio,
  maths) and our own code for the POSIX parts. Rust `std` second, WASI third.
- **A program reaches what it was handed, and nothing else.** A path is looked up
  among the handed folders. With no folder handed over, every `open` fails.
- **`posix_spawn` first; `fork` later, as an option** a program is built with
  (6.1). Signals arrive only at calls into the
  library.
- Stage 1 ends with Lua, read from a file in the pool, running a script.

## 2. What is there today

| Thing | Today | Effect here |
|---|---|---|
| Loading | The parent loads a static ELF from bytes in its memory (`user/src/spawn.rs`, `loader/`) | A file read into memory will do. No kernel change |
| Refused by the loader | Interpreter, `PT_TLS`, needed libraries, init functions, segments both writable and executable | Static programs, linked with our own script |
| Start arguments | One `u64` | A start block is needed |
| `run` in the shell | Embedded images only, no arguments; gives a console and 2 MiB | Must learn files, arguments and handles |
| End of a program | `DOMAIN_NOTIFY` signals it; `DOMAIN_INFO` says exit, fault or ended, **with no code** | `wait` can sleep; the code must travel another way |
| Waiting | `WAIT`: one notification, 64 bits, a mask, a deadline. Not combinable with `RECEIVE` | `poll` works if every source signals one notification |
| Memory | `MAP` never gives execute; a mapping goes when its capability is deleted | No JIT, no `dlopen`, no partial `munmap`, no `mprotect` |
| Thread register | Neither `TPIDR_EL0` nor the FS base is saved per thread | Compiler TLS cannot be used (section 7) |
| Files | Handles, transactions, durable commits. **A grant is always the whole volume** | Needs grants on a folder (section 4.3) |
| Network | Grants by role, address and port, which can be narrowed and revoked | Already fits least authority |

`ARCHITECTURE.md` says of a compatibility library that it "is not ruled out; none
is planned" (section 2), and calls "No software" the most likely cause of failure
(section 18). Accepting this note amends sections 2 and 13.

## 3. What is worth running, and by which route

### 3.1 The programs

| Step | Program | Needs beyond the step before | Licence |
|---|---|---|---|
| 1 | **Lua** | stdio, `setjmp`, maths, heap, a script to read | MIT [1] |
| 2 | zlib, xz | files to read and write | Zlib [2]; liblzma 0BSD, some tools carry LGPL or GPL parts [3] |
| 2 | **SQLite** | `fsync`, rename, unlink; a file layer of our own through its VFS interface [4] | public domain [5] |
| 3 | **toybox subset** (`ls`, `cat`, `grep`, `sed`, `sort`) | directories, `stat`, pipes, spawn | 0BSD [6] |
| 4 | **curl** | sockets, `poll`, DNS; TLS | MIT-like [7] |
| 5 | Rust programs using `std` | a `std` port, threads | their own |
| 6 | **Python** | a large library, much memory, threads if wanted; static, no `dlopen` | PSF (memory) |
| 7 | git | many child processes, renames, locks | GPLv2 [8] |

- **SQLite pays most for its size.** It is a database with small needs. It works
  with one process and an exclusive lock; its write-ahead log then needs no shared
  memory [9].
- **toybox, not BusyBox**: same use, but 0BSD where BusyBox is GPLv2 [10].
- **Python looks feasible**: CPython supports a WASI build [11], which
  has no `fork` or `dlopen` (memory).
- **git last.** It calls `fork`, but its source also has a Windows path that
  spawns [12]. How much of that path could serve here is unverified.

### 3.2 C, Rust `std` or WASI

| Route | Gains | Costs | Verdict |
|---|---|---|---|
| **C library** | The programs above, nearly unchanged | C in the system; a C compiler in the build | **First** |
| **Rust `std` target** | Much of crates.io; memory-safe programs | Out of tree it needs nightly and `-Z build-std` [13]; a patch to `std` to carry forward | **Second**, over the same Rust library |
| **WASI** | One binary for all machines; a second sandbox; handed folders by design | An engine first. Compiled code must be mapped executable by the parent; Wasmtime's interpreter avoids that but is slower | **Third**, as `ARCHITECTURE.md` section 13 plans |

WASI's model, a program that starts with a few opened folders, is the one used
here, so the groundwork is not lost.

### 3.3 Which C library

| Library | Licence | Needs from the system | Verdict |
|---|---|---|---|
| **picolibc** [14] | BSD-type, per file; some files in the tree are GPL or AGPL and must be left out | About 14 functions; TLS and the place of `errno` are build options [15] | **Recommended** |
| newlib [16] | BSD-type, many | A similar list of stubs | picolibc derives from it (memory) and is smaller |
| relibc [17] | MIT, in Rust | A trait of about 130 functions, `fork`, futex and `mprotect` among them; pinned nightly | The one to reconsider if our POSIX part grows large |
| musl [18] | MIT | Linux system calls and a thread register | Best behaviour, wrong shape without 11.1 |
| mlibc [19] | MIT, C++ | A "sysdeps" interface, meson; thread register (unverified) | Reconsider for a desktop |
| wasi-libc [20] | unverified | WASI calls | Only with WASI |

picolibc has no directories, spawn, poll, sockets or pthreads as far as its system
interface shows. Those are ours, in Rust, behind C headers. That is the larger part
of the work, and `std` reuses it.

### 3.4 What others did

- **Fuchsia**: no `fork`, `exec` or signals. A library gives descriptors and
  `fdio_spawn` [21]. Each component has its own namespace and there is no global
  root [22]; `..` is resolved in the client and refused by servers [23]. **The
  closest model to this one.**
- **CloudABI**: a process reaches only descriptors it was given. No longer
  maintained; its author points to WASI [24]. It asked every program to be
  changed. Handed folders with ordinary paths avoid that.
- **Redox** moved `fork`, `exec` and signal handling to user space [25]. This works
  because its kernel lets a process manager handle address spaces and registers.
- **Genode**: an optional C library, descriptors set up by configuration, `fork`
  emulated by copying memory into a new child [26].
- **seL4** patches musl to call a table of handlers indexed by Linux call
  number [27]. Cheap, but it ties the layer to Linux's interface.

## 4. Running a program from a file

### 4.1 Loading

The shell opens the file, reads it into its own memory and calls the spawn code
that exists. The checks and W^X are the same as for an embedded image: code is
mapped read-execute by the parent, data read-write, nothing both. The file is not
mapped, so changing it later does not change a running program.

- The image is input from outside. The loader already treats it so; its fuzz
  targets must cover images of this kind.
- `PT_TLS` and init functions stay refused. The C start code runs constructors
  from a table our link script makes.
- A program never gets a capability to its own domain. With one it could map
  memory both writable and, elsewhere, executable.

### 4.2 The start block

One read-only object the parent maps into the child, at an address passed in the
existing `u64`: a version, `argv`, `envp`, and a table of named handles (`name`,
kind, capability place, rights). A second page, writable, takes the exit code
(section 6). The parent maps both, so they should cost the child no capability
place (unverified).

All offsets are checked by the child's start code. The environment is data only:
no variable grants anything.

**One input and one output (built 2026-12-31, start block version 3).** `run --input FILE` hands one file of the pool, whole (at most
4 MiB), as a read-only memory object laid out as any handed file is (its length, 8 bytes, and its bytes), under the name `input` (the
kind `FILE`, so a program that reads files from the block finds it as it finds a stick's file; the shell refuses a `--read` of that name
beside it). `run --output FILE` makes the one output: a memory object of the shell's own budget, 4 MiB and 8 bytes, handle `output`, kind
`OUTPUT`, read and write; its first 8 bytes are at first the **size of the whole object**, header included (4 MiB + 8, set by the shell), so
the program's room is that less 8; its bytes begin at offset 8, and the program puts the **length** in the first 8 bytes, last, before it
ends with exit code 0. A length of 0 is an empty file; a program that put none leaves the word above any length it may give, and the shell
says "the program put nothing into its output" and writes nothing. A block that holds an output is written as
**version 3** (the layout of version 2 with the count of libraries allowed to be 0) and no other is: a program that is given no output
gets the same bytes as before. A program built for version 1 and 2 refuses a block of version 3 with its own version error, and the shell's
line says that nothing was written; a program built for version 3 under an older shell finds no handle named `output` and says so.

**The generator (`entropy`, built 2027-01-01).** The owner decided on 2027-01-01 that every program on Nacre gets real random numbers, without
a question each time. A program the shell starts with a start block (a file, a name with arguments, a component's runner) has one more
handle: `entropy`, kind `ENTROPY` (9), a **read only** copy of the kernel's generator (`ENTROPY_READ`; `READ` and never `WRITE` or
`CONTROL`), at the slot the handle names (after the files, folders, stick, notes and output: no slot is reserved for it, so `run --read a b`
is not in its way). It is in the version the block was (a handle is a handle), and a program that never looks for it is not changed; one
built before the kind ignores a handle of a kind it does not know (the C library, `std`, `startcheck` and the runner pick handles by kind).
The shell holds the generator only if root could derive it (`WITH_ENTROPY`); a kernel without it writes no handle. A generator that is not
seeded answers `NotReady` to a read and nothing weaker is given (`docs/entropy-and-time.md` 6): the program gets an error, never a weak number.
Programs started without a block (an image run by bare name) get none. `tls` is lent a copy as before (`docs/design-tls.md` 4).

What the shell does: before the start it checks the target (a folder is there, a name that may be made and is not in the shell's `.nacre`, not a file that is kept, room by
estimate: 4 MiB and a megabyte over) and that the output is not the program itself, one of its libraries or the WebAssembly runner;
`--output` goes with a program that is a file, not with `--policy` (refused for now, the file has no word for it), not with a
compiled component, and not into a stick (it names the pool; with `default` on another volume it is refused). After the program has ended
with exit code 0 the shell reads the length once (volatile, into a local) and checks it against the room **it kept in its own memory**,
never against what the object says, copies each byte out of the object once, in pieces, and writes the file whole or not at all (as `copy`
does: a file that is there is replaced, and the line says *replaced*). The target is looked at again at the write, because it can have
changed: if it cannot be written the output is lost, and the shell says so with the reason. Any other end (a crash, `end`, another exit
code, a length above the capacity) writes nothing and says so.

*Why the read is safe.* The kernel has ended the program's domain before the shell looks, so nothing of it runs. What can still write the
object is a capability the program passed on before it ended (to the console, for one: its stream protocol does store words into memory
it is handed, so "services never write" is not what this rests on). It does not rest on that. The shell's one read of the object is
bounded: it reads the length once, into a local, checks it against the room it kept in its own memory, and copies that many bytes, each
once, out of the object into its own window. Whatever is written into the object at any time, the shell reads at most the room's bytes from
inside the mapping, and the file is then bytes some writer chose in an order it chose, which the program could have written itself.
*Budget:* both objects (4 MiB each at most) are the shell's, from its own memory and not from `--mem`, until the program has ended and its
output has been read; on a shell of 16 MiB, with a program's file (up to 8 MiB) held beside them, they may not both fit, which is said in
words. `--output` and `--write` of the folder that holds the target are allowed: the file written at the end wins. The same file as input
and output is allowed: it is read whole before and written at the end.
*When it is written.* At the next command of the shell that reaps, and before any command on files (`files`, `show`, `copy`, ...) looks at
them, so that what a program that ended in the background made is there to be seen. `off` reaps first, and names every running program
that has an output waiting, for it will be lost; an output that is read after `off` is lost with "files are off until the next start". A
last step that got no answer is said as it is (the file may or may not be there, and may or may not be whole), not as "was not written". A
`--read` or `--write` typed as `input` or `output` beside the option of that name is refused, and a program finds either by name and kind
(`Start::handle_of`). `access` shows the input with its path and the output with its target.

### 4.3 What a program may reach

| Option | For | Against |
|---|---|---|
| A. Everything the shell has | Familiar | Ambient authority. **Refused** |
| B. A manifest beside the program | Written once | A program's author would ask for its own rights |
| **C. Named on the command line** | The person who runs it decides; visible | More to type |

**Recommended: C.** A manifest may come later as a *request* that the
shell shows and the person accepts.

By default a program gets **a console, a budget, its arguments, and nothing
else**. The syntax below is a sketch:

```
run /bin/lua hello.lua                          the console only
run --read /src --write /out /bin/tool /src/a   two folders
run --net example.org:443 /bin/curl https://example.org/
run --mem 48M /bin/python script.py
```

In the first line, `hello.lua` would not open: an argument is text and grants
nothing. Guessing which arguments are files would make authority depend on
spelling. `--read hello.lua` hands over that one file.

- **From a path to a capability.** The library keeps a list of (prefix, handle).
  `open("/src/x")` takes the longest prefix, resolves `.` and `..` as text, refuses
  to climb above the prefix, and asks the service relative to that handle. No match
  gives `ENOENT`.
- **From an address to a socket.** `connect` uses the handed network grant. The
  service refuses what the grant does not cover, and the program sees `EACCES`.
- **The rule is enforced by the service, not the library.** A program that skips
  the library holds the same capabilities and gets no further.

**What is missing:** the file service grants only the whole volume. Until that
changes, the shell can hand over a *single file* as a memory object, read-only.
Stage 1 does this. Stage 3 adds a request to the service, `DERIVE(folder or file
handle, rights)`, which answers a capability whose root is that folder or file, as
the network's grants already do. It is a user-space change.

## 5. Descriptors, pipes, poll, terminal

- **Descriptors** are numbers in a table in the program. An entry holds an object
  (file, pipe end, socket, console), a shared offset and flags. `dup` shares the
  entry; `O_CLOEXEC` decides what `posix_spawn` passes on.
- **Pipes**: shared memory with a ring and two doorbells (the `ring` crate). Each
  side treats the other's indices as hostile, as the crate does. The end of the
  writer must reach the reader as end of file, and the end of the reader the writer
  as `EPIPE`. The parent, which learns of both ends, closes the ring for them.
- **`poll` and `select`**: one notification per waiting thread, one bit per source.
  Check all sources, `WAIT` with the deadline, check again. Files are always
  ready, as POSIX says. Sockets and pipes ring their doorbell; whether a network
  session accepts a doorbell shared with others is unverified.
- **The console has no "input is ready" signal.** Options: a helper thread that
  reads ahead (costs one of 64 threads), or a new notification bit in the console's
  protocol. **Recommended: the bit**, a small user-space change.
- **Non-blocking**: `O_NONBLOCK` on pipes, sockets and the console gives `EAGAIN`.
  File requests always block, since the service answers calls in order.
- **Terminal**: raw or line mode, echo, size, `isatty`. The rest of `termios` is
  accepted if it asks for nothing, else `EINVAL`. No job control.

## 6. Processes

- **`posix_spawn`** maps onto the existing spawn: load the file, split a budget,
  hand over the chosen descriptors and prefixes. A child gets at most what its
  parent holds. The program file must itself be reachable by a handed prefix.
- **A program may start others only if handed a budget it can split** and the seed
  for address layout. `run --spawn N` says so; the default is no.
  The kernel limits memory, not the number of domains (wish 3), so `N` is kept only
  by the library, not against a hostile program.
- **Process numbers** are local to the parent. There is no list of other processes
  and no way to name one.
- **Exit status**: the child writes its code to the status page and exits. The
  parent wakes by `DOMAIN_NOTIFY`, reads `DOMAIN_INFO`, and trusts the page only
  if the kernel says "exit". A fault becomes "killed by `SIGSEGV`". A child can lie
  only about its own code.
- **Process groups**: `setpgid` within one's own children, enough for Ctrl-C to end
  a pipeline. No sessions.
- **`fork` returns `ENOSYS`** until 6.1 is built, and afterwards in every program
  not built for it. Microsoft Research argues against it in general [28].
- **`vfork` then `exec`** cannot be served as it stands: `vfork` returns twice, and
  the code between runs as the child. An emulation that records `dup2` and `close`
  and turns `exec` into a spawn works for simple cases and fails silently in
  others. **Recommended: refuse it and patch the programs.** toybox has few such
  places (unverified).
- **`exec` without `fork`**: start the new program, wait, pass on its status. The
  caller keeps its memory meanwhile. Offered in stage 4, documented as such.

### 6.1 `fork` as a later option

Owner's decision, 2026-12-29: `fork` may be offered if the kernel's protection
stays as it is. The library would do it with calls that exist (`DOMAIN_CREATE`,
`MAP_INTO`, `DOMAIN_GIVE`); no kernel change is foreseen **(unverified)**:

1. Create a domain with a budget split from the parent's, so the memory is paid
   for twice and `fork` fails with `ENOMEM` when the budget cannot.
2. Map the image and copy stack, heap and data **to the same addresses**.
3. Hand over the capabilities behind the descriptors **one at a time, by the same
   grant any spawn uses**. What the parent may not pass on, or what cannot be
   shared, is missing in the child, and using it is an error (`EBADF`). The child
   never holds more than the parent could have given away.
4. Start one thread, which restores the caller's registers from the copy and
   returns 0.

What it costs, and has to be said in the library's documentation:

- Every writable page is copied. Sharing until written would need the pager and a
  design of its own.
- Keys and random state in memory are copied; the child must reseed before it draws.
  Parent and child have the same address layout, so one tells of the other's.
- Only the calling thread exists in the child; locks other threads held stay held.
- Each child is a domain, and there are 16 (section 10).

A program gets it only by a build option, never by default, and needs `--spawn` as
for any child. The first trial is one small program that forks once. Shells and
git can be looked at after that.

## 7. Signals, memory, threads, time, sockets

**Signals.** The kernel cannot divert a running thread, so nothing arrives inside
a computation. What works:

| Signal | How |
|---|---|
| `raise`, `abort` | Handler called directly |
| `SIGINT`, `SIGWINCH` | Console's notification bits (the size one is not sent today) |
| `SIGCHLD`, `SIGALRM`, `SIGPIPE` | `DOMAIN_NOTIFY`, a deadline, a failed write |
| `SIGTERM` and others to one's own child | A bit in the child's notification |
| `SIGKILL` | The parent ends the domain. Always works |
| `SIGSEGV` handler | Not offered: the handler could not see the registers |

Handlers run at the next library call; blocking calls return `EINTR` or restart
(`SA_RESTART`). A loop with no library call ignores Ctrl-C, so a second Ctrl-C
makes the shell end the program.

**Memory.** `malloc` uses the runtime's heap. Anonymous `mmap` takes one object
and one capability place each, so small ones come from the heap. `munmap` of a
part and `mprotect` return `ENOTSUP`; `PROT_EXEC` always fails. A private file
mapping is a copy. A shared writable one is refused.

**Threads.** `pthread_create` maps onto the kernel's threads. A lock is a word in
memory plus a queue in user space; a waiter sleeps on its own thread's
notification, so a thread costs places and a lock none.

**Thread-local storage** without a register: the layer allocates every stack at an
aligned address and finds the thread's block by masking the stack pointer. C is
built with `-femulated-tls`; `std` has a key-based fallback [29]. It is slower
than a register (not measured) and breaks programs that make their own stacks.

**Clocks and random.** `CLOCK_MONOTONIC` needs no capability. The wall clock and
`getrandom` each need one, handed over by name; without it they fail, and never
return a made-up value. The wall clock is unconfirmed today, and the documentation
must say so.

**Sockets and DNS.** TCP and UDP over IPv4, `getaddrinfo` through the resolver.
No IPv6, raw or Unix sockets. **TLS**: curl can use rustls through a C
binding [30]; whether that builds here is unverified. `fetch` already covers simple
downloads.

**Locale.** `C` and UTF-8 only. **Users**: one user, id 0 in name only.

## 8. Files

| POSIX | On the file service |
|---|---|
| `open`, `read`, `write`, `lseek` | Handle plus an offset in the library. At most 64 KiB a request |
| `write` larger than that | Several requests. POSIX allows a short write; the library loops |
| `fsync` | `SYNC` up to the last change. A lost generation gives `EIO` |
| no `fsync` | Durable at the next checkpoint, within 5 s |
| `rename` over a file | The service refuses to replace, so remove and rename **in one transaction**. Atomic |
| `unlink` of an open file | Rename to a hidden name, remove at the last close. Holds within one program; another sees the file go. A crash leaves the hidden file, so a sweep is needed |
| `flock`, `fcntl` locks | Inside one program only. Across programs: `ENOLCK`, never a false success |
| `chmod`, `chown` | Stored, not enforced, once the service offers attributes. Until then `ENOTSUP` |
| `stat` times | The service gives commit numbers. Turning them into times needs a small addition |
| symbolic links | Not at first. Later resolved by the library, inside the handed prefix |
| hard links | The core has them, the protocol does not |

The rule of `docs/filesystem.md` section 16 stays: nothing in the disk format or
the protocol names a POSIX idea.

SQLite uses its own VFS on our handles, with exclusive locking. History is kept
for each version of a file, so journals and temporary files must be created with
`NO_HISTORY`.

### 8.1 Stage 3, the files, as it is being built (2026-12-30)

Together with stage 5 of `docs/design-volumes.md`, in three steps: **reading**,
then writing, then `/vol` for a stick's folders. No kernel ABI and no disk
format changes. What the sections above left open, and what was chosen:

| Point | Chosen |
|---|---|
| The grant | `DERIVE` (`docs/filesystem-service.md` 3.1). One grant holds all of a program's folders on a volume, so it takes one of the 8 sessions and can rename between them |
| Who enforces | The service, by handles. The library only picks the handle. A program that skips the library reaches the same objects |
| `..` and absolute paths | Resolved by the library as text, from the top; `..` above the top is `ENOENT`. The service takes no `..` at all |
| Two permissions, one inside another | The inner may add rights to the outer and never take away: the outer handle reaches the inner folder anyway. `run` refuses the other way round (step 2) |
| Two names for one folder | Only a volume's alias and made name give two. The rule above is applied to the folder, not to the words |
| Renamed or removed while held | Moved: still reached. Removed: `ENOENT`, **also for a file that is open**, which POSIX would let be read on; a new folder of the name is not reached |
| The top folder, `.nacre` | Neither is handed over for writing, nor anything in `.nacre` (step 2): it holds what the shell goes by, its aliases and, with shared libraries, the list of who may use which and their copies. In step 1 the top cannot be named at all |
| What writing will allow | `--write` reads too. Create, write, truncate, remove, make folders, rename within and between written folders. Not history, not the never-purge mark, not the folder handed over itself. A folder that is not there is not made by `run` |
| Space and history | A program's grant has a limit of 64 MiB each run, `--space` to change it (step 2; how exact it is, below), and twice the limit must be free, so that no program fills the drive and pushes the history out |
| Open files | 16 in a program (`EMFILE`), of 32 handles in its session |
| Durability (step 2) | A `write` is all or nothing for each 64 KiB, and on the drive within 5 s; `fsync` is `SYNC`, `EIO` if it was lost; `close` promises nothing; `rename` over a file is one transaction. A full drive gives `ENOSPC` and keeps what was written before |
| Writing unbuffered (step 2) | Each `write` is its own commit, so what a program pays for a stream it made unbuffered (`setvbuf` with `_IONBF`, Lua's `f:setvbuf("no")`), or for small `write`s of its own, is one commit for each call. A large `fwrite` goes in one `write`, of a commit for each 64 KiB (`__FAST_BUFIO`); a buffered stream gathers small ones, 512 bytes by default (`BUFSIZ`) |
| `unlink` of an open file (step 2) | As the table above: renamed to a hidden name, removed at the last `close`. One left by a program that was killed stays to be seen and removed; nothing sweeps |
| A stick | A single file is copied before the program starts, so that pulling the stick changes nothing. A folder is read where it is, through the stick's reader (step 3) |
| Times, numbers | `st_mtime` is 0: the service gives commit numbers. `st_ino` is made from the path |

**Step 1, reading, is built:**

- `run --read <path>` hands over a folder or a file of the pool; at most 4. A
  program opens it by the path that was typed, resolved, and what is below it.
  A file is read where it is, as large as it is, and not copied first.
- `open`, `read`, `lseek`, `close`, `stat`, `fstat`, `access`, `opendir`,
  `readdir`, `closedir`; `io.open` in Lua. What would change anything is
  `EROFS`; what was not handed over is `ENOENT`.
- Above what was handed over there are folders that list only the way to it:
  with `--read /src/a`, `/` lists `src` and `/src` lists `a`.
- There is no working folder but the top: `chdir` is not there.
- SQLite, zlib and xz of section 12 are not part of these steps.

**Step 2, writing, is built:**

- `run --write <path>` hands over a folder or a file of the pool to be read and
  changed; `--read` and `--write` are 4 together. `--space 128M` (1M to 4G)
  changes the 64 MiB a program may store.
- Refused, with the reason said: a `--read` inside what `--write` names; the top
  folder; `.nacre` and what is in it; a stick's path; a name that is not there.
- `open` with any of `O_CREAT`, `O_EXCL`, `O_TRUNC`, `O_APPEND`; `write`,
  `ftruncate`, `truncate`, `fsync`, `fdatasync`, `mkdir`, `rmdir`, `unlink`,
  `remove`, `rename`. A change under `--read` is `EROFS`.
- A `write` is a commit of the service's for each 64 KiB: **no large
  transaction**. Only `rename` over a name that is there uses one, of two
  changes.
- `fsync` asks about everything the program has changed, not one file. A
  change may be lost if the pool was opened again after it, or a request ended
  with no answer: then each descriptor open at that time gets `EIO` once, and
  so does the first `fsync` of a path that was changed before and not synced
  since, though it was closed meanwhile. 64 such paths are remembered; past
  them a descriptor is told rather than not, unless its `open` made the file.
  So after more than 64 paths changed and not synced, and a loss, a file that
  was there already gets `EIO` on the first `fsync` after each time it is
  opened again, until the program ends.
- A file removed or replaced while the program holds it open is renamed to
  `.unlinked-<n>` beside itself, which the program's own listing shows, and is
  removed at the last `close` or at `exit`.
  A program that is ended, or faults, does neither: the shell removes what it
  left. With `--write` a program is given a page of the shell's, in which the C
  library notes each such name once the rename has given it, and takes the
  note away before the name is freed. When the program has ended the shell
  reads the page and removes the files noted, **through the program's own
  grant**, so that nothing goes that the program could not have removed. It
  believes nothing else of the page: a path must be below a folder handed over
  to be written, of names only, the last of them `.unlinked-<n>`, and a file.
  It never looks for such names by their form. It waits a second at most for
  the file service. **What can still be left:** a file whose program ended
  between the rename and the note; one whose path below the folder is over 252
  bytes; and any when the machine or the shell goes down, the file service is
  restarted or does not answer, or another program holds the places it keeps
  sessions in. A file of the user's can be removed only if, while the program
  runs, somebody else removes the hidden file and makes another of its name.
- A never-purge file is not handed over to be written when `--write` names it.
  One **inside** a folder that is written is written like any other, and what
  is written to it is kept for good, up to the limit in each run. The program
  cannot set or clear the mark, nor make a file with it.
- **The limit is of one run**: the next starts from nothing. It is what may
  grow, not a count of bytes: growth stops at about 1.1 times the limit, and
  with removals and rewriting at up to about twice. So `run` asks that twice
  the limit is free: past that it refuses, naming what is free and the
  `--space` that fits, and the default of 64 MiB lowers itself and says so.
  Otherwise a program could push the owner's history out.
- One file or folder is not named twice, by an alias and the volume's name or
  otherwise. A path that begins with `--` is taken for a left-out path and
  refused; `./--name` names such a file.

### 8.2 Folders of a stick (step 3)

- `run --read <name>:<folder>` (or `/vol/<name>/<folder>`) hands over a folder
  of the stick, 4 at most. The program opens it as `/vol/<name>/<folder>`. A
  whole stick is not handed over. `--write` on a stick stays refused: Nacre
  does not write FAT.
- The shell asks `usbread` for a grant of those folders (`GRANT`, stick
  protocol 4 or later) and gives the program the endpoint of that `usbread`
  badged with the grant's number. That badge may `ATTACH`, `LIST`, `FILE`, `READ` and `CLOSE`, below the
  granted folders only; only the shell's badge, 0, has `OPEN`, `GRANT` and
  `UNGRANT`. A badge `usbread` does not know gets one plain refusal.
- The grant is of the volume in the port then. A stick pulled out, or another in
  its place also of the same label, is `EIO` from then on. It is taken back when
  the program ends.
- One request of a program reads a bounded amount, and after it that
  program's next waits as long as it took (`Later`, which the C library asks
  again through). No program's request begins for 1 ms after another's, nor
  for 100 ms after one of the shell's: the shell waits for one program's
  request at most, and a copy of its is not broken into. **The price:** the C
  library asks again for 65 s past the longest request, then gives `EIO`: a
  program that waits while the shell keeps the stick busy that long fails.
- `open`, `read`, `lseek`, `stat`, `opendir` and `readdir` work; what would
  change anything is `EROFS`. Names are the long ones where there is one;
  either name opens a file. A path through a file is `ENOENT`, not `ENOTDIR`.
- **The limit of it:** on a damaged or crafted stick, a file or folder below a
  granted one may point at clusters of another part of the same stick, and the
  program then reads them. Every cluster number is checked against the volume,
  so nothing outside the stick is reached.

## 9. Security

**The layer must never**

1. give a program anything its start block does not list;
2. treat a path, variable, user id or program name as authority;
3. pretend success where a protection was asked for (locks, `fsync`, random);
4. hold rights for several programs in one shared "POSIX server". There is none:
   the library runs in the program, with the program's rights;
5. hand a program its own domain, or memory both writable and executable;
6. ask the kernel for an exception.

**A compromised C program** can do anything with the capabilities it was handed:
spoil its folders, use its network grant, spend its budget, write to the terminal.
It cannot reach other programs, other folders or the disk, and cannot make code.
Address layout is random, as for any program. Inside the program C has no memory
safety; the design assumes it will be taken over.

Two shared things remain. Threads, domains, endpoints and notifications come from
machine-wide tables, so **a program able to make them can use up everyone's**. This
is so today, but foreign code makes it likelier. And text sent to the terminal may
try to fool the reader; the console filters what it draws (unverified for all
sequences).

**Code from outside.** The rules of `docs/third-party.md` allow outside libraries
for TLS only and refuse anything that needs a C compiler. This note needs an
exception, drawn tightly:

- C goes in its own tree (`posix/`), its own workspace and its own build. **No
  kernel image contains it**; programs are files on a volume.
- Each source is copied byte for byte with a manifest of hashes, a licence and a
  notice. Our changes are separate patch files.
- `clang` is pinned like `rustc`.
- The licence list gains 0BSD and public domain (SQLite), and BSD-2-Clause if a
  file needs it. GPL programs, if ever, are separate files, never linked with ours.
- Someone must follow advisories for each. That is a lasting cost, and the reason
  to take few.
- `unsafe` stays in one crate, the C boundary. Descriptor table, path resolution,
  start block and `poll` logic are `forbid(unsafe_code)` and tested on the host.

### 9.1 The laptop, Secure Boot and programs from files

**Allowed by the owner on 2026-12-29, for testing:** the laptop's writing build
starts programs from files, as `full` does everywhere. Report builds have no
shell. **What has run on a PC:** on the owner's laptop, 2026-12-30, the writing
build of `c79aaf16`: `copy STARTCHK check`, `run /check exit 7`,
`run /check reach`, `folder`, `rename` and `off` worked, as the owner reports.
Lua, `run --read` and `startcheck`'s greedy run have not run there.

- **A signed image then starts code that is not signed.** Secure Boot checks the
  image; it checks nothing that `run /path` reads. Whoever can write a file on
  the drive or the stick a file is copied from chooses that code, once someone
  types its name.
- **What such a program gets:** the console, a budget of its own, and what
  `run` names with `--read` and `--write`. Nothing else: no network, no disk,
  no device.
- **It may write to the Nacre partition there, below what is named at each
  start.** The owner decided this on 2026-12-30, and it replaces "a program
  changes no file in the laptop's writing build". A program's limit is 64 MiB
  in each run unless `--space` says otherwise (growth stops at about 1.1 times
  it, and up to about twice with removals: 8.1); `.nacre` and the top folder are not
  handed over to be written, a stick is not written, and nothing else on the
  drive is within reach: the gates that hold the build to one drive and one
  area are as they were. A single file may be named too: it is narrower than
  a folder. The answer is one constant in the shell,
  `WRITE_IN_THE_WRITING_BUILD`. `x86-full-nvme-serve` has a program write
  there and try what it may not. **It has not run on a PC.**
- **What it can still do:** the budget does not limit how many threads, domains,
  endpoints and notifications a program makes, and those tables are the whole
  machine's (section 10). A program can take the domains and threads that are
  free (its 64 capability places bound what it holds by name) and so disturb the
  running system, until it ends or is ended: nothing new starts, and a service
  that ended meanwhile could not be started again. A limit per budget (section
  11, wish 3) is what closes it. `x86-full-nvme-serve` starts such a program and
  checks that the shell, the files and `off` still work beside it; a driver that
  faults while it runs is **not** tested.

## 10. Limits that will bite

| Limit | Value | Bites when |
|---|---|---|
| Domains, whole machine | **16**. `full` with its USB programs uses 13, so its shell runs 2 programs at once and keeps 1 spare for a stick | **A pipeline of three.** The first real wall. Children a program starts itself are not counted by the shell, so `--spawn` must carry a number |
| Threads, whole machine | 64 | Threaded programs |
| Capability places | 64, one for the budget | Many `mmap`s or threads; files share one session and cost none each |
| Endpoints, notifications, replies | 1,024 each, whole machine | A greedy program |
| Memory for `run` | 2 MiB; the shell itself has 16 MiB | Python; loading a large image. Must become an option |
| Stack | 16 KiB by default | Nearly all C. A program from a file is given 512 KiB |
| File sessions | 8, whole machine; 32 handles each | 32 open files; eight programs with files |
| File request | 64 KiB; 2 MiB a transaction | Large files need several transactions, so are not atomic |
| File size | 2^62 bytes | Never |
| Path, name | 1,024 and 255 bytes | Rarely |
| Network | 10 sessions; 4 connections each; 16 TCP sockets in all | Parallel downloads |
| Typed line | 256 bytes | Long commands |
| Images in a kernel | 24 | Not at all: programs are files |

Domains and threads are already on the list in `docs/limits.md`. The service limits
are constants in user space.

## 11. Wishes for the kernel, apart

None is needed for stages 1 to 6. In order of worth:

| # | Wish | Reason | Lost without it |
|---|---|---|---|
| 1 | Save, clear and restore a thread register (`TPIDR_EL0`; FS base on x86-64) | Normal compiler TLS | Slower TLS, no programs with their own stacks, no musl. **On Arm there is also a reason of its own, below** |
| 2 | More domains and threads | Already planned | Pipelines stay short |
| 3 | A limit on threads and domains per budget | A foreign program must not use up the machine's | The risk of section 9 |
| 4 | An exit code in `EXIT` and `DOMAIN_INFO` | Simpler `wait` | Nothing: the status page works |
| 5 | Wait for a call and a notification together (`BIND`) | Services with one thread | A helper thread in places |
| 6 | Unmap or protect part of a mapping | Real `munmap`, guard pages | Some allocators need a setting |
| 7 | Interrupt a running thread | Real signals | Ctrl-C in a loop ends the program instead. **Not recommended**: it adds a way to steer another thread |

**Found while reading, and separate from this proposal:** on aarch64 a program can
write `TPIDR_EL0`, and the kernel neither saves nor clears it. A value left by one
program can be read by the next on that core. It is a small channel between
programs that should have none. Clearing it on a switch closes it; wish 1 does so
as well. Found by reading; not demonstrated by a test.

## 12. Stages

Each is one or a few reviews and useful alone. Test line names are proposals. The
shell with files exists only on x86-64, so Arm runs a small embedded test program
until it has a disk.

| Stage | Content | Ends with | Tests and matrix lines |
|---|---|---|---|
| **1. A program from a file** | (a) `run /path args`, start block, exit code, `--mem`. (b) picolibc, C boundary, link script, pinned clang. (c) single files handed over read-only | **Lua, read from the pool, runs a script handed to it, and its exit code is shown** | Host: start block parsing, fuzzed; refusal of bad images. `x86-full-posix-lua`; `arm-posix-start` |
| **2. Shared libraries** | Dynamic programs and `.so` files (12.1); **a design to be reviewed before it is built** | A program built the ordinary way runs with a library it was handed | 12.1 |
| **3. Files** | `DERIVE` in the file service; prefixes; descriptors; the table of section 8 | **SQLite** makes a database that survives a power cut; zlib, xz | Host: path resolution (`..` never escapes), descriptors. `x86-full-posix-files`, `x86-full-posix-off` (cut during a commit), `x86-full-posix-denied` (a program tries what it was not given) |
| **4. Processes** | `posix_spawn`, `wait`, pipes, `poll`, the signals of section 7, the console's ready bit | **toybox subset**, `a \| b` in the shell | Ring closed at either end. `x86-full-posix-spawn`, `x86-full-posix-pipe` |
| **5. Network** | Sockets, `getaddrinfo`, `--net` | **curl** over HTTP; TLS after its own check | `x86-full-posix-net`, with a refused address |
| **6. Threads and Rust `std`** | pthreads, TLS without a register, a `std` target | A Rust program with `std` and threads | Loom model of the lock. `x86-full-posix-threads`, `x86-full-posix-std` |
| **7. Python** | Static build, larger limits | A script that uses files and `json` | `x86-full-posix-python`, daily only |
| later | `fork` (6.1), then shells and git; WASI; a desktop's needs | | decided then |

Stage 6 does not depend on 4 or 5 and may run beside them.

**Conformance**, from stage 3, on a line of its own (`x86-full-posix-conform`,
daily), with a list of expected failures that may only shrink:

- **libc-test** (MIT [31]) for the C library, and **os-test** (ISC-type [32]), one
  small program for each POSIX function. Both are used for tests and not shipped.
- **Not the Open POSIX Test Suite**: its older code is GPLv2 or later [33].

### 12.1 Stage 2: shared libraries (for review, nothing built)

**Replaced by `docs/design-shared-libraries.md`** (accepted 2026-12-30), whose
section 13 says what it changes here.

Asked by the owner on 2026-12-29: a way in for existing software, "without
circumventing the goals of the OS". Stage 1 stays static and comes first.

**Ordinary builds work.** `-fPIC -shared` makes a `.so`; a program names what
it needs (`DT_NEEDED`); `dlopen` opens what was handed over. A `configure` or
`make` needs:

- a compiler wrapper (`nacre-clang`): pinned clang, our target, `-fPIC`,
  `-femulated-tls`, `-z now`, our start code and link script;
- a sysroot with the headers and the libraries, whose link tests tell the truth:
  a function that is not there does not link;
- `PKG_CONFIG_SYSROOT_DIR` and `PKG_CONFIG_LIBDIR` pointing into it;
- to be told it is cross-compiling, so that it runs no test programs;
- a system name that `config.sub` and `libtool` know. Without one, libtool is
  likely to build static libraries only **(unverified)**; a small patch or a
  name of our own taken upstream is the honest way, not claiming to be Linux.

**The permission.** A library is a capability to a memory object with `READ` and
`EXECUTE` and no `WRITE`. A program gets it only from its starter, by a list the
starter keeps: program and library, each named by the SHA-256 of its bytes,
never by path. The file is read whole, hashed, and only the bytes hashed are
used. A name asked for and not handed over fails with a message that says which
library, for which program, and how to hand it over. **Default set:** the
`libc` and `libm` shipped with the system, by their hashes, so that an ordinary
program needs no list written by hand. Anything more is named on the command
line or in the list.

**As built so far:** only the shipped `libc.so.1` and `libm.so.1` are bound to
a SHA-256. A `--lib` file is taken as it is at the start, so a program that may
write its folder can change what the next start loads, until the list
(`docs/design-shared-libraries.md` 12.2, stage 3).

**Who loads.** `MAP` never maps executable, so a loader inside a program cannot
bring in code. Code is mapped by somebody else with `MAP_INTO` (`abi/src/lib.rs`,
call 26) before the program runs: the starter. What is left is who does the
relocations and symbols:

| | In the starter | In the program |
|---|---|---|
| A hostile `.so` is parsed | with the starter's authority | with the program's, which will run that library's code anyway |
| GOT read-only | as today: written before it is mapped | the program maps its own data read-only after writing it (`MAP` needs no execute) |
| Code | in one place | a small run-time linker in every dynamic program |

**Recommended:** the starter reads only the program headers, maps code
read-execute and hands the program its data; a run-time linker in the program
relocates. A fault in the relocator then gives a hostile library nothing it did
not have. The user-space loader of stage 1 keeps refusing what it refuses
(`DT_NEEDED`, initialisers, `PT_TLS`, an interpreter, writable and executable);
dynamic files go by a path of their own, with its own fuzz target.

**W^X needs no kernel change.** Verified on the host
(`one_object_is_code_in_two_domains_and_need_stay_writable_nowhere`,
`core/src/tests/domains.rs`): one object is mapped executable into two domains;
a capability derived without `WRITE` cannot be mapped writable; it works after
the capability the bytes were written through is deleted. **The kernel does not
enforce** that nobody keeps a writable way in: W^X is a rule of each mapping,
not of the object. So whoever makes a library object writes it, derives a
read-execute capability, deletes its own, and hands on only that. Whoever made
it is trusted until then.

**Data per program.** Code is one object shared by all, paid for once; each
program pays for its page tables, and has its own data and GOT. No text
relocations: a `.so` with them is refused. No lazy binding. The starter gives
each library an address of its own, drawn anew for each program (ASLR); the
data of a library stays at its linked distance from its code.

**`dlopen`.** Simplest, and first: every library a program was handed is mapped
before it starts, and `dlopen` answers from those. Mapping one later, into a
running program, needs somebody holding `CONTROL` on its domain. `CONTROL` is
much: map into free addresses, give capabilities, **start a thread in it**, end
it. So its holder can do anything the program can. The starter is already so
trusted (it chose the program's bytes), and may offer this over an endpoint it
hands the program. A loader service for the whole machine would hold that
power over every program at once, which is the shared server of section 9,
point 4: **not recommended**.

**TLS.** There is no thread register (section 7). Libraries built with
`-femulated-tls` work, with one run-time for it in `libc`. A library that
arrives with compiler TLS (`PT_TLS`, any model) is refused, with a message.
`errno` must be reached through a function.

**Who pays.** Whoever makes the library object pays for it from its budget, and
each user pays for its own page tables and data. If that budget is destroyed the
object goes, and every program that has it mapped faults at its next use. So a
shared copy must be paid for by something that outlives its users: the shell
for what it hands out, never one user for another. To be shown by a test.

**Where the list is.** The list of who may use what, and the hashes of the
default libraries, are in the image, not in the pool: whoever can write files
could change a list kept there.

**A program started by a program** gets libraries only from its starter, which
can hand on the ones it was handed (the capability has no `WRITE`) and no
others. It needs their hashes and names, which come in the start block.

**Symbol order.** The first definition in load order would let one library put
its own in place of another's, `libc` included. **Recommended: no.** A library's
reference is bound to itself or to what it names in `DT_NEEDED`, and a symbol of
`libc` cannot be defined elsewhere; a file that tries is refused.

**Capability places.** A read-only GOT means mapping the data, relocating and
mapping it again, so each library may hold two or three of the 64 places while
it is linked (code, data, the read-only part). Measure before a limit on the
number of libraries is promised.

**Late `dlopen`** needs the starter to serve requests while it waits for the
program. The shell does one thing at a time: it would have to serve in its
waiting loop.

**A side channel.** One physical copy used by two programs lets one learn by
timing which of its code the other ran (cache attacks on shared code). Capabilities
do not stop it. Whether it is accepted is the owner's to decide; the other way is
a copy for each program that asks for one.

**What it does not do.** It does not limit what a program can do: a program can
carry its own copy of any code. The limit is the capabilities it holds. It does
give: the right version, with no swapping underneath; a private library stays
private; a version with a fault can be handed out no more (and, by `REVOKE`,
taken from programs that run, which then fault).

**Kept open in stage 1.** The start block has a version and a word that must be
zero: version 2 adds a list of libraries and their addresses. C headers and
function names follow POSIX, so one source builds both ways. **What works only
in a static program, to be changed here:** the C link script has no dynamic
tables beyond relative relocations; constructors and destructors are run from
tables that script makes; two weak symbols are defined at link time; `errno` is
a plain global; `run` reads one file.

**Tests:** not handed over; wrong hash; damaged file; symbol missing; a `.so`
with text relocations or TLS; `dlopen` of what was not handed over; two
programs sharing one copy, with the second paying less by the size of the code.

**Kernel changes needed: none.** One wish, not needed: a right on a domain that
allows mapping into it and nothing else, so that late loading would not need all
of `CONTROL`.

## 13. Decisions of the owner

Taken on 2026-12-29 as recommended here, 7 as changed.

| # | Decision | Recommendation | What follows |
|---|---|---|---|
| 1 | Have a POSIX layer at all? | **Yes**, as a library, no kernel change | `ARCHITECTURE.md` 2 and 13 are amended |
| 2 | Allow C from outside, beyond TLS? | **Yes**, in its own tree, never in a kernel image | `docs/third-party.md` gains an exception; advisories must be followed. If no: only Rust `std` and WASI remain, and Lua, SQLite and Python wait for WASI |
| 3 | Which first? | **C, then `std`, then WASI**, on shared groundwork | Programs soonest; the nightly compiler is put off to stage 6 |
| 4 | Which C library? | **picolibc**, POSIX parts our own | More code of ours, little of others'; relibc stays open |
| 5 | What does `run` give by default? | **Console and budget**; the rest named on the command line | More typing; no program reaches files unasked. Changes the shell's rule that programs get neither files nor network |
| 6 | Grants on a folder in the file service? | **Yes**, in stage 3 | A protocol addition. If no: single read-only files only, so no SQLite |
| 7 | `fork`? | Decided otherwise than first proposed ("never"): **`posix_spawn` first, `fork` later as a build option** (6.1) | Programs that fork only to start another are patched; no authority is copied unasked |
| 8 | Kernel wishes? | **None for this.** Fix the Arm register leak now, as a fault of its own | Real TLS can be decided at stage 6, with measurements |
| 9 | GPL programs (git)? | **Decide at that point** | Nothing before then depends on it |

## 14. Sources and what is not verified

Read in December 2026.

1. Lua licence: <https://www.lua.org/license.html>
2. zlib: <https://github.com/madler/zlib/blob/master/LICENSE>
3. XZ Utils: <https://github.com/tukaani-project/xz/blob/master/COPYING>
4. SQLite VFS: <https://www.sqlite.org/vfs.html>; options: <https://www.sqlite.org/compile.html>
5. SQLite copyright: <https://www.sqlite.org/copyright.html>
6. toybox: <https://github.com/landley/toybox/blob/master/LICENSE>
7. curl: <https://github.com/curl/curl/blob/master/COPYING>
8. git: <https://github.com/git/git/blob/master/COPYING>
9. SQLite WAL, section 8: <https://www.sqlite.org/wal.html>
10. BusyBox: <https://busybox.net/license.html>
11. CPython on WASI: <https://peps.python.org/pep-0816/>, <https://peps.python.org/pep-0011/>
12. git, `run-command.c`: <https://github.com/git/git/blob/master/run-command.c>
13. `std` for other targets: <https://github.com/rust-lang/rust/blob/master/library/std/build.rs>, <https://goals.rust-lang.org/2026/build-std.html>
14. picolibc: <https://github.com/picolibc/picolibc/blob/main/COPYING.picolibc>, <https://github.com/picolibc/picolibc/blob/main/doc/os.md>
15. picolibc build options: <https://github.com/picolibc/picolibc/blob/main/doc/build.md>
16. newlib: <https://sourceware.org/newlib/libc.html>
17. relibc: <https://github.com/redox-os/relibc>, <https://github.com/redox-os/relibc/blob/master/src/platform/pal/mod.rs>
18. musl: <https://musl.libc.org/>
19. mlibc: <https://github.com/managarm/mlibc>
20. wasi-libc: <https://github.com/WebAssembly/wasi-libc>
21. Fuchsia libc: <https://fuchsia.dev/fuchsia-src/concepts/kernel/libc>
22. Fuchsia namespaces: <https://fuchsia.dev/fuchsia-src/concepts/process/namespaces>
23. Fuchsia dot-dot: <https://fuchsia.dev/fuchsia-src/concepts/filesystems/dotdot>
24. CloudABI: <https://github.com/NuxiNL/cloudlibc>
25. Redox: <https://redox-os.org/news/kernel-11/>
26. Genode 19.08: <https://www.genode.org/documentation/release-notes/19.08>
27. seL4: <https://github.com/seL4/seL4_libs/blob/master/libsel4muslcsys/src/vsyscall.c>
28. "A fork() in the road": <https://www.microsoft.com/en-us/research/publication/a-fork-in-the-road/>
29. `std` thread locals: <https://github.com/rust-lang/rust/blob/master/library/std/src/sys/thread_local/mod.rs>
30. curl with rustls: <https://github.com/curl/curl/blob/master/docs/RUSTLS.md>
31. libc-test, a mirror: <https://github.com/kraj/libc-test/blob/master/COPYRIGHT>
32. os-test: <https://gitlab.com/sortix/os-test/-/raw/main/LICENSE>
33. Open POSIX Test Suite: <https://github.com/linux-test-project/ltp/blob/master/testcases/open_posix_testsuite/COPYING>

### What stage 1 found before building (2026-12-29)

Tried on a Mac with clang 23.1.8, picolibc 1.8.12 and Lua 5.4.8, by a script
that is not in the tree. **Nothing of it was run, booted or put through our
loader, and the Linux build of clang was not tried.**

- picolibc builds with TLS off for x86_64 and aarch64, without meson. Lua with
  it links as a static position independent program: only `RELATIVE`
  relocations, no TLS segment, no init array, nothing writable and executable.
  It asks for `_exit close execve fork gettimeofday lseek open raise read
  rename sbrk signal times unlink waitpid write`.
- The link script for C must hold tables for `.init_array` and `.fini_array`,
  and on x86_64 two weak symbols (`__call_exitprocs`, `_user_strerror`) must be
  defined: at our load address an undefined one is out of reach.
- Rust (soft-float) and C on x86_64 agree for integers and pointers. No `float`
  or `double` may cross between them. The kernel saves the SSE registers C uses.
- Licences: the GPL and AGPL files of picolibc are tests and a script. Files a
  Lua link needs carry other permissive wording than BSD and MIT (SunPro's in
  libm, "freely granted" notices, short notices), which are taken. Some carry
  an acknowledgement clause (old Cygnus and Berkeley text: several string and
  time functions, `getenv`, `mktemp`): **those files are not taken**, and the
  functions are written here.
- A program file reaches a test disk by `nacre-fs put`, or by `copy` from a
  stick inside the test.

### Stage 1 as built (2026-12-30)

- `posix/` is a workspace of its own: `libc` (the C boundary, in Rust, the one
  place with `unsafe`), `lua`, `c/` (our own C: the string and process
  functions whose files were not taken, `signal`, the link script, picolibc's
  configuration) and `third_party/` (picolibc 1.8.12 and Lua 5.4.8, only the
  files a Lua build reads). `posix-logic/` holds what decides and needs no
  `unsafe`: handed paths, the calendar, and since 8.1 step 2 the descriptors
  and what they ask of the file service, which `posix-logic/tests` runs
  against the service's engine.
- `scripts/posix-third-party.py` compares the tree with the two releases, by
  their SHA-256, and accepts a notice only if it is one of `posix/licences.txt`.
- The compiler on a runner is Ubuntu 26.04's clang 22.1.2, five packages by
  SHA-256 (`scripts/posix-toolchain.py`). Elsewhere `NACRE_CLANG` names one.
- The C's maths must be linked before the standard library, whose
  `compiler_builtins` has `pow` and `floor` by the same names and another
  calling convention: the C is one archive of the program's own, and
  `scripts/posix-float.py` refuses a C object that takes anything from outside
  but the named integer and pointer functions.
- `run --read <file>` hands over that file, read-only, 4 times at most; the
  program opens it by the path that was typed. Nothing else can be opened, and
  nothing can be written, removed or renamed. (Since 8.1 a file of the pool is
  not copied first; a stick's still is, 4 MiB together.)
- No kernel image may hold a C program: `kernel/build.rs` and the matrix refuse
  the mark every one carries.
- A program from a file has a first stack of 512 KiB: Lua's limit on its own
  recursion through C needs most of it. Lua runs in the default 2 MiB.
- `os.clock` (C's `clock`) is the time that has passed since the program
  started, not processor time. There is no time of day: `time` answers
  `ENOSYS`, `os.time()` and `os.date()` without a time raise an error, and so
  does the one time -1, which is what `time` answers.
- `exit` runs what `atexit` was told (32 at most) and flushes. `abort` ends
  with code 134 at once: a `SIGABRT` handler is not run, nothing is flushed.
  `raise` runs a handler once and then the default again; the default ends with
  128 and the signal's number, without flushing. Nothing outside the program
  can signal it.
- Not there: a clock of the day, threads, processes, sockets,
  an environment, Lua's C modules.
- No `arm-posix-lua`: the shell on AArch64 has no disk, so there is nowhere to
  read a program or a script from. It needs a disk driver and the file service
  there. Putting Lua into the image instead is what no C in a kernel image
  forbids. Lua is built for AArch64 (CI) and never run.

**Not verified:**

- The first two of this list when it was written (picolibc without TLS, calls
  between Rust and C) are answered above as far as a build can answer them.
- What `docs/limits.md` plans for domains and threads was not weighed against the
  need here.
- Memory and stack needs of Lua, SQLite, curl and Python here; no sizes were
  measured.
- How many capability places a file or network session costs a program.
- Whether Wasmtime's WASI host works without `std`; the licence of wasi-libc; how
  CAmkES sets up its C library; how far Redox's process manager has come.
- The count of 13 domains is from the list in `docs/design-one-kernel.md` 4.3, not
  a run; the same section also says "11 domains and the shell's 2".
