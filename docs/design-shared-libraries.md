# Shared libraries

Status: **accepted** by the owner, 2026-12-30, with the recommended answers of
section 14. **Stages 1 to 3 are built** (sections 12.1 to 12.3); stage 4 is not, and
is not approved.
Written against `72fc3d74`
(`posix-1`). It takes the place of section 12.1 of `docs/design-posix.md`; section 13
says what it changes there.

**The owner's words (2026-12-29):** "maybe as part of the permissions for shared
libraries, is specifying which programs can use them?" and "I think we need it as a
point of entry. Not making it difficult to use existing methods, but without
circumventing the goals of the os."

Claims about the code were read in the source at that commit. Claims about other
systems cite section 14 as [n]. **(unverified)** marks what was not checked,
**(memory)** what is general knowledge. Nothing was built or run for this note.

## 1. Summary

- **Ordinary builds work**: `cc -shared`, `-lfoo`, sonames, `dlopen`. What does not are
  the ways to put code into a program from outside it (`LD_PRELOAD`,
  `LD_LIBRARY_PATH`).
- **The starter loads.** The shell reads the libraries, joins them to the program and
  maps them before it starts. A program still can never make code of its own.
- **A library has no authority.** Its code acts with the rights of the program it is in.
- **The permission is a list of pairs**: this program may use this library, each known
  by its content. The libraries shipped with the system are for all. For a single run
  the owner types `--lib`.
- **Each program gets its own copy in memory, at first.** That does away with who pays
  for shared pages and with a side channel between programs, and costs little: figures
  in section 10. The *file* is shared, not the memory.
- **A library cannot replace another's functions**, `libc`'s least of all.
- **No change to the kernel's ABI.** Static programs stay the default.

## 2. What a shared library is here

An ELF file of type `ET_DYN`, position independent, with a name (`DT_SONAME`), that a
starter joins to a program.

**How it is loaded.** `MAP` never gives execute; only `MAP_INTO`, by who holds
`CONTROL` on the program's domain, does (`abi/src/lib.rs`). So the starter:

1. reads the program and the libraries whole, and hashes them;
2. checks each as it checks a program today;
3. chooses an address for each;
4. finds the value of every reference;
5. copies the segments into new memory, writes the values, and maps code
   read-execute, constants and the relocated tables read-only, and data read-write.

**Most of it exists.** The loader gives a list of (place, eight bytes to write) for each
segment, and `user/src/spawn.rs` writes them before it maps (`loader/src/elf.rs`,
`Relocations::iter`). A reference to a symbol is one more entry of the same kind. What
is new is finding the symbol.

| Who finds the symbols | For | Against |
|---|---|---|
| A linker inside the program, as on Linux | A hostile file is parsed with the program's rights only | It holds places for good: a mapping made with `MAP` lives as long as its capability, so read-only tables cost one or two of 64 places for each library |
| **The starter, in a crate with no `unsafe` and no system calls** | **No place in the program's table**; read-only tables as today; one linker, tested and fuzzed on the host | A hostile file is parsed by the shell |
| A helper program with no rights, for each start | Best of both | One more of 16 domains and one more image |

**Recommended: the starter**, as it does for programs already. What a hostile library
could gain there is a wrong value in the program that was going to run it anyway, or a
panic that ends the shell. Because the crate is pure, it can move into a helper later
without another change.

## 3. The permission

### 3.1 What it is for

A library is not a secret and not a right. **The list protects programs from
libraries**, and only partly libraries from programs:

| It does | It does not |
|---|---|
| A program gets exactly the code it was allowed, whatever was put in its place on the disk | Limit what a program can do. It can carry its own copy of any code; only its capabilities limit it |
| A library with a known fault is taken from all programs in one place | Find programs that hold a copy of it inside |
| A library meant for one program is not given to others by the system | Keep it secret. Who may read the file can read it |

### 3.2 The form

| Option | For | Against |
|---|---|---|
| By library: "anyone may use it" | Little to keep | Any program can be made to take it |
| By path: "`/bin/png` may use `/lib/libz.so`" | Survives a rebuild | Whoever can write either file changes what runs |
| By signature of one maker, as macOS does [1] | No list | Nobody signs programs here; keys to look after |
| **Pairs, each by the SHA-256 of its content** | Exact | A rebuilt program must be allowed again |

