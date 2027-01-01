# A Rust `std` for Nacre

Status: **S0 and S1 approved 2026-12-31**. S0 is built (section 8), S1 in part (section 9); S2 and later are a plan, not approved. Written 2026-12-31. Its
first user is Wasmtime's compiler (Cranelift)
as a program on Nacre with no rights, so that a plain `.wasm` runs like any other program
(`docs/design-wasm-programs.md` sections 2 and 3, on the branch `wasi-design`). It follows `docs/design-posix.md` 3.2,
which put a Rust `std` target second, after C. Sections 1 to 7 are as written before anything was compiled; where
section 8 says otherwise, section 8 holds.

Marks:

- **[R]** read in a source: this repository at `c50ccc82`; the crates of Wasmtime 48.0.11 and Cranelift 0.135.11 as cargo
  keeps them; Rust's library source (the `rust-src` of a nightly toolchain, date not checked).
- **[M]** measured: a count made while writing, or a figure of the W0 trial as `design-wasm-programs.md` gives it.
- **[G]** a guess, an estimate, or a thing remembered and not checked.

Nothing was compiled or run for sections 1 to 7.

## 1. Which way

| | A. A target of our own, `-Z build-std`, a platform layer added to `std` | B. `std`'s Unix layer over our C library | C. No `std`: patch the compiler's glue to `no_std`, or a `std`-like crate |
|---|---|---|---|
| What is written | New files under `library/std/src/sys` for `target_os = "nacre"`, and one arm in each `mod.rs` that picks a platform. No `target_family` | The `libc` crate's declarations for Nacre, the Unix layer's special cases, and in C: pthreads, TLS keys, `errno`, much of POSIX that `posix/` does not have | A fork of four Wasmtime crates, or of every crate that says `use std` |
| Size | 3,000 to 5,000 lines of Rust **[G]**. For scale, the files of other small systems in `std`: Hermit 1,743, Motor 2,247, Solid 2,774, Xous 4,363, UEFI 5,638 lines **[M]**; Hermit and Motor keep more in a crate outside | More than A: the C side is the larger part **[G]** | 2,000 to 6,000 changed lines **[G]** (`design-wasm-programs.md` 2.2, way A) |
| Each Rust release (every 6 weeks) | Ours are new files; what breaks is `std`'s inner interfaces. 1 to 3 days **[G]**, and a release may be skipped, since the compiler is pinned | The same, plus the `libc` fork | Each **Wasmtime** release moves Cranelift's interfaces |
| Other crates | Build unchanged; those with code per system see an unknown one and take their portable path or refuse | `target_family = "unix"` makes crates take Linux's path: Wasmtime would want `mmap` and signals **[G]** | Each needs its own patch |
| Who gains | Every Rust program | Every Rust program, and a C runtime comes with each | Only the compiler |

**A.** B says something false about the system to every crate. C keeps Wasmtime as a fork for good, where it changes most.

