# W0 results: Wasmtime without `std`, on Nacre

Status: **the trial is done on the branch `wasi-w0`. Nothing is merged.** Written 2026-12-31. Plan: `docs/plan-wasi-w0.md`;
the design that follows from it: `docs/design-wasm-programs.md` on the branch `wasi-design`. Everything here was
**[M]** measured on GitHub runners (nothing ran on the Mac), or **[R]** read, or **[G]** a guess. Runs:
Linux checks 52956179703 and 52959841202/52960400940; Nacre under QEMU TCG: 52957096696 (one boot) and 52957987746
(`repeat=3`); Nacre under KVM: 52960647782.

**What ran:** a 2.68 MiB program `w0` (the engine and two compiled components inside) started with `run --mem 12M /bin/w0`
on Nacre ABI 6.0. Wasmtime 48.0.12, `default-features = false`, features `runtime, component-model,
component-model-async, pulley, anyhow`; Pulley, no virtual memory, no signals. A component adds and runs three benchmarks; a
second, async one overlaps two waits; two refusals (an unknown `wasi:cli` import, and endless guest recursion).
**No kernel, shell-limit or ABI change. No patch to Wasmtime or any crate. No crate runs a C compiler.**

## 1. Against the plan's limits

| Measure | Go | Ask | Stop | Result | Verdict |
|---|---|---|---|---|---|
| Program ELF | to 3 MiB | 3 to 4 | over 4 | 2,815,064 bytes = **2.68 MiB** **[M]** | **Go** |
| Heap mapped, engine and `calc` loaded | to 4 MiB | 4 to 8 | over 8 | **4,032 KiB** **[M]** (64 KiB under the line) | **Go** |
| Peak heap mapped while `wait` ran | to 8 MiB | 8 to 12 | over 12 | **8,128 KiB** **[M]** (64 KiB under the line). It is the mapped size, and it never shrinks; it was reached in the `calc` benchmarks (a 1 MiB guest buffer is in it) and stayed the same through the refusals and `wait` | **Go**, narrowly |
| Run typed to first `add` answer | to 0.5 s | 0.5 to 2 s | over 2 | TCG: **0.81, 0.97, 1.13, 1.19 s**. KVM: **35 ms** **[M]** | TCG: **Ask**. KVM: **Go** |
| Pulley vs native Rust, three programs | all to 30x | any 30 to 100x | any over 100x | KVM: **11.4x, 20.7x, 15.2x**. Linux: 11.5 to 15x, 13.5 to 24x, 16 to 30x. TCG (four boots): fib 12.7 to 20.2x, sieve 20.7 to 48.0x, **checksum 31, 77, 76, 85x** **[M]** | KVM and Linux: **Go**. TCG: **Ask** (checksum) |
| Outside crates linked into the program | to 60 | to 90 | over 90 | **53** (x86-64), **52** (AArch64), counted with `cargo tree -e normal,no-proc-macro` on `w0-probe`, minus our three **[M]**. Lock file: 83 outside packages for the platform **[M]**, go line 120 | **Go** |
| Patches to Wasmtime or a crate | none | none | any | none | **Go** |
| Async `wait`: right order, overlapped | passes | | | `first=100`, total 200 to 210 ms, in all five boots **[M]** | **Go** |

**A correction to my earlier report.** I said "77 lines, about 69 linked" and put the crates in "Ask". That count was from
`cargo tree -e normal`, which also lists the crates only the proc-macros use (`syn`, `quote`, `wit-parser`, ...), and those
run on the host at build time and are not in the ELF. With the proc-macro edges left out it is **56 lines, 53 outside
crates: under the line of 60.** The 23 crates that only the build uses are listed in section 4.

### 1.1 What the speed numbers say, and what they do not

- **The two owner questions of the plan's table are: speed under TCG, and nothing else.** On a real processor (Nacre under KVM
  on the runner's x86-64, and Linux) the ratio is 11 to 30x and the first answer 35 ms: all go. Under QEMU TCG it is not.
