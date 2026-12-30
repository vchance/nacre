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
run --mem 64M /bin/python script.py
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
Stage 1 does this. Stage 2 adds a request to the service, `DERIVE(folder or file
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
  caller keeps its memory meanwhile. Offered in stage 3, documented as such.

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

## 10. Limits that will bite

| Limit | Value | Bites when |
|---|---|---|
| Domains, whole machine | **16**. `full` with its USB programs uses 13, so its shell runs 2 programs at once and keeps 1 spare for a stick | **A pipeline of three.** The first real wall. Children a program starts itself are not counted by the shell, so `--spawn` must carry a number |
| Threads, whole machine | 64 | Threaded programs |
| Capability places | 64, one for the budget | Many `mmap`s or threads; files share one session and cost none each |
| Endpoints, notifications, replies | 1,024 each, whole machine | A greedy program |
| Memory for `run` | 2 MiB; the shell itself has 16 MiB | Python; loading a large image. Must become an option |
| Stack | 16 KiB by default | Nearly all C. The layer asks for 256 KiB or more |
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

None is needed for stages 1 to 5. In order of worth:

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
| **2. Files** | `DERIVE` in the file service; prefixes; descriptors; the table of section 8 | **SQLite** makes a database that survives a power cut; zlib, xz | Host: path resolution (`..` never escapes), descriptors. `x86-full-posix-files`, `x86-full-posix-off` (cut during a commit), `x86-full-posix-denied` (a program tries what it was not given) |
| **3. Processes** | `posix_spawn`, `wait`, pipes, `poll`, the signals of section 7, the console's ready bit | **toybox subset**, `a \| b` in the shell | Ring closed at either end. `x86-full-posix-spawn`, `x86-full-posix-pipe` |
| **4. Network** | Sockets, `getaddrinfo`, `--net` | **curl** over HTTP; TLS after its own check | `x86-full-posix-net`, with a refused address |
| **5. Threads and Rust `std`** | pthreads, TLS without a register, a `std` target | A Rust program with `std` and threads | Loom model of the lock. `x86-full-posix-threads`, `x86-full-posix-std` |
| **6. Python** | Static build, larger limits | A script that uses files and `json` | `x86-full-posix-python`, daily only |
| later | `fork` (6.1), then shells and git; WASI; a desktop's needs | | decided then |

Stage 5 does not depend on 3 or 4 and may run beside them.

**Conformance**, from stage 2, on a line of its own (`x86-full-posix-conform`,
daily), with a list of expected failures that may only shrink:

- **libc-test** (MIT [31]) for the C library, and **os-test** (ISC-type [32]), one
  small program for each POSIX function. Both are used for tests and not shipped.
- **Not the Open POSIX Test Suite**: its older code is GPLv2 or later [33].

## 13. Decisions of the owner

Taken on 2026-12-29 as recommended here, 7 as changed.

| # | Decision | Recommendation | What follows |
|---|---|---|---|
| 1 | Have a POSIX layer at all? | **Yes**, as a library, no kernel change | `ARCHITECTURE.md` 2 and 13 are amended |
| 2 | Allow C from outside, beyond TLS? | **Yes**, in its own tree, never in a kernel image | `docs/third-party.md` gains an exception; advisories must be followed. If no: only Rust `std` and WASI remain, and Lua, SQLite and Python wait for WASI |
| 3 | Which first? | **C, then `std`, then WASI**, on shared groundwork | Programs soonest; the nightly compiler is put off to stage 5 |
| 4 | Which C library? | **picolibc**, POSIX parts our own | More code of ours, little of others'; relibc stays open |
| 5 | What does `run` give by default? | **Console and budget**; the rest named on the command line | More typing; no program reaches files unasked. Changes the shell's rule that programs get neither files nor network |
| 6 | Grants on a folder in the file service? | **Yes**, in stage 2 | A protocol addition. If no: single read-only files only, so no SQLite |
| 7 | `fork`? | Decided otherwise than first proposed ("never"): **`posix_spawn` first, `fork` later as a build option** (6.1) | Programs that fork only to start another are patched; no authority is copied unasked |
| 8 | Kernel wishes? | **None for this.** Fix the Arm register leak now, as a fault of its own | Real TLS can be decided at stage 5, with measurements |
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

**Not verified:**

- That picolibc builds with TLS off, with our link script and pinned clang, on both
  machines. **Stage 1 should try this first**; the rest of stage 1 does not depend
  on the answer, the choice of library does.
- Calls between Rust and C on x86-64: our Rust target there is soft-float by its
  definition (memory), C is not. The boundary must pass no floating-point values.
- What `docs/limits.md` plans for domains and threads was not weighed against the
  need here.
- Memory and stack needs of Lua, SQLite, curl and Python here; no sizes were
  measured.
- How many capability places a file or network session costs a program.
- Which files of picolibc carry GPL or AGPL terms.
- Whether Wasmtime's WASI host works without `std`; the licence of wasi-libc; how
  CAmkES sets up its C library; how far Redox's process manager has come.
- Whether the test disks can be given a program file by an existing host tool or
  need a copy from a stick inside the test.
- The count of 13 domains is from the list in `docs/design-one-kernel.md` 4.3, not
  a run; the same section also says "11 domains and the shell's 2".