How fast `std`'s platform layer moves: at least 300 commits have touched `library/std/src/sys` since 2026-07-01 **[M]**
(GitHub's API, three full pages of 100, not counted further). Most are other systems'. The latest release is 1.101.0
(2026-12-24) **[M]**.

### 1.1 What "nightly" means for the rest of the repository

`-Z build-std` and a target file are unstable features **[R]** `design-posix.md` [13]. The repository's
`rust-toolchain.toml` says `stable`, not pinned **[R]**.

- The `std` build gets **a directory of its own with its own `rust-toolchain.toml`** (as `posix/` is a workspace of its
  own). Nothing else changes: the kernel, the programs and CI stay on stable.
- In it, either a **pinned stable** release with `RUSTC_BOOTSTRAP=1` (the switch Rust's own build uses to allow unstable
  features; the Rust project does not promise it) or a **dated nightly**. **Recommended: pinned stable** **[G]**: the
  library source is that of a release, and it moves only when we move it.
- A program for Nacre is built by that toolchain. A program that must also build with the floating `stable` cannot use
  the `std` target; it stays `no_std`.
- Adding `nacre` to the list in `library/std/build.rs` is needed, or every dependency would have to declare
  `#![feature(restricted_std)]` **[R]**.
- A target file instead of a built-in target may need more unstable switches in newer cargo **[G]**.

### 1.2 Where the patched source lives

**Nowhere in the tree.** The tree holds our new files and a small patch of the existing ones. A script copies the
library source that `rustup component add rust-src` installed for the pinned release into `target/`, checks the SHA-256
of every file the patch touches against a list in the tree, applies it, and builds against the copy.

- Vendoring the library instead: 81 MB on disk **[M]** (the nightly copy), in every clone, for a diff of a few hundred
  lines.
- Licence: MIT or Apache-2.0 **[G]**. `THIRD-PARTY-NOTICES` of a shipped program names it.
- `build-std` also builds `std`'s own dependencies (`compiler_builtins`, `hashbrown` and others) from crates.io, pinned by
  `library/Cargo.lock` **[R]** (the file is there; that cargo verifies against it is **[G]**). They are outside code and
  go through the same checks as `tls/`'s: names, versions, checksums, licences. Their licences are not read here.
- How cargo is told to use the copy is **not verified**: a variable cargo keeps for its own tests, or a private sysroot.
  S0 settles it.

`std` must not depend on `user` or `rt`. As other systems do (`hermit-abi`, `moto-rt`), one small crate of ours,
`nacre-sys` (the calls and the start block, from `abi` and `start`), is its only new dependency; it needs the feature that
lets a crate be part of `std`'s build **[G]**.

## 2. What the compiler uses of `std`

Read by searching the sources for `std::` paths, not by reading each crate through, and `std`'s prelude is not seen by
such a search.

| Crate | Lines **[M]** | What it names **[R]** |
|---|---|---|
| `cranelift-codegen` | 122,115 | `thread_local!` and `Instant::now` in `timing.rs` (the `timing` feature); `std::sync::mpsc` for Souper harvesting only (`context.rs`, `souper_harvest.rs`). It has a `std` feature and is checked upstream without it |
| `cranelift-frontend` | 8,080 | nothing found |
| `regalloc2` | 14,260 | `thread_local!` and `std::thread` in its fuzzing module only |
| `wasmtime-internal-cranelift` | 33,521 | `HashMap`, `HashSet`; `Arc`, `Mutex` (a pool of compiler contexts, `compiler.rs`); `std::fs` to write CLIF to a folder when asked (`compiler.rs` near 1636); `std::path`. It switches `timing` on in `cranelift-codegen` |
| `wasmtime-environ` | 37,160 | `HashMap`, `Arc`, `PathBuf` |
| `wasmtime` | 119,344 | threads only with `parallel-compilation` (`engine.rs`, `run_maybe_parallel`), which stays off; its platform layer is chosen by the system, and an unknown one takes the hooks the program supplies (`runtime/vm/sys`), as W0 did without `std` |
| `cranelift-native` | 355 | `is_x86_feature_detected`. Not needed: the target is fixed (Pulley, or a named processor) |

**The translator needs no files.** It is our program: it reads the `.wasm` from a memory object it is handed, calls the
compiler, and writes into another. So the smallest `std` that runs it has:

| Needed | How |
|---|---|
| Heap | `rt`'s allocator over the program's budget |
| Arguments, exit code, error output | start block, status page, console |
| `Instant` | the kernel's monotonic clock, which needs no capability |
| Thread locals | one thread: plain statics |
| `Mutex`, `Once`, `Arc` | one thread |
| Random keys for `HashMap` | see 3 |
| `catch_unwind` | does nothing under `panic=abort` |

**May honestly answer "unsupported"** in that stage: files and folders, directories, the environment's changes,
`current_dir`, threads (`thread::spawn` returns an error, `available_parallelism` 1), processes, the network,
`SystemTime::now` (panics: there is no infallible honest answer), pipes, dynamic libraries.

Not proven by reading: that Wasmtime **with** `std` compiles for a system it does not know. W0 built it **without**. The
first thing S0 does is try.

## 3. Each module of `std`

The file logic is shared with C: `posix-logic` (1,963 lines, no `unsafe`) **[R]** already resolves paths among handed
folders, refuses to climb out, and holds removed-but-open files. `std::fs` sits on it, so the two answer alike.

| Module | Stands on | Cannot | What a program sees |
|---|---|---|---|
| `alloc` | memory objects, `ALLOCATE` and `MAP`, the budget | more than the budget | "memory allocation failed", and the program ends |
| `args`, `env` | the start block's `argv`, `envp` | `set_var` changes this program's copy only | as usual |
| `env::current_dir` | the library's own word, `/` | open anything not handed over. `set_current_dir` only within a handed folder | a relative path is taken from `/`, as in C |
| `env::current_exe`, `temp_dir`, `home_dir` | nothing | | `Unsupported`, or `None` |
| `stdio` | the console capability | no redirection until the shell can give one | as usual; end of input as C has it |
| `fs`, `path` | the file service, by the folders handed (`--read`, `--write`); single files as read-only memory | no path outside them; no symlinks, hard links, owners or modes; no file locks | `NotFound` outside; `PermissionDenied` or read-only; `Unsupported` for links |
| `time` | `Instant`: the kernel's clock. `SystemTime`: a wall-clock capability | without one there is no date | `SystemTime::now` panics with a message that says so. No start-block handle gives a clock today **[R]** `start/src/lib.rs` |
| `thread` | `THREAD_CREATE`, `THREAD_START`; a budget with a thread count | more than the budget's threads (4 by default, 64 in the machine) **[R]** `abi::limits` | `spawn` returns an error |
| `sync` | a futex in the library (a queue per address, sleeping on the thread's notification), and `std`'s own futex-based `Mutex`, `Condvar`, `Once`, `RwLock`, parking | a notification costs a capability place; a domain has 64 **[R]** | as usual |
| `process` | the parent's side of `spawn`: a budget to split, the seed for addresses | start anything without `--spawn` (`design-posix.md` 6); no `fork`; no other processes are visible | `Unsupported` until built |
| `net` | the network service, by a grant for addresses and ports | anything not granted; no IPv6; no Unix sockets. No start-block handle gives a grant today | `Unsupported`, later `PermissionDenied` outside the grant |
| signals | nothing; `std` has no signal API | | a program ends by `end`, as any |
| random | `fill_bytes` and `hashmap_random_keys` from the generator the shell lends every program it starts for a person (`start::kind::ENTROPY`, read only; `sys/random.rs`); without a handle or a seeded generator `fill_bytes` panics and the keys fall back to the addresses of a stack and heap value, as `std` does for systems without a source **[R]** `sys/random/unsupported.rs` | weak numbers are never given | the fall-back keys only slow down an attacker's chosen collisions: they are no secret |

## 4. Thread locals, panics, stacks, the allocator, W^X

**Thread locals.** The loader refuses `PT_TLS` **[R]** `loader/src/elf.rs`. Neither kernel saves a thread register for a
program: Arm clears `TPIDR_EL0` on the way into one and x86-64 does not allow the program to set the FS base
**[R]** `arch/aarch64/user.s`, `arch/x86_64/fpu.rs`.

- **One thread (S1):** `std`'s `no_threads` form, plain statics, as for UEFI **[R]** `sys/thread_local/mod.rs`. Sound only
  while `thread::spawn` fails.
- **Threads (S3), no kernel change:** the target says it has no thread locals, and `std` uses its key-based form; the key
  table of a thread is found by its stack's address (stacks at aligned places), as `design-posix.md` section 7 proposes.
  Slower than a register **[G]**.
- **Later, a kernel change:** save and restore the thread register, and the loader takes `PT_TLS`. Native speed; a
  decision of the owner, not needed for any stage here.

**Panics.** `panic=abort`, as the whole repository **[R]** `Cargo.toml`. The message goes to the console, the program ends
with a fault or a code. No unwinding tables are needed; the link script discards `.eh_frame` **[R]** `user/user.ld`.
`catch_unwind` catches nothing; a program that relies on it ends.

**Stacks.** A program from a file gets 128 pages (512 KiB) **[R]** `FILE_STACK_PAGES`; nothing is mapped below, so running
over it faults and the shell says so **[G]**. A thread's stack is a memory object mapped with the page below it left out,
which needs no `mprotect`. The compiler's recursion is not measured; S1 measures the deepest it gets (`rt/src/stack.rs`
does this today) **[R]**.

**Allocator.** `rt/src/blocks.rs` under a lock, behind `System`. One memory object a growth, so few capability places
**[R]** `rt/src/heap.rs`.

**W^X.** Nothing changes. `std` offers no way to make memory executable. The translator writes bytes as data; who maps
them executable, if ever, is the shell (`design-wasm-programs.md` 3.2).

## 5. Kernel, ABI, loader, limits

**Kernel and ABI: no change for any stage here.** Loader: none until native thread locals. What does change, each a
decision:

| # | What | Where | Why |
|---|---|---|---|
| D1 | A program file may be larger than **4 MiB** (`PROGRAM_MOST`), or the translator is loaded another way | shell | It will not fit: `w0-compile` is 18.5 MB unstripped, with the x86-64 backend too **[M]**; Pulley only and stripped, 6 to 10 MiB **[G]** |
| D2 | A program's memory beyond **16 MiB**, the shell's whole budget (`MEM_MOST`) | shell, root | Peak 14.5 MB for a 75 KB input, mostly the program itself **[M]**; `design-wasm-programs.md` 2.2 guesses 25 MB for 1 MB of input |
| D3 | Start block: a handle for an object to write the result into; later bytes for random keys, a wall clock, a network grant | `start/`, shell. A new version of the block, not of the ABI | 2, 3 |
| D4 | Thread count of a program's budget when it may have threads | shell (`SET_LIMITS`) | the default is 4 |
| D5 | A thread register, and `PT_TLS` in the loader | kernel, ABI, loader | speed of thread locals only. **Not now** |

## 6. Stages

Lines are guesses, tests included. x86-64 first, as the shell with files.

| Stage | Content | Lines | First program | Tests on GitHub |
|---|---|---|---|---|
| **S0. It builds** | the target file and link script; the pinned toolchain; the script that copies, checks and patches; `std` with heap, arguments, output, exit, everything else unsupported. A trial: does the compiler compile for it | 900 to 1,300 | `hello` with its arguments | a CI job that builds it (a few minutes **[G]**); the hash list checked; boot `x86-full-std-hello` |
| **S1. The translator** | `Instant`, one-thread locals and locks, random keys; D1 to D3; the `translate` program | 600 to 900, and about 200 for the program | `translate`: W0's `calc.wasm` to Pulley on Nacre | boot `x86-full-translate`: the output **byte for byte** what `w0-compile` writes on Linux (that the compiler is deterministic across the two is **[G]**), then run it |
| **S2. Files** | `fs`, `io`, `env` over `posix-logic` | 800 to 1,200 | a small file tool from crates.io, unchanged | `coretests` and `alloctests` on Nacre; the `std` tests of `io`, `fs`, `path`, `collections`, against a list of expected failures that only shrinks |
| **S3. Threads** | futex, keys, `spawn`, `join`, scoped threads; D4 | 700 to 1,000 | the translator with parallel compilation | `std`'s `thread` and `sync` tests; a loom model of the futex |
| **S4. Network and processes** | `net`, `Command`; the start-block handles | 1,500 to 2,500 | an HTTP client | with a refused address; a child that asks for more than its parent holds |

**Which of Rust's own tests can run.** `coretests` and `alloctests` need little beyond the heap. Its test harness can run
tests one after another without threads **[G]**. With `panic=abort` the usual way runs each test in a process of its own,
which we do not have: so `should_panic` tests are left out, and the first failing test ends its run **[G]**. The test
programs are far over 4 MiB **[G]**: they need D1, or are built in parts. Tests that need a network, processes, symlinks or
a clock of the day are on the expected list.

## 7. Recommendation

**Way A**: our own target, `std`'s platform layer added by a patch and new files, a pinned stable compiler for that
directory alone, no library source in the tree. Build S0 and S1 for the translator; S2 when a second Rust program is
wanted. No kernel or ABI change.

**Decisions of the owner:**

1. The way: A, or B or C of section 1.
2. A pinned stable with `RUSTC_BOOTSTRAP=1` (recommended), or a dated nightly.
3. The library source applied from `rust-src` and checked by hashes (recommended), or vendored.
4. D1 and D2: raise the program file and memory limits, and to what. The translator does not run without both.
5. D3: a new start-block version.
6. Unwinding stays out (`panic=abort`).
7. D5 is left until thread locals are shown to cost something.

**Largest risks**, all for S0 to settle: that Wasmtime with `std` does not build for an unknown system; that cargo cannot
be pointed at a patched library cleanly; that the translator's size and memory are worse than guessed.

## 8. What S0 found (2026-12-31)

**Built.** `rust-std/` (the compiler's pin, the target, the platform layer's new files, `hello`) and `scripts/rust-std.py`.
`std` has the heap, arguments, output to the lent console, the exit code and panic messages; files, threads, the network
and input answer that they are not there. These **panic** instead: `Instant::now`, `SystemTime::now`, `thread::sleep`,
`env::vars` and `vars_os`, `env::set_var` and `remove_var`, `env::temp_dir`, `env::split_paths`, `process::id`, and random
bytes (`fill_bytes`). `HashMap`'s keys come from addresses.

**One thread is a rule `std` cannot enforce.** `thread::spawn` fails, but a program's own `unsafe` code can make a thread
with the `THREAD_CREATE` system call. `std`'s locks, `Once` and thread locals are plain memory here, so that thread is then
undefined behaviour. Threads are stage S3.
`hello` is 62,576 bytes. Boot `x86-full-std-hello` runs it: in `daily.yml`, not in a pull request's checks.

Unlike sections 1 and 3:

- cargo is pointed at the copy by `__CARGO_TESTS_ONLY_SRC_ROOT`, a variable it keeps for its own tests; with a pinned
  compiler it stays. No private sysroot.
- There is no `nacre-sys` crate and no new dependency of `std`: the script copies `abi`, `start` and `rt/src/blocks.rs`
  in as modules, and reads the placement block's mark from `loader/src/place.rs`. So `library/Cargo.lock` is unchanged.
- The target is `x86_64-nacre-none` (`target_os = "nacre"`): `target-lexicon` refuses an unknown system.
- `std` built for one thread on a target with atomics needs five more one-line edits, as for VEXos.
- The heap starts where the parent placed it, and grows as other programs' does (`blocks::largest_object`).

### The trial: Wasmtime's compiler

W0's `w0-compile` (Wasmtime 48.0.12 with `std`, `cranelift`, the component model; target `pulley64`), on a try branch that
is not merged. **It compiles and links, with no patch**, given:

1. the target's name, above;
2. `sha2` 0.10 with its feature `force-soft` (its SHA-NI code stops LLVM on a soft-float target);
3. Wasmtime's feature `custom-virtual-memory`: without it, `std` on an unknown system does not compile
   (`runtime/vm/mmap_vec.rs` names a mapping that is not there);
4. eight C functions the program then has to supply: `wasmtime_tls_get` and `_set` (one thread: a static),
   `wasmtime_page_size`, `_mmap_new`, `_munmap`, `_mprotect`, `_memory_image_new`, `_map_at`, `_free` (the trial's fail or
   do nothing; `tls_set` and `mmap_remap` were not asked for by the link).

**It was not run on Nacre**: it is over the 4 MiB a program file may be, and S0 reads no files.

| Stripped size | bytes | MiB |
|---|---|---|
| `opt-level = 2`, LTO | 8,123,560 | 7.7 |
| `opt-level = "s"`, LTO | 5,088,424 | 4.9 |

**What it reaches of `std` that S0 does not have** (by the symbols left in the linked program; calls that were inlined do
not show): `Instant::now` (`cranelift-codegen`'s pass timing, which Wasmtime's glue switches on, so **every compilation
would panic**), `fs::File::create` (writing CLIF when asked), and the input and output files of the program itself. No
thread is started, and no network, process, environment or wall-clock symbol is there.

**Memory, on Linux**, the same source, `opt-level = 2`, one thread; heap is the most bytes asked for at once, which leaves
out the program's image, its stack and the allocator's rounding. The two large inputs are **synthetic** (many generated
functions, about 500 bytes each), not real programs.

| Component | Input bytes | Peak heap | Peak RSS (Linux) | Compiled | Time |
|---|---|---|---|---|---|
| W0 `calc` | 74,816 | 4.3 MB | 13.7 MB | 172,592 | 0.05 s |
| W0 `wait` | 97,845 | 4.9 MB | 14.2 MB | 215,816 | 0.06 s |
| synthetic, 1 MB | 1,048,654 | 31.7 MB | 43.7 MB | 2,472,424 | 1.0 s |
| synthetic, 5 MB | 5,238,152 | 161 MB | 174 MB | 12,406,728 | 5.3 s |

**For D1 and D2** (estimates from these): a program file of at least 8 MiB (5 MiB suffices only for `opt-level = "s"`);
a budget of about 16 MiB for a component of 100 KB, 48 MiB for 1 MB, 256 MiB for 5 MB. Today's 16 MiB holds only the
smallest. The compiler's stack is still not measured (512 KiB today).

## 9. S1, as built

`Instant` is the kernel's monotonic clock (the call `CLOCK`, which needs no capability); `SystemTime::now`,
`thread::sleep` and the rest of section 8's list still panic. `hello` waits ten milliseconds by it in
`x86-full-std-hello`. Every program's outside crates are held to lists, with their advisories (`docs/third-party.md`,
"`std`'s own crates").