- **TCG is not an argument about the engine.** TCG translates each instruction of the interpreter, which is many small
  dispatches, and the native code is few and large. The same Pulley run takes 230 to 280 ms under TCG and 8 ms under KVM (about
  30x); the native side takes 3 to 18 ms and 0.4 to 0.7 ms (6 to 40x, and noisy: a few ms). So the **checksum ratio under TCG
  is mostly the noise of a 3 ms denominator**; the Pulley times are the stable numbers.
- **The KVM boot ran on a hosted runner** (`ubuntu-latest`) after giving the runner's user access to `/dev/kvm` (a udev rule;
  two earlier boots failed on that, and then on an IOMMU option that wants a split interrupt controller; both fixed in the
  KVM machine only, `x86-full-wasm0-kvm`). Whether the matrix should run more under KVM is a question for the owner; this change
  is on the branch and not on master.
- **Real hardware (the laptop) was not used.** KVM on a runner is a real processor but a shared one.

## 2. The fiber stack has no guard page: a finding

**What W0 saw.** A component runs on a fiber stack that Wasmtime takes from the heap, **with no guard page** (in
`crates/fiber/src/nostd.rs` of 48.0.12: "without mmap or guard pages", `guard_range()` is `None`) **[R]**.

- **Guest overflow is caught.** `deep(100000000)` ended in `wasm trap: call stack exhausted`, from Pulley's stack limit
  (`max_wasm_stack` 256 KiB of the 512 KiB fiber stack). The runner went on, on Linux and on Nacre **[M]**.