**Recommended: pairs by content**, with two ways to keep that bearable:

- **`any`** for a library that the owner wants every program to have;
- **`run --lib FILE`**, for one run. The owner has typed it, so nothing is written
  down. It is the way for development.

**The libraries shipped with the system** (`libc`, `libm`) are for any program.

### 3.3 Where the list is

| What | Where | Who can change it |
|---|---|---|
| Hashes of the shipped libraries | In the kernel image, which Secure Boot covers. The files are on a volume, since no kernel image may hold a C program | Who builds the image |
| The owner's list, and a copy of each library on it | `.nacre/` in the pool, which the volumes work already keeps for the shell | The `library` commands alone |

- `write`, `copy`, `remove`, `rename` and `fetch` refuse `.nacre`. A program is never
  handed that folder, nor the pool's top folder for writing
  (`docs/design-volumes.md` 5.2).
- **`library add` takes a copy**, kept under its hash. If the file it came from is
  replaced, or was on a stick that is gone, nothing changes.
- The hash is checked at every start, over the bytes that are then used.
- Somebody who writes the drive from another system can change the owner's list, as
  they can change the programs. The shipped libraries they cannot change unseen.
- A damaged list is not used at all, as with aliases. Programs that need only the
  shipped libraries still start.

### 3.4 What is refused, and how it is said

The program does not start, and the message says what to do:

```
png needs libz.so.1, which it may not use
    library allow libz.so.1 /bin/png
png needs libz.so.1, and no library of that name is here
    library add FILE, or run --lib FILE /bin/png
png is not the file that was allowed libz.so.1: it has changed since
libz.so.1 in .nacre is damaged: its content is not what was added
libfoo.so needs the function deflateInit2_, which libz.so.1 does not have
libfoo.so changes its own code (text relocations): build it with -fPIC
libfoo.so has thread-local data of a kind not taken here: build it with nacre-clang
```

## 4. Existing habits

| Habit | Here |
|---|---|
| `cc -fPIC -shared -o libfoo.so` | **Works**, with `nacre-clang` as `cc` |
| `-lfoo`, `-L` | **Works** at build time, against a sysroot |
| `DT_NEEDED`, `-Wl,-soname` | **Works.** The name asked for is matched with the soname of what the program may use |
| `libz.so.1` beside `libz.so.2` | **Works**: two names. Two builds with one soname: the program's entry says which, by content |
| Symbol versions (`zlib` and others use them (memory)) | **From stage 2**: a reference that names a version is bound to that version or refused. Until then a file that asks for one is refused, not guessed at |
| `dlopen("libfoo.so")`, `dlsym`, `dlerror` | **Works another way**: it finds what was handed over at the start (section 7) |
| `dlopen("/usr/lib/libfoo.so")` | The last part of the path is the name looked for |
| `dlclose` | Does nothing, as in musl [2]. The library stays until the program ends |
| rpath, runpath | **Ignored**: libraries are found by name in the list, not by folder. Many builds write one, so it is no error |
| `LD_LIBRARY_PATH` | **Ignored.** The environment is data and grants nothing. Use `run --lib` |
| `LD_PRELOAD` | **Refused by design**: it lets who sets a variable put code into a program. The library can be linked in, or `-Wl,--wrap` used |
| Replacing `malloc` by linking another one first | Does not reach the other libraries (section 6). Build `libc` so instead |
| Lazy binding | Everything is bound before the start. A missing function is found then and not in the middle of a run |
| `ldd` | `library needs FILE` |
| Making code at run time, JIT | Refused, as today |
| C++ libraries | Not yet: they need a C++ run-time library, unwinding tables and a looser rule than section 6 |

**`nacre-clang`** is the pinned clang with our target, sysroot and start code, and
`-fPIC`, `-femulated-tls`, `-fno-direct-access-external-data` [3] and `-z now`. The third of
these keeps a program from holding its own copy of a library's variable, which the
starter refuses (`COPY` relocations). `configure` must be told that it
cross-compiles. Whether libtool makes shared libraries for a system name it does not
know is unverified, and likely needs a small patch.

## 5. Memory: a copy for each program, or one for all