The memory limits (D2) and the program file's (D1) are in the shell (`docs/filesystem-service.md`, "The shell's memory").
`translate` (`rust-std/translate`) is started as

    run --mem 48M --input FILE.wasm --output FILE.cwasm /bin/translate

and writes into the start block's object for the result (D3) what the compiler tool on Linux makes of the same component;
`x86-full-translate` holds the two to each other byte for byte, and runs one. It runs on the stack the shell gives
(the deepest measured was 132 KiB of its 512 KiB, so it makes none of its own).

**What fits.** The shell has 64 MiB for itself and everything it starts: its own use, the program's file, `--read` files,
`--input`, `--output` and every program's `--mem`. With `--input` and `--output` the most `translate` can be given is about
52M (less by the size of a large input), so **48M works with any input** that is handed over. **An ordinary Rust program of
1.6 MB as a component fits** (`clap`, `regex` and `serde_json`: 46M worked, 44M did not).

**Its heap is not `std`'s.** `translate` takes `talc` 4.4.3 (`src/heap.rs`, `docs/third-party.md`); every other program
keeps `std`'s. Recording what the compiler asks for and replaying it showed why: for a component of 1.8 MB it asked for
33 MiB at most and `std`'s heap needed 55: about 14 went to blocks over 2 KiB taking whole 4 KiB pages and smaller ones a
power of two, and about 7 to freed memory that could not serve the next request. The same replay gave 37 for `talc`,
39 for `rlsf`, and on the command of `wasm-guests` 20 for `std`'s and 15 for `talc`.

