# Plan for W0: can Wasmtime with Pulley run a WASI 0.3 component on Nacre

Status: **plan on paper, 2026-12-31. Nothing is built or run.** Approved by the owner: W0 itself, to start once ABI 6.0
(PRs #209 and #205) is merged, with Wasmtime on a branch that is never merged without a new yes. W1 and on are not
approved. This note adds no Wasmtime code, dependency or vendored source. It is read together with `docs/design-wasi.md`
(PR #215), sections 3, 11, 12 and 13.

Marks: **[C]** checked, with file:line or link. **[E]** estimate or proposal. **[?]** not known; a step finds out.

## 1. The question, and what ends the trial

**W0 asks one thing:** *can the engine of `docs/design-wasi.md` section 3 (Wasmtime 48, no `std`, Pulley, components
with async) be built into one program of Nacre, start in a run's memory, and run an async component, at a size, memory
and speed that make W1 worth the work?* It does not ask whether WASI is useful (W1 on) or safe (section 8).

The limits come from today's system. The shell runs a file of at most 4 MiB **[C]** `user/src/bin/shell/storage.rs:812`.
A `run` program takes its memory from the shell's 16 MiB **[C]** `shell.rs:982`, `root.rs:840` (`SHELL_PAGES` 4096), set
with `--mem` **[C]** `shell.rs:1284`; a file's first stack is 128 pages **[C]** `shell.rs:76`. The numbers below are
**[E]**: they are my proposal, and the owner may move them before the trial starts.

| Measure | Go on | Ask the owner | Stop |
|---|---|---|---|
| Runner program (ELF, release, LTO) | up to 3 MiB | 3 to 4 MiB | over 4 MiB, until the shell's limit is raised |
| Heap mapped, engine and `calc` loaded, nothing running (`rt::heap::mapped`, `heap.rs:61`) | up to 4 MiB | 4 to 8 MiB | over 8 MiB |
| Peak heap while `wait` runs (two calls overlapping) | up to 8 MiB | 8 to 12 MiB | over 12 MiB: no room under `--mem` |
| Time from `run` typed to the first answer of `add` (QEMU, TCG) | up to 0.5 s | 0.5 to 2 s | over 2 s |
| Pulley against the same Rust code native, three programs, same runner, ratio of times | all up to 30x | any 30x to 100x | any over 100x |
| Outside crates, whole lock file / compiled for the target | up to 120 / 60 | up to 150 / 90 | over 150 / 90, or any crate runs a C compiler |
| Patches to Wasmtime or a crate | none | none | any needed: the trial ends |
| Async `wait` component: right order, overlapped | passes | n.a. | fails for a reason other than our host code |

Time and ratio are measured on one boot as a ratio, not as seconds of real hardware: QEMU's emulation scales both sides.
Real hardware is W1's question. The Pulley figure to expect is "about 10x" **[C]** <https://docs.wasmtime.dev/examples-pulley.html>.
The laptop is not used in W0.

## 2. Which Wasmtime, which crates, which features

**Version [C].** 48 is a long-term line: every multiple of 12 is, with 24 months of support
(<https://docs.wasmtime.dev/stability-release.html>). `48.0.12` was published 2026-12-17 with security fixes
(<https://github.com/bytecodealliance/wasmtime/releases>; <https://crates.io/api/v1/crates/wasmtime/48.0.12>). Latest
overall is 52.0.1. Pin `=48.0.x` with the newest 48 patch on the day, in `Cargo.lock`. MSRV 1.95 **[C]**
(`Cargo.toml` at tag v48.0.12), below the repository's `stable`. Wasmtime 46 was the first with the final WASI 0.3.0
(<https://wasi.dev/releases/wasi-p3>), so 48 has it.

**Crate and features [C, from the 48.0.12 manifest, build script and CI file; links in section 9]:**

```toml
wasmtime = { version = "=48.0.12", default-features = false,
             features = ["runtime", "component-model", "component-model-async", "pulley", "anyhow"] }
# not: std, cranelift, winch, cache, threads, wave, wit-parser, pooling-allocator, custom-*. `gc`: upstream's check includes it; add it if the build asks
```

Plus `futures` (default features off, which Wasmtime itself uses) for our small executor. `wasmtime-wasi` is **not** used
(design 3). The compiler side (a host tool, `std`, `cranelift`, target `pulley64`) is a separate crate in a separate
workspace, so features never unite with the runner's.

**Does the component model with async build without `std` in 48? Mostly answered, not completely.**
- **Yes for compiling [C].** Wasmtime's own CI runs, on `x86_64-unknown-none`:
  `cargo check -p wasmtime --no-default-features --features runtime,gc,component-model-async,pulley,debug,debug-builtins,demangle,anyhow`
  (`.github/workflows/main.yml` at v48.0.12, job `platform_checks`). None of `component-model-async`, `component-model`,
  `async`, `runtime` enables `std` (manifest). Fibers on `no_std` use inline assembly and heap memory, without `mmap`,
  guard pages or a C compiler: `crates/fiber/src/nostd.rs`; `build.rs` runs `cc` only for Windows.
- **It is `cargo check`, not link, not run.** The upstream no_std example (`examples/min-platform`) does not use async or
  components (its README). Tier: `no_std` is tier 2, `x86_64-unknown-none` tier 3; async and WASIp3 are not mentioned in
  `docs/stability-tiers.md` at v48.0.12, so design 3's "top tier" is unconfirmed for 48 **[C]**.
- **[?] First thing W0 finds out, cheapest check (step 1b):** a Linux test program that links the no_std engine as a
  static library, as `min-platform` does, provides the two `wasmtime_tls_*` functions, and runs `add` and the async
  `wait` component through Pulley with no virtual memory and no signals. Cost: one GitHub job, no Nacre code. It
  answers three open points: (a) `Component::deserialize` of a Pulley file may ask for virtual memory (the upstream
  example says "requires virtual memory to be enabled" for native code; for Pulley not found); (b) the exact `Config`
  calls that switch the 0.3 async on and the guard pages and memory reservation off; (c) whether `call_concurrent` can be
  driven from our own `Future` executor with no `std`.

## 3. What Wasmtime asks of the platform in this mode

Header `wasmtime-platform.h` of v48.0.12 **[C]** (<https://github.com/bytecodealliance/wasmtime/blob/v48.0.12/examples/min-platform/embedding/wasmtime-platform.h>,
`crates/wasmtime/src/runtime/vm/sys/custom/capi.rs`, and `crates/wasmtime/build.rs` for the cfg rules).

| Function(s) | Needed when | Nacre | Verdict |
|---|---|---|---|
| `wasmtime_tls_get(slot)`, `wasmtime_tls_set(slot, ptr)`; slot 0 runtime, slot 1 async | always | Two statics: one thread only. A thread register is no use: neither `TPIDR_EL0` nor the FS base is kept per thread, and `PT_TLS` is refused **[C]** `docs/design-posix.md:39,45` | **There**: about 10 lines |
| `wasmtime_mmap_new`, `_remap`, `munmap`, `mprotect`, `page_size`, `memory_image_new/map_at/free` | feature `custom-virtual-memory` | `MAP` never gives execute; no `mprotect`, no partial unmap **[C]** `design-posix.md:45` | **Off.** Linear memory comes from the heap, bounds are checked in software, no copy-on-write images, no guard pages. Pulley runs no native code, so nothing needs to be executable |
| `wasmtime_init_traps` | feature `custom-native-signals` | Faults go to a handler by endpoint (`rt/src/lib.rs:311`), not into the faulting thread | **Off**, with `Config::signals_based_traps(false)`. Traps are results of the interpreter |
| `wasmtime_sync_lock_*`, `_rwlock_*` (8) | `custom-sync-primitives`, `std` off | `rt::sync::Mutex` exists (`rt/src/sync.rs`) | **Off**: the engine runs on one thread. Its own locks panic on contention, which is the alarm we want. *Missing* the day a second thread is wanted |
| `wasmtime_fiber_init`, `_switch` | feature `custom-fiber`, only where no built-in stack switch | x86-64 and AArch64 have built-in ones | **Not needed** [C] build.rs |

Beyond the C header, from Rust: a global allocator (there: `rt/src/heap.rs:54`), a panic handler (`nacre_rt::program!`,
`rt/src/lib.rs:637` area; `panic = "abort"`), `memcpy` and friends from the bare target, and a clock for our own `pause`
(there: `rt::clock`, `lib.rs:604`; sleeping on `wait_until`, `lib.rs:599`). **Missing in Nacre for W0: nothing found.**
Soft float: `x86_64-unknown-none` has no SSE **[C]** `design-posix.md:702`, so Pulley's float and vector opcodes run in
software, both in the runner and in the native comparison. Float-heavy guests are slower than elsewhere **[E]**; the three
benchmarks are integer and memory code, which is also where the ratio matters.
Fiber stacks come from the heap and have no guard page **[C]**. Wasmtime's own limit on Pulley's stack (`max_wasm_stack`)
and a small `async_stack_size` are set in `Config`; the default fiber stack of 2 MiB would swallow the memory budget **[E]**.

## 4. The outside crates

Counts are **[E] until step 1 gives them**: the manifest shows required dependencies `wasmtime-environ`, `-core`,
`pulley-interpreter`, `target-lexicon`, `wasmparser`, `libc`, `log`, `serde`+`serde_derive`, `postcard`, `object`,
`bumpalo`, `bitflags`; optional `wasmtime-fiber`, `-unwinder`, `-component-macro` and `futures` (this feature set) **[C]**;
`libm`, `hashbrown` and the proc-macro side (`syn`, `quote`, `proc-macro2`, `wit-parser`) come below them **[E]**.
Expect 60 to 110 crates in the lock file, 30 to 60 compiled for the target **[E]**. The TLS tree has 93 folders **[C]**
`ls third_party/crates`, for comparison.

| Question | What is known | How step 1 answers it |
|---|---|---|
| Licences | `wasmtime` is **Apache-2.0 WITH LLVM-exception [C]**. `deny.toml:32` allows Apache-2.0, MIT, ISC, BSD-3-Clause, Zlib, Unicode-3.0, CDLA-Permissive-2.0: **that exception is not on the list**, so the owner must add it (section 8, D4) | `cargo deny list` over the lock file, per target |
| Build scripts | `wasmtime`, `wasmtime-fiber`, `libc`, `serde`, `proc-macro2`, `target-lexicon` have one **[E]**, 6 to 15 in all. `wasmtime-fiber` pulls `cc` as a build dependency but never runs it for our targets **[C]**. `cc` therefore cannot be a stub (`docs/third-party.md`, "Full crates and stubs"): it must be a full crate | script lists every `custom-build` target in `cargo metadata`; the job sets `CC=/bin/false` and `CXX=/bin/false`, so any run of a C compiler fails the job |
| C code | none expected. `docs/third-party.md:173`: "A crate that needs a C compiler is refused" | same |
| `unsafe` | large; Wasmtime is a runtime with a code loader. Its `Module::deserialize` is `unsafe`: the file is trusted **[C]**, which is why the boundary is the domain (design 2) | `grep -c unsafe` per crate on the extracted sources, as a table; `asm!` and `global_asm!` places listed |

**Where the source lives.** A branch `wasi-w0`, made from `master` after 6.0 is merged. One new folder `wasm0/` with its
own `[workspace]` and `Cargo.lock`, like `tls/`. The root `Cargo.toml`, `third_party/`, `deny.toml` and
`THIRD-PARTY-NOTICES` stay as they are. In W0 the crates come from crates.io under `--locked`, with the checksums of the
lock file; **nothing is vendored**. Vendoring by the rules of `docs/third-party.md` (full crates, `MANIFEST.txt`,
`verify`, notices) is the first job of a W1 that the owner approves, not of W0. Nothing runs from `wasi-w0` that touches
`master`'s checks: only `pull_request` runs `ci.yml` (`ci.yml:8`), and no pull request is opened. A merge needs the
owner's new yes.

## 5. The test components

All from Rust, built **on GitHub, never on this Mac**. Toolchain: `rust-toolchain.toml`'s `stable` plus
`rustup target add wasm32-wasip3`. The target is tier 2 and stable since Rust 1.100 (2026-11-12) **[C]**
(<https://doc.rust-lang.org/stable/rustc/platform-support/wasm32-wasip3.html>,
<https://component-model.bytecodealliance.org/design/migrating-to-p3.html>), whose page says nightly was needed before.
Guest bindings: `wit-bindgen` with its `async` feature, 0.46 or newer **[C]** (same page; newest then pinned).
`wasm-tools validate` checks each file. Then our host tool (`wasmtime` 48.0.12, `cranelift`, `pulley`, target `pulley64`,
the same `Config` as the runner) writes the `.cwasm`. The Pulley target must equal the runner's or loading fails **[C]**
(Pulley page).

| Component | Does | Proves |
|---|---|---|
| `calc` | exports `add(u32, u32) -> u32`, and three benchmarks: recursive `fib(32)`, a sieve to 1,000,000, a checksum over a 1 MiB buffer. The same three are Rust functions in the runner | Components load and run in Pulley; the speed ratio. **0.2 would do the same** |
| `wait` | exports `async run() -> u32`. Imports our own `async pause(ms: u32)`, which the host answers from Nacre's clock. `run` starts `pause(30)` and `pause(10)` together, awaits both, and returns 10 only if the short one ended first, and the total was nearer 30 than 40 | **0.3 and not 0.2:** async lift and lower, `task.return`, waitable sets, two calls under way on one thread. It is what design 5 "Async" relies on |
| `stream` *(optional, if time is left)* | `async run(s: stream<u8>) -> u32` sums bytes the host writes | `stream<T>`, the other half of 0.3 |

Our own `pause` and a small WIT file avoid `wasmtime-wasi`, which design 3 rules out. Fallbacks if the build of a guest
fails: a newer `wasm-component-ld` installed by `cargo install --locked`, or a component written by hand in WAT and
assembled by `wasm-tools`. A failed guest build is not a failed engine.

## 6. Steps, each with a stop point

No full matrix, nothing on the Mac, never `large=true` **[C]** `daily.yml:22`. A workflow file that exists only on a
branch cannot be started with `workflow_dispatch` (GitHub requires it on the default branch **[E]**, not re-checked),
and a file on `master` is forbidden here. So the branch holds `.github/workflows/wasm0.yml` with
`on: push: branches: [wasi-w0]`, `paths: [wasm0/**, .github/workflows/wasm0.yml]`, and one commit message with
`[skip ci]` (<https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/skipping-workflow-runs>)
keeps a push from starting a run until a person wants it. The boots use `daily.yml`, which `master` already has, started
with `--ref wasi-w0`. Every `gh` call: `export GODEBUG=netdns=go` first.

| # | Step | Runs (all on GitHub) | Stop if |
|---|---|---|---|
| 1a | `wasm0/engine`: no_std library with the section 2 features, built `--locked --release` for `x86_64-unknown-none` and `aarch64-unknown-none`; report: crates (`cargo tree --target`, `--prefix none`, sorted, unique), build scripts, licences, `unsafe` table, `size` of the library, `CC=/bin/false` | **1 push run**, job `engine`. **No Nacre code.** | the build fails for a reason other than one flag; a C compiler runs; the count is over the stop column |
| 1b | `wasm0/linux-check`: the same library in a Linux program with the two `tls` functions; runs `calc` and `wait`; prints times of Pulley and native, and the three ratios | same push run, job `check`; guests built in job `guests` | async or `deserialize` needs `std` or virtual memory; a change to Wasmtime is needed; `wait` fails for an engine reason |
| 2 | `wasm0/program`: `nacre_rt::program!(main)`, as `tls/program` is, with the engine, `.cwasm` files by `include_bytes!`, our small executor over `wait_until`, output through `println!`. Build for `x86_64-unknown-none` with the flags of `tls/.cargo/config.toml` (PIE, no dynamic linker). Check the ELF has no `PT_TLS` and no init functions (refused by the loader, `design-posix.md:39`) | the push run again (build only) | the loader would refuse the file (`readelf` in the job); size over 4 MiB |
| 3 | One new machine `x86-full-wasm0` in `scripts/test-matrix.py`, copied from `posix_machine`/`run_posix` (line 7164): the ELF on the pool as `/bin/w0`, then `run --mem 12M /bin/w0 calc` and `... wait`. The program prints its own numbers. No kernel or shell change | **1 boot:** `gh workflow run daily.yml --ref wasi-w0 -f only==x86-full-wasm0` | a fault, `too little memory`, no answer in 300 s: find the cause, one more try |
| 4 | The same boot three times for the spread: `... -f only==x86-full-wasm0 -f repeat=3` | **1 boot run** | numbers differ by more than 2x: report as unsure |
| 5 | Write `docs/wasi-w0-results.md` on the branch: the table of section 1 with the numbers; recommend go, ask, or stop | none | |

Total: 1 build run (more only if a step fails), 2 boot runs. AArch64 is **built** in step 1a and not booted in W0: no
arm shell machine takes a file program as the posix ones do on x86 **[E]**, check in step 3 whether one does.
Step 3 may need `--mem` above 12M only if section 1's peak says so, and then `--mem` comes out of the shell's 16 MiB.

## 7. Risks, and what W0 does not show

| Risk | Note |
|---|---|
| `Component::deserialize` or memory without virtual memory needs a feature we switch off | The first thing step 1b finds. If so: `custom-virtual-memory` over `allocate`+`MAP` is possible without execute, but then a platform of five functions is ours |
| Stack switching onto heap memory under Nacre's kernel | The kernel does not look at where the stack pointer is **[E]**; never tried. A boot in step 3 shows it |
| The API of the async host side changes between 46 and 52 | 48 is fixed in `Cargo.lock`; a later line is a re-port |
| Loader limits: 16 segments, relocations of a large PIE file | Step 2 checks the ELF; step 3 shows it |
| Heap growth by doubling objects uses capability slots; the heap lock spins | One thread, so no contention **[E]** |
| Size or memory just over a limit | The shell's 4 MiB and 16 MiB are shell settings, not kernel ones. The table has an "ask" column for that |
| Guest toolchain not ready (component linker too old for the bindings) | Fallbacks in section 5 |
| Measuring under QEMU | Ratios only; see section 1 |

**W0 does not show:** that a hostile component or file cannot take over the runner (design 2, 6); any WASI interface;
files, policy or network (W1 to W3); real-hardware speed; threads; AArch64 running; a patch cycle for 48's security
fixes (`48.0.12` already shows one every few weeks **[C]**); what an interpreter such as Python costs on top (W4);
a recompile of the host tool on an engine update (design 4); or that vendoring the tree meets `third-party.md`.

## 8. Decisions that come back to the owner

| # | Question | Recommended |
|---|---|---|
| D1 | The limits of section 1 (3 and 4 MiB, 4, 8 and 12 MiB, 30x and 100x, crate counts) | Take them as written. Change them before step 1, not after the numbers |
| D2 | The branch `wasi-w0`, a folder `wasm0/` with crates from crates.io under a lock file, nothing vendored in W0 | **Yes.** Vendoring only when W1 is approved |
| D3 | A push-triggered workflow file on the branch, started on a commit without `[skip ci]` | **Yes**; the alternative is a workflow on `master`, which breaks "branch only" |
| D4 | The licence `Apache-2.0 WITH LLVM-exception` for the trial (and later in `deny.toml`) | **Yes for the trial**; for good only with the W1 decision |
| D5 | `wit-bindgen` and `wasm-tools` as test-only tools on GitHub (not in an image) | **Yes** |
| D6 | When the first push run may start (the queue is full) | After the owner says the queue has room; step 1 is one run |
| D7 | If the numbers land in the "ask" column | Decide with the table, one line each |

## 9. Sources

Design: `docs/design-wasi.md` on `origin/wasi-design`. Wasmtime 48.0.12: releases
<https://github.com/bytecodealliance/wasmtime/releases>; `crates/wasmtime/Cargo.toml`, `build.rs`,
`src/runtime/vm/sys/custom/capi.rs`, `crates/fiber/{Cargo.toml,build.rs,src/lib.rs,src/nostd.rs}`, `Cargo.toml`,
`docs/stability-tiers.md`, `.github/workflows/main.yml`, `examples/min-platform/{README.md,embedding/*}`, all under
`https://raw.githubusercontent.com/bytecodealliance/wasmtime/v48.0.12/`. Docs: <https://docs.wasmtime.dev/stability-platform-support.html>,
<https://docs.wasmtime.dev/stability-release.html>, <https://docs.wasmtime.dev/examples-pulley.html>. WASI 0.3 (0.3.0 on
2026-06-11, 0.3.1 on 2026-08-11): <https://wasi.dev/releases/wasi-p3>. Rust target and migration guide: see section 5.
Repository: `docs/third-party.md`, `deny.toml`, `tls/`, `user/src/bin/shell.rs`, `shell/storage.rs`, `rt/src/`,
`docs/design-posix.md`, `.github/workflows/{try,daily,ci}.yml`, `scripts/test-matrix.py`; on `origin/program-limits`:
`abi/CHANGELOG.md` and `docs/design-program-limits.md` (default share of a `run` program: 1 domain, 4 threads, 0 DMA
spaces, enough for one runner; printing needs the print capability that `rt` already uses, `println!` unchanged).