- **Host overflow is not caught.** Host frames (the engine's own, and our host functions) run on the same stack, in the
  256 KiB that the limit leaves. Nothing checks them. An overflow writes into the heap block next to the stack, silently
  **[R]** (no check in the code read; **not tested**: no test overflows a host frame).
- **What it reaches.** The runner's own domain only; no other program. But a hostile component could aim at it: corrupt the
  runner's heap, take over the runner, and act with that run's rights (the folders and the network its policy gave).
- **How deep host frames get: not measured.** The first (main) stack used 20 KiB of 512 **[M]**; the fiber stacks were not
  measured.

**A way out, read (not built).** Wasmtime 48.0.12 lets the host supply the stacks, without `std`:
`Config::with_host_stack(Arc<dyn StackCreator>)` is gated on the `async` feature only; `StackCreator::new_stack(size, zeroed)`
returns a `StackMemory` with `top()`, `range()` and `guard_range()`, and its documentation asks for a guard page below the stack
(`config.rs`, `runtime/stack.rs`); the allocator uses it when set (`FiberStack::from_custom`) **[R]**. On Nacre the creator
would `MAP` a memory object at an address from a range kept free and **leave the page below unmapped**: no `mprotect` needed;
a touch of an unmapped page ends the domain (`docs/faults.md`) **[R]**. That is **a condition for W1**, written in
`docs/design-wasm-programs.md` 6.1, with a test that overflows a host frame on purpose.

## 3. The refusals

- **Unknown `wasi:cli/*` import** (a component built with `std` imports about a dozen): all are defined as traps
  (`define_unknown_imports_as_traps`). `leave`, which calls `exit`, came back as a plain error ("unknown import ...
  has not been defined"), **the runner went on and the next call worked**, on Linux and on Nacre **[M]**. The *useful* exit
  (`exit-with-code` ending the program with the code) is not written; the design lists it.
- **A change of the kernel, the shell's limits or the ABI: none was needed.** The one thing that looked like one
  (`println!` printed nothing in a file program) was our program's: a file program has no print capability, and the program
  now writes to the console the shell lends (`user::terminal::Client`).

## 4. Crates: which could go, by reading

The 53 are the platform's. By name and by the manifest of `wasmtime` 48.0.12 **[R]** (not tried: any removal is a patch, and
the plan stops the trial at a patch):

| Crates | Why they are there | Could go? |
|---|---|---|
| `encoding_rs`, `semver`, `wasmtime-internal-component-util` | the feature `component-model` lists them (`encoding_rs`, `semver`, the macro helper) | No: they are the cost of components |
| `futures` (and 6 `futures-*`), `slab`, `pin-project-lite`, `scopeguard` | `component-model-async` (`dep:futures`, `alloc`) | No |
| `cranelift-bforest`, `-bitset`, `-entity`, `target-lexicon`, `gimli`, `object`, `wasmparser`, `bumpalo` | `wasmtime-environ`, shared with the compiler | No |
| `postcard`, `cobs`, `serde`, `serde_core`, `sha2`, `digest`, `block-buffer`, `crypto-common`, `generic-array`, `typenum`, `cpufeatures` | reading a compiled file (`postcard`) and checking its hash (`sha2` + its 6) | Only with a patch |
| `libm`, `libc`, `core_detect`, `hashbrown`, `indexmap`, `equivalent`, `foldhash`, `memchr`, `simdutf8`, `smallvec`, `log`, `anyhow`, `thiserror`, `bitflags`, `cfg-if` | small, general | Few: `libc` is a dependency by name and not used on a bare target **[G]** |

**Only at build time (23 crates on the host, not in the ELF) [M]:** `async-trait`, `multiversion_no_op`, `pulley-macros`,
`rustversion`, `serde_derive`, `thiserror-impl`, `wasmtime-internal-component-macro`,
`wasmtime-internal-versioned-export-macros`, and what they use: `proc-macro2`, `quote`, `syn` (two versions), `unicode-ident`,
`heck`, `itoa`, `zmij`, `serde_json`, `id-arena`, `leb128fmt`, `semver` helpers, `wasm-encoder`, `wasm-metadata`,
`wit-component`, `wit-parser`, `wasmtime-internal-wit-bindgen`. The last six come from `wasmtime-component-macro`, which
`component-model` pulls whether or not a host uses `bindgen!` (it does not here). **They are code that runs in the build.**

## 5. Other numbers

| What | Result |
|---|---|
| Compiled components | `calc.cwasm` 172,576 bytes (from a 74,800-byte `.wasm`), `wait.cwasm` 215,816 (from 97,845) **[M]** |
| Compiler for Pulley, `w0-compile` on Linux | binary 18.5 MB (with `std` and the host's x86-64 backend, not stripped); compile of `calc` 0.07 s, `wait` 0.09 s; peak resident memory 14.5 and 14.9 MB (mostly the compiler's own image) **[M]**. These are small inputs; the growth with the input was not measured |
| Load of a compiled file | `calc` 84 to 216 ms under TCG, 1.7 ms under KVM; `add(2,3)` 15 to 18 ms and 28 µs **[M]** |
| Whole program run | 1.4 to 2.0 s wall under TCG (643 ms CPU); 329 ms under KVM (30 ms CPU) **[M]** |
| `run --mem` needed | 12M was enough; mapped peak 8,128 KiB **[M]** |

## 6. What the owner is asked

1. **Speed.** The plan's table puts any 30 to 100x in "ask", and QEMU TCG measured 31 to 85x (checksum) and 0.8 to 1.2 s to the first
   answer. KVM and Linux, which are real processors, measured 11 to 21x and 35 ms. **My reading: the engine is inside the
   go line on real silicon; the TCG figures are the emulator's. Your call whether to take it as that.** Real hardware on the
   laptop is a one-boot check if you want it.
2. **Crates:** not an ask any more: 53 against a go of 60 (the 69 I reported was wrong, section 1).
3. **The fiber stack** (section 2) as a condition for W1.
4. **Wasmtime in master** stays a decision of its own (`docs/design-wasm-programs.md` section 6). Not asked here.

## 7. What is not done

No host-overflow test. No fiber-stack measurement. No laptop run. No `exit-with-code`. No compile-time measurement on a large
input. The three lock files are committed; `wasm0/Cargo.lock` was last refreshed before the program member, and CI
regenerates it.