Measured on Nacre (QEMU without hardware virtualisation), release, `--mem` in MiB:

| Component | Bytes | Result, bytes | Heap asked for at most | Time | `--mem`: worked / failed |
|---|---|---|---|---|---|
| the probe of `wasm-guests` | 98,762 | 218,984 | 4.6 MiB | 2.3 s | 13M / 11M |
| the command of `wasm-guests` | 354,604 | 741,688 | 14.5 MiB | 6.5 s | 21M / 19M |
| `clap`, `regex` and `serde_json` (`wasm-guests/tool`) | 1,605,408 | 2,902,192 | 34.2 MiB | 23 s | 46M / 44M |
| made up: 2,000 small functions | 54,045 | 248,408 | 9.6 MiB | 6.4 s | 17M / - |
| made up: 1,800 functions, half a MiB of code | 466,245 | 1,018,008 | 13.8 MiB | 11 s | 23M / 20M |
| made up: 3,600 functions, nearly 1 MiB of code | 932,445 | 2,035,088 | 27.4 MiB | 22 s | 38M / 34M |
| made up: 900,000 bytes of data | 900,142 | 903,024 | 1.8 MiB | 0.2 s | 9M / - |
| made up: 100,000 values on the operand stack | 300,046 | 510,240 | about 100 MiB | 3 s | none within the shell |
| made up: 100,000 blocks one in another | 300,048 | - | over 190 MiB | - | none |