| | **Each program its own copy** | One copy for all |
|---|---|---|
| Who pays | The program, from its budget, as for its own code | Somebody who outlives every user |
| If that budget is destroyed | The program is gone anyway | Every user faults at its next use |
| Side channel | None new | One program can time which parts of the code another runs (FLUSH+RELOAD [4]) |
| Withdrawing it | Ends with the program | `REVOKE` stops it everywhere, and the users fault |
| Memory | About 300 KiB for each more program that uses all of Lua (section 10) | Less, by most of that |
| New code | None: it is how programs are loaded | Keeping objects, counting users |

**Recommended: a copy for each.** `full` lets two programs run at once, so sharing would
save a few hundred KiB on a PC. It can be added for a chosen library when a measurement
asks for it, and no program would notice.

**If it comes**, this holds, and needs no kernel change:

- one object can be executable in two domains with nobody left who can write it. The
  kernel's host test `one_object_is_code_in_two_domains_and_need_stay_writable_nowhere`
  shows it. The kernel does not *enforce* it: who made the object must delete the
  capability it was written through;
- **the payer must be an ancestor of every user's budget.** The shell is that for all it
  starts, and when it ends they end too. One program must never pay for another's;
- the first libraries to be kept out are those that handle keys;
- the owner accepts the side channel for each library named, not for all at once.

**Replacing a file** changes nothing for a running program, in either case: it was read
before the start. The next start checks the hash.

## 6. Which function a name means

On Linux the first library that has a name wins, for the whole program, so one can take
another's place. macOS [5] and Solaris' direct binding [6] record where each name comes
from.

| Option | For | Against |
|---|---|---|
| First one wins, as on Linux | Every trick works | One library can quietly replace `malloc` or a check in another |
| **Bound to where it was asked from** | What was linked is what runs | Tools that replace functions do not work |

**Recommended: the second.** A reference from a file is looked for:

1. in the file itself;
2. in the libraries it names as needed: the system's first, so that no other
   library takes the place of `libc`'s functions by being named before it,
   then the others in its order. A name that two of those others have is
   refused. A name of a symbol version asked of a library is looked for in
   that library alone;
3. in the program. This is how a plugin calls the program that loads it, and Lua's C
   modules need it.

If nothing has it the start is refused, unless the reference is weak. A library may
have a function with the same name as one in `libc` (many carry their own `strlcpy`).
It is then used by that library alone.

**There is one `libc` in a program.** It holds the heap, open files and `errno`, so a
second copy inside a library would break both. A library that carries one is refused
(it is known by a mark).

**Placement and W^X.**

- Every library gets a random address of its own at each start, as programs do.
- Code holds no addresses. A library whose code would have to be changed is refused.
- Tables of addresses are written before they are mapped, then mapped read-only. This
  is what OpenBSD does with the GOT and PLT [7], and here nobody in the program can turn
  it back, since there is no call for it.
- No place in the program's table is used. The shell needs one for each segment, for as
  long as it takes to fill it.

**Before `main`:** the libraries' start functions are run by the C start code, those a
library needs before its own, from a table in the start block. The block goes to version
2, which `start/` has kept a word for. A circle of needs is refused.

## 7. `dlopen`

| Option | For | Against |
|---|---|---|
| **Everything handed over is mapped before the start; `dlopen` finds it there** | No new way in; the same checks | Memory for what may not be used |
| The starter serves requests while the program runs | Loads on demand | The shell must answer while it waits; a program can keep asking |
| A loader service for the machine, as in Fuchsia | One place | It would hold `CONTROL` over every program: it could start a thread in any of them. **Refused** |

**Recommended: the first.** `dlopen` of anything else answers `NULL`, and `dlerror` says
`libfoo.so was not handed to this program; run --lib FILE`. The second may follow when a
program needs it; Python, with its many modules, can be built with them inside.

**Code from a file the program can read stays data.** It can read a `.so` that it was
handed with `--read` and cannot run it.

What `dlopen` may find must be allowed like any other library. Since the program file
does not name it, everything the list allows *that program by content* is mapped. What
is allowed to `any` is mapped only if something names it as needed or with `--lib`.

## 8. Programs that start programs

A program that starts others is a starter itself, for them. It has the budget and holds
`CONTROL` on its children, so it can put any code into them already. Therefore:

- **the list is the shell's**, for what the shell starts. It cannot bind what a program
  does with its own children, and must not claim to;
- a program that is to start dynamic programs is handed the library *files*, read-only,
  with `--lib`, and uses the same crate for its children;
- the child gets no right that its starter lacks. That does not depend on libraries.

`posix_spawn` with dynamic programs therefore waits for stage 4 here.

## 9. Thread-local data

There is no thread register (`docs/design-posix.md` 7 and 11). So:

- **`-femulated-tls`** [3]: each access is a call, `__emutls_get_address`, which `libc`
  has once for the program;
- a file with a TLS segment is refused, whatever its model;
- `errno` is a plain variable today and must be reached through a function before the
  first library is built, or every library would need building again when threads come.

If the owner later gives the kernel a thread register, which **is** a kernel change,
libraries can use the compiler's own. They would all have to be built again. Until
then no promise is made that a library works with a later release of the system.

## 10. What it is worth

From the Lua program that is already built at this commit (x86-64; AArch64 is within a
few per cent), by its link map. Only sections were counted; nothing was run.

| Part | Code | Constants |
|---|---|---|
| Lua itself | 189 KiB | 11 KiB |
| picolibc's `libc`, the part Lua uses | 14 KiB | 3 KiB |
| picolibc's `libm`, the same | 15 KiB | 11 KiB |
| Our `libc` in Rust, and the Rust library under it | 26 KiB | 17 KiB |
| **In memory, whole pages** | **252 KiB** | **60 KiB**, and 4 KiB of data |

- **As memory it is worth little.** A shared `libc` would save under 90 KiB for each
  further program that runs at the same time, less about 12 KiB for its own tables and
  page tables (estimate). A whole `libc.so` is larger than the part Lua uses, because
  the linker can no longer leave out what one program does not need. **One program alone
  gets bigger.**
- **On disk** it saves the same amount for each program.
- **What it is worth is the way in:**
  - software that is built as program and libraries builds without being changed;
  - plugins: Lua's C modules, later Python's;
  - a library with a fault is replaced once, not in every program that holds it;
  - a licence such as the LGPL is simpler to follow (memory).

**If we stay static**, all of `docs/design-posix.md`'s programs can still be built.
Plugins are linked in by hand, each program is built again for every fault in a library,
and builds that insist on `.so` files are patched one by one. **Static stays the default
for what we ship**: one file, one hash, nothing to go missing.

## 11. How others do it

| System | How | Taken | Left |
|---|---|---|---|
| **Fuchsia** | A linker in each program asks a *loader service*, given by its starter, for a name and gets a memory object [8]. To make an object executable takes a special right [9] | The name goes to whoever started the program; no path | The service for loading at run time |
| **Genode** | A linker in each program; libraries come as named read-only modules from the parent, and preloading is set in the program's configuration [10] | The parent decides | The configuration files |
| **OpenBSD** | Paths, `LD_LIBRARY_PATH` and `LD_PRELOAD`, ignored for programs with raised rights [11]. GOT read-only; `libc` is linked again in random order at each boot [7] | Read-only tables. A random order inside a library is an idea for later | Searching folders |
| **macOS** | Library validation: a program loads only libraries signed by Apple or by its own maker, and an exception must be asked for [1] | Who may load what is a property of the pair, and a clear message | Signatures of makers |
| **SELinux** | Labels on files say who may execute them; `execmod` is the permission to run code that was changed after loading, which text relocations need [12] | Refusing text relocations | Labels: they follow the file, not its content |

## 12. Stages

New line names are proposals. **None needs a change to the kernel's ABI.**

| Stage | Content | Ends with | Tests |
|---|---|---|---|
| **1. A plugin** | The linker crate; `run --lib`; `dlopen`, `dlsym`; start block version 2; `errno` through a function. The program carries `libc` whole and lends it to the library (rule 3 of section 6), so no `libc.so` yet | **Lua loads a C module it was handed**, and refuses one it was not | Host: each refusal of 3.4; hostile tables, counts and circles; a fuzz target. `x86-full-lib-plugin`, `x86-full-lib-refused` |
| **2. Ordinary programs** | `libc.so` and `libm.so` with their hashes in the image; `DT_NEEDED`, sonames, versions; `nacre-clang` and the sysroot | **zlib and a program that uses it, from an unchanged `configure` and `make`** | Another `libc.so` of the same name is refused; a library with a second `libc`; order of start functions. `x86-full-lib-needed` |
| **3. The list** | `library add`, `allow`, `deny`, `remove`, `list`, `needs`; `.nacre/` | **A program starts with no `--lib`** because it was allowed | A changed program; a changed library; a damaged list; a restart. `x86-full-lib-list` |
| **4. Programs that start programs** | With `posix_spawn` | A child with a library | `x86-full-lib-spawn` |
| only if measured | One copy for all, for chosen libraries; `dlopen` at run time; C++ | | |