The compiler's memory goes with the number of functions and the size of their code more than with the size of the file.
It already works on one function at a time, the input is mapped and not copied, and Wasmtime gives no way to change the
rest without changing what comes out.

**What it says.** Before it starts: when the input cannot fit (a bound below everything measured: 2 bytes of heap for a
byte of input and 4 KiB for a function, which it counts first), so much that passes it still needs more; and when the
result will probably not fit the 4 MiB an output holds. When the memory runs out in the middle it says so. **It ends with 3
where memory was what was missing**, before the work or in the middle of it, and with 2 where it says anything else, so
that whoever starts it can tell the two apart. It does not say what `--mem` running the result will need.

**What is trusted.** `translate` itself holds no right but its input and its one output, and a fault in it ends it alone.
**Its output is not like other data.** The runner runs a compiled file as native code is run, trusting the compiler that
made it: a compiler led astray by a hostile input could make a file that, run, does whatever the rights of **that later
run** allow, whatever the component itself could have done. Loading checks that a compiled file fits this Wasmtime and its
settings, not that its contents are sound: **a damaged or forged file is not reliably refused.** So the system never shares
a compiled file, and (this replaces "never keeps or shares a compiled file by itself", which the owner reversed on 2026-12-31,
`design-wasm-direct.md` D9) it keeps one by itself only after a person's own `run` of that `.wasm` or a policy yes, in the
shell's sealed store in `.nacre`, and runs it only with the rights given at each start.

## 10. S2, files (in progress)

Approved 2026-12-31: `std::fs`, file `io`, `path` and what `env` can, over the same files a C program gets. Not approved, so not
here: threads (S3), the network and processes (S4), a change to the kernel, the ABI or a disk format, a looser right.

**Nothing is written twice.** `scripts/rust-std.py` copies into `std`, each time the library is prepared, `posix-logic`'s
`errno`, `files`, `notes` and `path`, the file service's `proto` and the stick reader's client (`PORTED`), and changes only the
paths of the crates they name. So what a path names, what is refused, what a descriptor holds and what `fsync` says are the
C library's own code. `nacre-stick` has a cargo feature `server` (on by default) for what is about the volume; `std`'s copy has
no feature and so none of it. What is new is the wire under `Files` (`rust-std/sys/session.rs`: the session and its buffer,
as `user/src/files.rs`), the few calls it makes (`rt.rs`, and `slots.rs` and `guarded.rs` copied from `rt`), the mapping of
`Files` onto `std::fs` (`fs.rs`), `errno` as `io::Error` (`io_error.rs`) and the working folder (`paths.rs`).

**The guarded read** is the C library's: the first session arms `guarded` (the `RECOVER` call, one range a domain), so a buffer
the service takes back from under a read ends that session and nothing else. No thread is needed and there is no fallback that
reads the buffer unguarded. **Its recovery is taken in `x86-full-std-files-lost`.** It is taken when a copy meets a buffer whose mapping the kernel has
already taken away: root revokes the ended instance's grants, and the memory derived from them, before it says that it
restarted the service. A second program of that boot, `files late`, writes `END.ANS!` (the `full-crash` service answers and
ends), waits 2 s, and writes again: the write starts with a copy into the buffer (`request_once`: the copy first, the call
second), which faults, and `guarded` answers `Lost`, so the write is `EIO` and the program goes on. A fault with no recovery
would have ended it, and the kernel counts the recovered fault in the program's exit line (`1 faults recovered`), which the boot
requires. The boot also holds that root's line stands before `late: waited`, so that a red run names its cause.
The other boots end the service inside a call (`Gone`) or keep the mapping (the driver). `std`'s heap takes its capability slots from the same bitmap now (`slots.rs`), so that the two never
hand out one slot twice.

| `std` | Here |
|---|---|
| `File::open`, `create`, `create_new`, `OpenOptions`, `read`, `write`, `seek`, `set_len`, `metadata` | as C's `open`, `read`, `write`, `lseek`, `ftruncate`, `fstat` |
| `sync_all`, `sync_data` | `Files::sync`: `Ok` only when the service says the commit landed; a loss is `EIO` once on each file open at the time or reopened at that path, as `fsync`. A close says nothing, as C's |
| `read_dir`, `create_dir`, `create_dir_all`, `rename`, `remove_file`, `remove_dir`, `remove_dir_all`, `copy`, `metadata`, `exists`, `canonicalize` | as C's; `canonicalize` is the path from the top with `.` and `..` resolved as text, of what exists |
| `readonly()` | `true` if it was not handed over to be written; `set_permissions` is `Unsupported` |
| `current_dir` | `/`: there is no working folder (a path without a `/` at its start is read from the top), so `set_current_dir` is `Unsupported` |
| `temp_dir` | `/tmp`, which is there only if the run handed it over |
| `symlink`, `hard_link`, `read_link`, `try_clone`, `lock`, `set_times`, `modified`, `accessed`, `created` | `Unsupported`. The service keeps times with a mark of how far they can be trusted; `SystemTime` has no such mark and there is no time of day yet (docs/design-time.md) |

At most 16 files and folders are open at once (`EMFILE`, `TooManyOpenFiles`): the C library's number.
`remove_dir_all` holds a descriptor for each level it is in, so a tree deeper than about 15 fails in the middle with
`TooManyOpenFiles`, and what it had removed is gone. **A loss noticed only at close is said to nobody**: the drop of a `File` and the
end of the program say nothing, as Unix's `std` and C's `close` here; a program that must know calls `sync_all` (it says `EIO`
once, on a file open at the time and on one opened again at that path). If the start block's files or notes page cannot be
mapped every file call answers `EIO`, as a C program whose start fails. A folder of a stick (`--read VOLUME-0000:IN`, shown
as `/vol/VOLUME-0000/IN`) is read through the stick's reader (`StickShared` in `session.rs`, as `user/src/stick.rs` has it: a
buffer of the program's own memory at `0xe900_0000` from the windows' start, one session at a time) and is read only: a change answers `EROFS`.
`x86-full-std-stick` runs `rust-std/files stick` on the machine of `x86-full-posix-stick`.
`x86-full-std-files` runs `rust-std/files` with `--read /in --write /out`.
`x86-full-std-files-lost` (the `full-crash` kernel) ends the file service itself under a write: the write, the handles held and
every later open answer `EIO` for the rest of that run, because a program's folders are grants derived from the instance that
ended and the new instance does not know them (docs/design-restart.md). Only the root grants, such as the shell's, survive.
`x86-full-std-files-drv` ends the storage driver instead (`END.DRV!`): the service, the session and the folders survive it
(docs/design-rewire.md), so the program reads again, `sync_all` says the loss once (`EIO`, then ok) and a new file is written.

**Random numbers (S2, after the shell lends the generator).** Every program a person starts has the handle `entropy` (kind
`ENTROPY`, read only; docs/design-posix.md 4.2). `std::random::SystemRng::fill_bytes` draws from it, 32 bytes a call, and never asks for
weak bytes: a program with no handle (no start block, or a kernel without a generator), or a generator that is not seeded, **panics** with
a sentence that says which, as `std` does where a system cannot give random data. `HashMap`'s keys (`hashmap_random_keys`) come from it
too; if there is none to draw from they keep what `std` did before, the addresses of a stack and a heap value, so that a `HashMap` does not
end a program that worked. **Those fall-back keys are no secret:** they only make an attacker's chosen collisions a little harder. Tested by two boots. `x86-full-std-files` has no random source, so the generator is never seeded: `files map` (a `HashMap` of 1000 entries)
works on the fall-back keys, and `files random` ends with the panic sentence "the generator is not seeded, and weak numbers are not
given". `x86-full-std-random` is the same machine with `-cpu max`, which has a source: two draws of 100 bytes differ, are not zero, and the
last chunk of 4 bytes is filled. The boots cannot tell the fall-back from the generator for the keys (both use the same `draw`); the draws,
which panic without the handle, show that the handle is found. A handle that does not answer as a generator panics with a sentence of its own.