Stage 1 is useful alone: it gives plugins and needs neither a list nor a `libc.so`. The
order of the POSIX stages does not depend on 2 to 4, so files (its stage 3) can come
first.

### 12.1 Stage 1 as built

`linker/` (no `unsafe`, fuzz target `linker`), `run --lib [NAME:]FILE` (4 at
most, 4 MiB together), `posix/libc/src/dl.rs`, start block version 2
(`start/`), `__errno_location`. Lua is linked with `--export-dynamic` and the
whole of the C library it is built with, which is the part of picolibc that is
vendored: 23 KiB more of the program. A function outside that part is refused
as missing. Where stage 1 is narrower than the text above:

- At most 4096 symbols, 8192 relocations and 256 start functions in a
  library, and 4096 symbols in a program that lends: the shell has little
  memory left beside a program and its libraries, and these keep the joining
  under 1 MiB (`linker/tests/memory.rs`).
- Tables in an executable segment are refused: link with `-z separate-code`.
- A library with `DT_NEEDED` is refused, so circles of needs cannot be.
- It must be linked with `-z relro -z now` (a table of addresses that would
  stay writable is refused) and with `DT_HASH` (`--hash-style=sysv` or `both`),
  which says how many symbols there are.
- A library with functions to run at its end is refused.
- `__emutls_get_address` is not there yet, so a library built with
  `-femulated-tls` that has thread-local data is refused as missing it.
- A library is known by its soname, or else its file's name. `dlopen` takes the
  last part of a path; `dlopen(NULL)` answers `NULL`.
- `dlsym` looks in a table of the start block, which the starter wrote: the
  program reads no table of the library's file.

What one would type:

```
> run --lib /lib/vector.so --read /test.lua /bin/lua /test.lua          (stage 1)

$ CC=nacre-clang ./configure --host=x86_64-nacre && make                (on the build machine)

> run /bin/png /in.png                                                  (stage 3)
png needs libz.so.1, which it may not use
    library allow libz.so.1 /bin/png
> library add photos:libz.so.1
libz.so.1 is added (sha256 91ab44e0...); no program may use it yet
> library allow libz.so.1 /bin/png
png (sha256 5c02d7f1...) may use libz.so.1
> library list
libc.so.1   shipped        any program
libm.so.1   shipped        any program
libz.so.1   91ab44e0...    png
> library remove libz.so.1
png will not start without it; type it again if you mean it
```

### 12.2 Stage 2 as built

`scripts/posix-sysroot.py` makes the sysroot: `libc.so.1` (the C of `posix/`
and the Rust of `posix/libc`, linked as one), `libm.so.1`, `crt1.o`, headers,
`nacre-clang` and `nacre-ar`. `scripts/lib-needed.py` then builds zlib 1.4 with
its own `configure` and `make`; its source is downloaded and checked by
SHA-256, and is not in this tree. x86-64 only.

- A program made by `nacre-clang` needs `libc.so.1`. Where the two shipped
  libraries lie: `lib/libc.so.1` and `lib/libm.so.1` of the program's volume.
  The shell takes them only with the SHA-256 the kernel was built with
  (`NACRE_LIBC_SHA256`, `NACRE_LIBM_SHA256`); a build without them ships none.
  Another library of either name is refused, and a program that carries its
  own C library takes neither.
- **A kernel newer (or older) than the libraries on the drive** has another
  hash. The program is not started, nothing else is affected, and the shell
  says: `/lib/libc.so.1 is not from the version of Nacre that is running: copy
  this version's libc.so.1 there`. A drive whose kernel is replaced must have
  its two libraries replaced with it; no older one is accepted. A missing one
  is said with the place it belongs. Programs that carry their own C library
  are not affected.