### 10.1 std's own tests (`rust-std/std-tests`)

The test files of the pinned library are built as they are, with its libtest, and run in one program on Nacre, one after
another (`-Zpanic-abort-tests`; the boot passes `--force-run-in-process --test-threads=1`). There are two edits to libtest:
`target_os = "nacre"` is a platform without threads, as wasm and UEFI are (it runs a test on the main thread, where it
would start a thread for each), and it takes `-Zunstable-options` on a stable release, as it has no environment to say
`RUSTC_BOOTSTRAP` in (`--force-run-in-process` is one of those options). The boot `x86-full-std-path` runs
`library/std/tests/path.rs`; `x86-full-std-io` runs two programs, `alloc_io` and `core_io`: `alloctests/tests/io/` and
`coretests/tests/io/`, the `io` traits and types that `std::io` re-exports, each taken as it is from the copy as a module of a
file that `scripts/rust-std.py` makes (with the feature lines of the folder's own `lib.rs`). Daily only (`x86-full-std-path`, `x86-full-std-io` and `verify --tests`): a pull request
builds none of it. A test that fails ends the run, as all are `panic=abort`; the boot names the last test begun. The tests
left out are `STD_TESTS_SKIPPED` in `scripts/test-matrix.py`, each with its reason, and the list only shrinks. `should_panic`
tests cannot run and are on it. libtest brings one crate from crates.io that the programs do not, `getopts` (`std-crates.txt`
of the folder; it is in the library's own lock file).



### 10.2 Tools from crates.io: which crates do not know a new system (found 2027-01-01, not decided)

The first tool tried, `hexyl` 0.17.0 (a hex dump of files), was built unchanged as a program of `rust-std/`: the crate from its
archive, its archive's lock file (less what only its tests use), `--locked` (draft PR #296, closed unmerged, its branch stays).
It does not compile for `target_os = "nacre"`: `errno` 0.3.9 chooses its `sys` module by `cfg(target_os)` and has no arm for an
unknown system (`error[E0583]: file not found for module sys`). The build stopped there, so more of the same may follow.

**Which crates.** Those that reach the operating system through a list of the systems they know: `libc` (which names each
system's types and functions), `errno`, `rustix` (and `linux-raw-sys` below it), and what stands on them: `terminal_size` 0.4.0 took
`rustix` on every system that is not Windows, so clap's `wrap_help` did (see the lock file, below). A crate that uses only `std` compiles as it is, and so
do crates that use only `core` and `alloc`; in hexyl's tree the proc macros, `syn`, `quote`, `proc-macro2`, `anyhow`, `thiserror`
and `unicode-ident` were compiled before the stop (as the build's output showed), and a build script that only probes the
compiler runs too. A tool that is to build unchanged has no `rustix`, `errno`, `nix` or the like in its tree for a system that is not Windows.
`libc` is a case of its own: it compiles for an unknown system but has few names there, so what decides is whether the tool uses a
name that is missing.

**The lock file decides, for one crate.** The stop came from the archive's old lock: `terminal_size` 0.4.0 in it takes `rustix` on
every system that is not Windows. A current release (0.4.4) takes it on `unix` only. `cargo tree` for `x86_64-unknown-none` (a
system that is neither `unix` nor Windows, as Nacre is; its `target_os` is `none`, not `nacre`, so a dependency chosen by
`target_os` can still differ) with a current lock gives hexyl no `rustix`, `errno` or `linux-raw-sys`;
its own dependency on `libc` stays, and `libc` is compiled for Nacre already by `std`, which shows that the crate compiles, not
that the names hexyl uses are there. So hexyl may build with a current lock (not its own); that has not been tried.

**Two more things of that lock**, found on the way and not about Nacre: the archive's lock file is the author's, made long
before, and has one crate under the licence `Unicode-DFS-2016` (`unicode-ident` 1.0.13, which `deny.toml` does not allow; it
allows `Unicode-3.0`) and `anyhow` 1.0.91 with an open unsoundness advisory (RUSTSEC-2026-0190). A tool is taken with a lock
file that passes `cargo-deny` as it is.

**Other tools surveyed** (`cargo tree --target x86_64-unknown-none`, current locks, 60 crate versions with no advisory in OSV): `jsonxf` 1.1.1
(MIT; 4 crates, `getopts`, `memchr`, `unicode-width`; no libc, rustix or errno) is the smallest; `hashsum` 0.1.0 (31 crates) and `grex` 1.4.6
(41 crates) have clap and more, and no rustix on that target either. `brotli`'s binary starts threads, and `rustfilt` takes `libc` through `atty`.

**To try first: a current lock file** instead of the archive's (where the tree then has no such crate, as above): the cheapest way,
and no change to any crate. **If a crate that does not know Nacre is still in the tree, there are three ways** to get it to
build, not chosen here:
1. An arm upstream: the crate's owners learn `target_os = "nacre"` (a pull request to `errno`, `rustix`, `libc`). It is the only
   way that leaves the source as crates.io has it; it depends on them and on the release that carries it.
2. A patch of ours: a copy of the crate under `third_party/` (or a `[patch]` entry) with an arm for Nacre, checked against its
   archive apart from the patch (docs/third-party.md). It builds now, and is ours to keep up with each release.
3. `target_family`: a family that the crates already name (`unix`) for the target, so that they choose their Unix arm. What the
   arm then asks of the system (`libc`'s names, `rustix`'s system calls or its `libc` backend) is then ours to answer, and a
   crate that trusts `unix` for more than Nacre has would fail when it runs, not when it is built.

**hexyl with a fresh lock (draft #302, closed unmerged, its branch and lock stay).** With a lock resolved on a runner (cargo
metadata, checksums from the index; `cargo-deny` green with no exception) 43 of hexyl's crates compile for Nacre: clap and its
family, `anstream`, `owo-colors`, `supports-color`, `terminal_size`, `const_format`, and the proc macros. One name is missing:
`libc::ESPIPE`, which hexyl's `input.rs` names itself to tell "not seekable" from an error (`error[E0531]: cannot find unit struct,
unit variant or constant ESPIPE in crate libc`); more may follow in its `main.rs`, which was not reached. `libc` compiles for a system
it does not know, and has almost no names there. **For a tool that names C constants itself, `libc` needs a Nacre module** (errno
numbers, a few `fcntl`, `stat` and `seek` constants, and the types): an estimate of 300 to 500 lines in a new `src/unix/nacre/`
beside the one `cfg` line that selects it, with the numbers taken from picolibc's headers (the C library Nacre ships, docs/design-posix.md 9;
the 22 errno numbers the file layer uses are `posix-logic/src/errno.rs`). The owner's decision (2027-01-01): the Nacre part of `libc` is not built; it waits until a tool that somebody wants needs it.

**jsonxf 1.1.1** (MIT; `getopts`, `memchr`, `unicode-width`) is built unchanged (`rust-std/jsonxf`, a fresh lock on a runner), and the
daily boot `x86-full-std-jsonxf` compares what it does with the same version, crate and lock built for Linux on the runner: byte
for byte for the files, and the same text, line ends aside, for the console: a file read and written (`-i`, `-o`) pretty and minimised, its indent string (`-t`), its input as an argument (`-s`), the
console's lines, and the error and exit code for a file it was not given, and (10.3) its standard input, a file `run --input` hands over. The words of an operating system error (`No such file or directory (os error 2)`) are glibc's, as `std` on
Linux says them, so that an error of a program reads the same.

**When a program's files are on the disk.** The first boot of `x86-full-std-jsonxf` read the three files `jsonxf -o` had written as empty on
the host, though the shell listed them with the right sizes: the machine was ended before the pool's next checkpoint. A program that
ends without `sync_all` has its files on the disk within 5 seconds (docs/design-posix.md, "no `fsync`"); a power cut before that can
leave them empty or missing, as it can on Linux. The boot now lists and shows the files in the shell, has a second run of `jsonxf` read one
of them, and finishes the files (`off`) before the host looks.

### 10.3 Standard input (built 2027-01-01)

The owner's decision: a Rust program reads what `run --input FILE` gives it. **What a C program gets today:** the input is a `FILE` handle named
`input`, which the C library maps and opens by that name (`open("input")`, like any handed file); its `read(0)` is *not* the input but the
console: `read` of descriptor 0 asks the console for a line (`posix/libc/src/fd.rs`, `read_console`), waits for one to be typed, gives 0
at Ctrl-D on an empty line, `EINTR` at the interrupt key and `EIO` if the console is gone. `std` does both, in `rust-std/sys/stdio.rs`
(no kernel, ABI, start block or shell change):

- `Stdin::read` reads the `input` handle if the start block has a `FILE` of that name, opened once through the file layer (one of the 16
  descriptors); its place is the descriptor's. A `--read` of a file named `input` beside `--input` is refused by the shell; without
  `--input` such a `--read` would be taken for the input (the same name, and both are `FILE`s).
- With none, it reads the console as C does, one call for at most 24 bytes of the line being typed (the console keeps the rest),
  so a `read_line` comes back when a line is whole. Ctrl-D is the end, a console that was
  taken back, a program with none, or a reply of 0 bytes that is not the end is `EIO`: never an end of file that is not the end. The
  interrupt key (Ctrl-C) while the program waits for a line ends it with **130**, as the WebAssembly runner does (`Interrupted` would be
  retried by `read_line`, `lines` and `read_to_end`, so Ctrl-C would do nothing).
- A read of 0 bytes is 0 and does not wait for a line when it is `Stdin::read`; through `std`'s buffer (`read` on a `StdinLock`), a 0-byte
  read with nothing buffered fills the buffer first, and on the console that waits for a line. The buffer of `Stdin` is std's usual 8 KiB (it was 0, which made `read_line` see an end).
- The input is a memory object the shell made before the program began: nothing in it can end in the middle, and a file of a stick or of
  the file service is not the input. A file that ends in the middle of a UTF-8 character gives `InvalidData` from `read_line`/`lines()`
  (std's own check), and `read_to_end` gives the bytes.

Boots: `x86-full-std-files` reads a 1 MiB input (a read of 0 bytes, of 1, the rest, and the end twice), `read_line` and `lines()`, an
input cut in a character, and the console with a typed line and Ctrl-D; `x86-full-std-jsonxf` runs jsonxf with no `-i` on a 19 KB
input and a small one, compared with the same version on the runner (the file byte for byte).