- Other libraries are still named with `--lib`, at most 4 and 4 MiB with the
  shipped ones. A library is known by its soname, or else its file's name
  (zlib's `configure` sets no soname for a system it does not know).
- At most 8 `DT_NEEDED` in a file (one named twice is one) and 256 symbol
  versions in it, defined and asked for together. Circles are refused. Start
  functions of the needed run first.
- The limits of 12.1 hold for each file, and besides them, for the program and
  all its libraries together, 4096 symbols, 4096 relocations and 256 versions.
  Wiring them at those limits takes up to 1,004 KiB of the shell's heap,
  measured on the heap the programs have (`linker/tests/memory.rs`, on
  `rt/src/blocks.rs`). The shell may have little more than that, so **before it
  wires it asks for the room**, worked out from the counts
  (`nacre_linker::room`), beside the program's own pages, and says `no room to
  start it` if it cannot have both. A small program asks for some 70 KiB. The
  room left under the limits:

  | | Symbols | Relocations |
  |---|---|---|
  | zlib's `example`, `libz.so`, `libc.so`, `libm.so` together | 329 | 420 |
  | Lua as built today (it lends; the loader applies its own) | 330 | 733 |
  | SQLite 3.55.0 alone, as a library with `SQLITE_OS_OTHER` | 289 | 830 |

  SQLite's was built and counted once, not kept: without its own layer for
  files, which needs headers that are not here.
- A program with a C library of its own takes none of the system's.
- **A file given with `--lib`, like the program's own file, is taken as it is at
  the start; a library on the list is Nacre's own checked copy** (12.3). So a
  program that may write a folder can change what a later `run --lib` loads from
  it. `--lib` is the owner's word for one run, `library add` the way for lasting
  use (decision 1 of 14).
- Before the first file is parsed the shell asks for a fixed room, 128 KiB
  (`nacre_linker::PARSE_ROOM`), and says `no room to start it` without it.
- A shipped library has no `DT_FINI_ARRAY`: `exit` of `libc` walks its own.
- `configure` is told `CHOST=x86_64-nacre`; `--host` is not an option of
  zlib's. No patch. libtool is still untried.
- `libc.so.1` has only what zlib and its programs call beyond what Lua did
  (`printf` and its like, `memmove`, `strcat`, `strrchr`, `fileno`, `perror`,
  and an `fcntl` that changes nothing). Much of a whole C library is not there.
- `nacre-clang` does not build a program that needs no library (`-static`).
- A program's own end functions are registered with `atexit`, which takes 32.

### 12.3 Stage 3 as built

`library list`, `add`, `allow`, `deny`, `remove` and `needs`. What the list holds
and what a change to it means is `linker/src/list.rs` (no `unsafe`, host tests, fuzz
target `liblist`); reading, writing and the start are `user/src/bin/shell/library.rs`.
The list is `.nacre/libraries` of the pool, the copies are `.nacre/lib-<SHA-256>`.
No change to the kernel's ABI or the disk format.

```
library add <file>                  keep a copy; no program may use it yet
library allow <name> </path>|any
library deny <name> </path>|any|@<hash>
library remove <name>|all
library list
library needs <file>
```

A start takes, without `--lib`: each library the program needs, and each that those
need, its own before the one for any program; and each it was allowed **by name**,
which is how a plugin gets to `dlopen`. One allowed to `any` is handed only where it
is needed. `--lib` comes before the list.

**Who can change the list.**

- The `library` commands, typed by the owner. Every other command of the shell
  refuses a change in `.nacre`, with a volume's name in the path or without.
- No program the shell starts: it gets the console, its budget and read-only copies of
  files, and no way to the file service. **Where a program is handed folders for
  writing (`--write`), neither the pool's top folder nor `.nacre` or anything in it is
  handed over for writing** (`docs/design-volumes.md` 5.2; `docs/design-posix.md`):
  the shell refuses the command, and a program reaches only what is below what it was
  handed. `x86-full-lib-list` tries both.
- **No stick.** The list and the copies are read from the pool through the shell's own
  grant alone. A stick's `.nacre` is a folder like any other and is not looked at. A
  program that is on a stick is judged by the pool's list, by its content.
- Somebody who writes the drive from another system can change it, as they can change
  the programs. The digest at the end of the file finds damage, not such a person.

**Names.** A soname is the file's own word. One is listed only if it is 1 to 64 of
letters, digits and `._+-`, does not begin with `.` or `-`, is not `any` or `all` and
is not a shipped library's. A path is kept and printed as printable ASCII, the rest
as `?`. Look-alikes within ASCII (`l` and `1`) are not told apart by the name.

**Hashes.** `add` and `allow` say the whole SHA-256. `library list` and what else
names a line of the list say its first 16 digits, and more where two on the list
begin alike: somebody who makes both files can make 16 digits agree in about 2^32
tries, so they are not for judging that two files are one. Every check is of the
whole hash: which program a pair is for, whether a copy is what was added, whether
a library is shipped.

**Paths.** A program on a stick is kept with the volume's name (`STICK:/bin/png`),
one of the pool without, so that `deny /bin/png` does not take from a stick's. `deny`
means what the file at the path holds now and what was allowed at that path; where
the file cannot be read, a stick that is away for one, the path alone.

**What is refused, and how it is said.** The program is not started:

```
png needs libz.so.1, which it may not use
    library allow libz.so.1 /bin/png
png needs libz.so.1, and no library of that name is here
    library add FILE, or run --lib FILE /bin/png
/bin/png is not the file that was allowed libz.so.1: it has changed since
    library allow libz.so.1 /bin/png
libz.so.1 in .nacre is damaged: its content is not what was added
    library add FILE
the library list cannot be read, so nothing on it is allowed
    library remove all
```

| Case | What happens |
|---|---|
| The program's file is changed | It is another program: refused, or for one that only takes plugins, started without them and told |
| The library's file is changed, or gone | Nothing: the list has a copy. `add` of the new one is another build, which nothing may use yet |
| The copy is damaged | Refused; `add` of the same file writes it again |
| The list is damaged or cut | None of it is used. Programs that need only shipped libraries, or take plugins, still start. `library remove all` puts it aside as `.nacre/libraries.damaged` and deletes every copy |
| Power is cut in `add`, `allow`, `deny` | The list is replaced whole in one durable commit: the old or the new. The copy is written before the list names it |
| Power is cut in `remove` | The list first, then the copy: at worst a copy nothing names |
| Two builds of one soname | Both are listed. A program has at most one; its own comes before `any`'s; the commands ask for `name@<hash>` where the name is not enough |
| After `off` | The list cannot be read; a program that needs it says that files are off |
| `restore` of the list or a copy | Refused, as every change in `.nacre` is: an earlier list, with what was since denied, is not brought back from the shell. `restore` of a library's own file changes nothing on the list |
| `keep` | The list and the copies cannot be named to it. It is not needed for them, and it is no protection for a `--lib` file: a program that may write its folder can still write into a kept file (`docs/design-shell-files.md`) |

**Bounds.** 32 libraries, 256 pairs, 4 libraries allowed to one program by name, a
file of at most 96 KiB. A start takes at most 4 libraries and 4 MiB, shipped ones
included, as before; `allow` counts what the program would then take, the shipped
ones and what libraries need among them, and refuses what would not start.

**The shell's memory.** A shell that runs out of heap ends, so it asks for the room
first, and says `no room to start it` where there is none: 64 KiB before it looks at
what a program needs, and 768 KiB before the list is read, at a start and at each
`library` command (`linker/tests/memory.rs` measures both: 24 KiB, and 560 KiB for
the fullest list).

**`remove` and `deny`** say which programs will no longer start, which will start
without the library and which may not start. `remove` does nothing the first time
where somebody loses by it: type it again. That it is the same command of the same
list is checked. `deny` takes away at once: it is the safe side, and `allow` undoes
it. `deny` with a path also takes what was allowed to earlier content at that path.

**What a start costs.** SHA-256 in software: 4.3 ms for each MiB on the development
Mac (Apple arm64, release build); not measured on x86-64, where it is likely slower.
Each file is hashed once a start: each library, and the program too where the list is
looked at. zlib's `example` with `libz.so`, `libc.so` and `libm.so` is well under
1 MiB: a few ms. The most there can be, 4 MiB of program and 4 MiB of libraries, is
8 MiB hashed: 35 ms on the Mac. A program that needs no library and lends no names is
not hashed.

Where this differs from the text above:

- `allow` takes a program's path, which must be there: it is read and hashed.
- `any` is every program that needs the name, also one from a stick, and one added
  later.
- `allow` refuses a program that needs no library and lends a plugin no name.
- The message for a changed program says the path as typed, and is by path: a changed
  program at another place is told only that it may not use the library.

## 13. What changes in `docs/design-posix.md` 12.1

| There | Here | Why |
|---|---|---|
| One copy of the code for all programs, paid for by the shell | A copy for each program | Little is saved; a payer to get right and a side channel are avoided |
| A linker in the program | In the starter | No places used; the tables can be read-only without tricks |
| A library with a name of `libc`'s is refused | It keeps it to itself | Many libraries have such names |
| The list is in the image | Only the shipped hashes are; the owner's list is in `.nacre/` | A new library must not need a new kernel image. That folder did not exist then |
| Shared libraries before files | Stage 1 here, then either | Little depends on the rest |

## 14. Decisions of the owner, and sources

All four answered as recommended (2026-12-30).

| # | Question | Recommended | What follows |
|---|---|---|---|
| 1 | Who may use a library? | **A list of pairs, by content.** Shipped libraries are for all; `--lib` for one run | A program that is built again must be allowed again |
| 2 | One copy in memory for all programs, or one each? | **One each**, until a measurement asks for more | Some hundred KiB more for each program; no side channel, and nobody's library disappears under them |
| 3 | May one library take the place of another's functions, as on Linux? | **No**, and no `LD_PRELOAD` | Some tools for debugging and other `malloc`s need building in |
| 4 | How far now? | **Stage 1 (plugins), then the POSIX layer's files, then stages 2 and 3** | SQLite does not wait for it; ordinary `configure` builds with libraries come after |

Read in December 2026.

1. Apple, library validation: <https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.security.cs.disable-library-validation>; hardened runtime: <https://developer.apple.com/documentation/security/hardened-runtime>
2. musl, differences from glibc: <https://wiki.musl-libc.org/functional-differences-from-glibc.html>
3. clang's options: <https://clang.llvm.org/docs/ClangCommandLineReference.html>
4. FLUSH+RELOAD: <https://eprint.iacr.org/2013/448>
5. On interposition, `-Bsymbolic`, copy relocations and macOS' two-level names: <https://maskray.me/blog/2021-05-16-elf-interposition-and-bsymbolic>
6. Solaris, direct bindings: <https://docs.oracle.com/cd/E23824_01/html/819-0690/aehzq.html>
7. OpenBSD, innovations: <https://www.openbsd.org/innovations.html>
8. Fuchsia, program loading: <https://fuchsia.dev/fuchsia-src/concepts/process/program_loading>
9. Fuchsia, executable objects: <https://fuchsia.dev/reference/syscalls/vmo_replace_as_executable>
10. Genode, its linker: <https://github.com/genodelabs/genode/blob/master/repos/base/src/lib/ldso/README>; read-only modules: <https://genode.org/documentation/genode-foundations/24.05/components/Common_session_interfaces.html>
11. OpenBSD, `ld.so`: <https://man.openbsd.org/ld.so.1>
12. SELinux: <https://akkadia.org/drepper/selinux-mem.html>, <https://github.com/SELinuxProject/selinux-notebook/blob/main/src/object_classes_permissions.md>

**Not verified:**

- How large a whole `libc` is. That ours, partly Rust, can be linked as a `.so` is
  shown by stage 2 (127 KiB).
- That a program can carry all of `libc` and lend it to a library with our link script.
  **Stage 1 depends on it, and should try it first.**
- That libtool makes shared libraries for a system name it does not know. zlib's own
  `configure` and `make` do (stage 2).
- That the hash of a shipped library is the same from every machine and clang. It was
  from two directories of one; the image is built after the libraries, from the same
  run.
- How much a program's start slows when several libraries are read, hashed and joined.
- The saving in section 10 is an estimate from sections and page sizes, not a
  measurement of memory.
- That the volumes work on `.nacre/` is as described: read on `origin/volumes-4`, which
  is not merged into the branch this note is on.
