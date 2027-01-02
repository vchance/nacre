# WebAssembly as a program like any other

Status: **a design; stage W1 was approved by the owner on 2026-12-31, with WASI 0.3 first** (0.1 comes after, not now), and
Wasmtime in Nacre's main version: kept up to date by us, never in the kernel. The other stages are not decided. Written
2026-12-31 for the owner's goal: *"I want to make wasm a first
class citizen in Nacre. No different than running any other program."* The owner stays with Wasmtime and wants native code
(JIT) considered. It builds on `docs/design-wasi.md` (the runner, the gate, the policy) and on the trial W0
(`docs/plan-wasi-w0.md`, results in `docs/wasi-w0-results.md`; the trial's code is on the branch `wasi-w0`, which is not merged). No code was compiled or run for this
text on the Mac. Every statement carries a mark:

- **[R]** read in a source: a file here, or a page of Wasmtime 48.0.12 (linked or named).
- **[M]** measured, in W0, on a GitHub runner (Linux, or Nacre under QEMU TCG as said).
- **[G]** a guess or an estimate, with what it rests on.

## 1. What "no different" means

Today: `run [options] /bin/tool args`. The goal: `run [options] /bin/tool.wasm args`, and nothing else the person must know.

| Point | For a native program today | For a `.wasm` | Same? |
|---|---|---|---|
| Told apart | The shell reads the file and the loader checks the ELF header **[R]** `docs/design-posix.md` 4.1; that the shell **decides** by content is the rule proposed here **[G]** | By content, the first four bytes `\0asm` and the version (module `01 00 00 00`, component `0d 00 01 00`) **[R]** the binary format. Never by the name | Same rule |
| Options | `--mem`, `--read`, `--write`, `--space`, `--lib` | The same words, with the same meaning. `--mem` also bounds the engine and the component's own memories; `--lib` is refused (a component has no shared libraries) | Same, one refusal |
| Policy file | `run --policy f.toml` **[R]** `docs/design-policy-file.md` (branch `policy-file`) | The same file and the same question "start it? y/n". `design-wasi.md` section 7 plans the same keys | Same |
| Limits | Memory and threads of the domain; CPU share | The runner's domain carries them. The component's own limit is `--mem` too (a `ResourceLimiter`, **[G]** about 40 lines) | Same |
| Console | Standard output through the console the shell lends | `wasi:cli/stdout` and `stderr` map to it; stdin the same **[G]** | Same |
| Arguments, environment | The start block | `wasi:cli/arguments`, `environment` (a core module via `args_get`) | Same |
| Files | The file service, folders by capability | `wasi:filesystem` preopens are the same folders. No more than `--read` and `--write` name | Same |
| Exit status | The code in the start block; the shell prints it | `exit-with-code`, or the return of `run`. W0 saw `exit-with-code` refused as an unknown import, so this one is **to be written** **[M]** | Same once written |
| `list`, `end`, `access` | The shell's | The runner **is** the program the shell lists. `access` shows the runner's folders; `end` ends its domain, so the component with it | Same, no work |
| Programs that start programs | `posix_spawn` **[R]** `design-posix.md` section 6 | No spawn in WASI 0.3 as a standard. A component that needs one is refused unless a host interface is given (`nacre:spawn`) that starts only what the policy names, with the policy cut down, never wider **[G]** | **Differs**, on purpose |
| Libraries | `--lib`, a shared file | None. A component is whole | **Differs**, by the format |
| Threads | The domain's threads | One thread for the engine. A component's tasks are the engine's, on one thread **[R]** W0 and `design-wasi.md` section 3 | **Differs** |
| Speed | Native | Pulley about 11 to 21 times slower than the same Rust code, on a real processor (Linux, and Nacre under KVM) **[M]**; up to 85 times under QEMU TCG, which slows an interpreter more than native code **[M]**. Native code: section 3 | **Differs** until native |

**What a component adds.** Its imports are in the file and known before the first instruction. The shell can read them and
say, before it asks "start it?": *"needs: files, the clock, the network; the policy gives files, the clock. Lacks: the network.
Refuse, or start with that import turned to a refusal?"* A native program cannot say this; it learns what it lacks when it
calls. **[R]** W0 used `define_unknown_imports_as_traps`, so a missing import is a plain refusal at call time too **[M]**.

**What must stay different, and why.**

1. **A compiled form exists.** A `.wasm` is not run as it is. Something turns it into Pulley or machine code first (section 3).
   Native programs have no such step. The first start of a new file is slower; the next is not (the result is kept).
2. **A compiled file is trusted as native code is** (changed with part 3, 2026-12-31; it said "never taken from a person").
   `design-wasi.md` took a `.cwasm` as input. Wasmtime trusts the contents of a compiled file, so a crafted one runs as code
   in the runner **[R]** `design-wasi.md` section 2. Part 3 takes `run /bin/x.cwasm` from a person, as `run` takes any
   native program from one, and says so: a forged or damaged `.cwasm` can run any code inside the runner's domain, use
   everything that ONE start was given (the console, its `--mem`, its folders) and end with any code; nothing beyond that, except
   what it can overwrite through `--write`. Nacre does not compile a `.wasm` itself yet (it is refused in words), so the file
   comes from `nacre-wasm-compile` on another machine.
3. **One domain per program, always.** As today. The component's own sandbox is a second layer, not a replacement.

## 2. Compiling on Nacre: what Cranelift needs

A plain `.wasm` has to be compiled before it runs, even for Pulley, since Pulley code is made by the same compiler
(Cranelift with the `pulley` target) **[R]**. W0 built a runner that only *loads* compiled files, with no compiler in it; the
compiler ran on Linux, in `w0-compile` **[M]**. So for "no different" the compiler has to be on Nacre.

**What Cranelift is.** Wasmtime's compiler: it turns WebAssembly into machine code for x86-64, AArch64, RISC-V and into
Pulley bytecode. It is Rust, about the same project as Wasmtime and kept by the same people. One does not need it to run a
compiled file; one does need it to make one.

### 2.1 What keeps it from building without `std` (named places, 48.0.12)

| # | Place | What | Mark |
|---|---|---|---|
| 1 | `crates/wasmtime/Cargo.toml` | `cranelift = ["dep:wasmtime-cranelift", "std", ...]`: the feature that brings the compiler **switches `std` on** | **[R]** |
| 2 | same | `parallel-compilation = ["dep:rayon", "std"]`. Off by default for us; rayon is a thread pool over `std` | **[R]** |
| 3 | `crates/environ/Cargo.toml` | the `compile` feature of `wasmtime-environ` has `'std'` in it, with `wasm-encoder`, `wasmprinter`, `gimli/write`, `object/write_core` | **[R]** |
| 4 | `crates/cranelift/Cargo.toml` | `gimli = { features = ['std'] }` and `object = { features = ['write', 'std'] }` are written as plain dependencies, not behind a feature | **[R]** |
| 5 | `crates/cranelift/src/lib.rs` | no `#![no_std]`, no `cfg(feature = "std")`: the crate is built against `std` throughout | **[R]** |
| 6 | `cranelift-codegen` | has a `std` feature (default on) and is **checked upstream without it**: CI runs `cargo check -p cranelift-codegen --no-default-features --features x86,arm64,riscv64` on `x86_64-unknown-none`, and `cranelift-frontend --no-default-features` | **[R]** `main.yml`, step "Platform: x86_64-unknown-none" |
| 7 | `cranelift-native` | detects the processor's features through `std`. Not needed for Pulley, where the target is fixed | **[G]** |
| 8 | the glue that drives it: the thread of `Engine::precompile`, timing, the incremental cache (`incremental-cache` = `postcard`, `sha2`) | what in `wasmtime-cranelift` uses `std::` beyond 4 and 5 is **not counted** (a read of the whole crate was not done) | **[G]** |

**Reading:** the code generator core is meant to be `no_std` and is tested so. The part that connects it to WebAssembly
(`wasmtime-cranelift`, `wasmtime-environ` compile side) is not, and the manifest forces `std` on it in four places. The
upstream CI builds that glue for `wasm32-wasip1` (which has `std`), not for a bare target **[R]**.

### 2.2 Work, size and memory

| Way | Work | Size of the compiler | Mark |
|---|---|---|---|
| **A. Patch the glue to `no_std`** (items 1 to 5, plus what 8 finds) | A fork kept against every Wasmtime release: **2,000 to 6,000 changed lines**, mostly `std::` to `core::`/`alloc::`, and moving the four forced features behind a flag. Upstream might take it; they accept `no_std` work for the runtime, none is known for the compiler | the same | **[G]** from counting the places above, not the lines |
| **B. Run `w0-compile` as a program on a `std` port** | No Wasmtime change. The port: a Rust `std` target for Nacre. `design-posix.md` 3.2 puts it second, and out of tree it needs nightly and `-Z build-std` **[R]**. About 6,000 to 10,000 lines for threads, time, files, a memory map for the heap **[G]** | the same | **[G]** |
| **C. Run it as a program on our C library** | Not possible: Cranelift is Rust. Only the C part of an engine (WAMR, wasm3) would go this way, and none of them has the component model | | **[R]** `design-wasi.md` section 3, table row for Wasmi |

**Size.** `w0-compile` for Linux x86-64 is **18.5 MB** as built in W0 (release, with `std`, Pulley and the host's x86-64 backend,
not stripped) **[M]**. The packed sources are 266 KB for `wasmtime-internal-cranelift` and 1.19 MB for `cranelift-codegen`
**[R]** crates.io. With Pulley only and stripped, **[G]** 6 to 10 MiB. Either is over today's 4 MiB limit for a program
file (section 5); the 18.5 MB build is over the shell's whole 16 MiB too.

**Time and memory, measured on small inputs only.** `calc.wasm` (75 KB) compiled to Pulley in 0.07 s and `wait.wasm` (98 KB) in
0.09 s, peak resident memory 14.5 and 14.9 MB **[M]**. Most of that memory is the compiler's own image, so the run says how
big the compiler is, and almost nothing about how memory grows with the input. For a larger input the compiler holds the
wasm, its IR for the function being compiled (it works function by function), and the whole output. **[G]** time grows about
linearly (1 MB about 1 s, 20 MB about 20 s, one thread), memory by 2 to 4 times the wasm's size on top of the compiler. The
table below is that guess; **it should be measured on a real 1 MB and 5 MB component before W4** (a job on a runner).

| Component | Compiler memory **[G]** | Output **[G]** | Fits today? |
|---|---|---|---|
| 1 MB | about 25 MB (compiler 15 + 4 to 10) | 1.5 to 2.5 MB | No: the compiler alone is over the shell's 16 MiB |
| 5 MB | about 35 to 50 MB | 8 to 12 MB | No |
| 20 MB | about 100 to 150 MB | 30 to 50 MB | No, and over the 32 MiB a domain can map at once **[R]** `limits.md` 1.1 |

**Which is less to keep up over the years.** A is a fork of the part of Wasmtime that changes most (every release moves
Cranelift's interfaces). B keeps Wasmtime as it is and puts the cost in a port that has to follow Rust `std` instead, a
moving target as well, but one the owner already plans (`design-posix.md`) and one that every other Rust program from
crates.io then uses too. **Recommendation: B.** A only if the port is refused; it buys one thing, a compiler without `std`
inside the runner, which the design does not want anyway (section 3).

## 3. The translator, as a program with no rights

Cranelift is the largest and most complex code in the design, and it reads hostile input. So it runs in a domain of its own
with **no rights but its input and output**: no folder, no network, no clock but the one every program has, no print
capability beyond a log line. A fault in it gives an attacker an empty domain.

```
person: run /bin/tool.wasm a b
 shell: read, tell by content, hash (SHA-256)       -- shell: trusted
 shell: look in the store for  hash + engine + target
        found  -> go on
        absent -> start `translate` with the wasm in a read-only object and an empty output object
                  `translate` writes compiled bytes into the output object, ends (exit code says why it failed)
                  shell: check size, store the bytes under the key
 shell: start the runner, give it the compiled bytes, the policy's capabilities
 runner: deserialize, instantiate, run
```

**The result is kept under the content's hash.** Key: `SHA-256(wasm)` + Wasmtime version + a hash of the `Config` (the flags that
change the code) + target (`pulley64`, `x86_64`, `aarch64`). **By whom:** the shell, into a folder no program is handed
(as `.nacre`, `docs/design-shared-libraries.md` section 3.3 **[R]**). **Who may trust it:** the runner, nobody else.
No person puts a file there; a person can delete it (it is rebuilt). A compiled file in the store is exactly as
trusted as the translator that made it; if the translator is taken over, every file it makes from then on is hostile code
for its runner. That is why the translator is small in rights and why the store is keyed by hash: **a file made before the
take-over stays good**, since its key is the content's hash and the compiler's version. Whether to **sign** the entries
(so that a disk edited from outside is noticed) is the same question as `docs/design-signed-boot.md`; **[G]** not needed
at first, since only the shell can write the store.

### 3.1 Pulley or native first

| Form | Needs from the kernel | Speed | Risk |
|---|---|---|---|
| **Pulley** | Nothing: the bytes are data in the runner's heap **[M]** W0 | 11 to 21x slower than native on a real processor (Linux; Nacre under KVM) **[M]**; 13 to 85x under TCG, which is noise from tiny native times **[M]** | A fault in the interpreter; no executable memory in any program |
| **Native, mapped by the shell** | Nothing new: `MAP_INTO` with `READ|EXECUTE`, which the shell already uses for every ELF file **[R]** `abi/src/lib.rs` call 26, `docs/domains.md`. One memory object can be writable in the shell and executable in the runner **[R]** `design-posix.md` 4.1 and the domain test below | **[G]** 1.5 to 3 times native Rust | A crafted `.wasm` that tricks Cranelift into bad code is arbitrary code **in the runner**; the domain still holds |

**Recommendation: Pulley first, native second, one key apart.** The target is part of the key, so a store can hold both; the
runner tries native when the shell offers it and Pulley otherwise. Pulley needs no kernel, no shell code for executable
memory, and nothing for unwinding. It is the form W0 proved **[M]**. Native is added when someone's workload shows the speed
matters (section 6).

### 3.2 What native code adds

| Need | What | Mark |
|---|---|---|
| The shell maps the code | The runner cannot (no `CONTROL` on its own domain **[R]**). It writes into an object, asks the shell by endpoint. The shell **copies** into an object of its own, derives a capability without `WRITE`, `MAP_INTO` read-execute, answers with the address. The runner's capability to the copy never existed, so W^X holds for the object, not only for each mapping | **[R]** kernel facts, **[G]** the shell part, 300 to 500 lines |
| Wasmtime accepts it | `CustomCodeMemory` has the three methods `required_alignment`, `publish_executable`, `unpublish_executable`; a raw deserialize path takes memory the host already placed. The no_std example of Wasmtime does this | **[R]** [`CustomCodeMemory`](https://docs.wasmtime.dev/api/wasmtime/trait.CustomCodeMemory.html), `examples/min-platform`; **[G]** that it works with `custom-virtual-memory` off |
| Traps without signals | W0 runs Pulley with `signals_based_traps(false)`, the same setting native code would use, so every check is in the code: bounds in software, stack limit by a counter. Slower than signals (about 10 to 30% **[G]**) | **[R]** setting, **[G]** cost |
| Unwinding | The custom platform file registers unwind information as a stub that does nothing **[R]** `vm/sys/custom/unwind.rs`. With no signals, a trap leaves by returning an error code, not by unwinding, which Cranelift's code supports **[G]** | **[G]** |
| Instruction cache | x86 needs nothing; AArch64 the kernel does at `MAP_INTO` **[R]** `abi/src/lib.rs`, `kernel/src/arch/aarch64/user.rs` | **[R]** |
| SSE | Cranelift emits SSE; programs are built soft-float, the kernel saves SSE state on switch **[R]** `kernel/src/arch/x86_64/fpu.rs` | **[R]** |
| One file per processor | The key has the target. Baseline features only, for one image on any machine | **[G]** |

**Is any kernel change needed?** For Pulley: none **[M]**. For native by the shell: none **[R]**, `MAP_INTO` read-execute exists
and the host test shows one object executable in two domains and writable in neither
(`core/src/tests/domains.rs`, `one_object_is_code_in_two_domains_and_need_stay_writable_nowhere` **[R]**). For a
**compiler inside the runner** (a real JIT, code made while running): yes, a "write, then execute" permission, which today
does not exist (`MAP_INTO` refuses both bits; `INVALID`, `core/src/scheduler.rs` near line 4963 **[R]**). It would need a
way for a program to ask, a count of writable and executable mappings per object, a seal call that fails while a writable way
in exists, a budget for code pages, and a policy key **[G]**. **Recommendation: do not build it.** The translator-as-a-program
gives the same speed with no program that makes its own code, which keeps the rule "no program writes what it runs".

## 4. Core modules and WASI 0.1, 0.2, 0.3

What people really have (from the toolchains, **[G]** from knowledge of the ecosystem, not checked by reading today):

| Form | Who makes it | What it needs from us |
|---|---|---|
| **Core module with WASI 0.1** (`wasm32-wasip1`, wasi-sdk C, TinyGo, many CLI tools, Lua, SQLite, ImageMagick builds) | The most programs today | One host with about 45 functions (`fd_read`, `fd_write`, `path_open`, `args_get`, `clock_time_get`, `proc_exit`, `random_get`...) **[G]**; no component model. Smallest to host. Pulley's component and async features are not needed, so the engine is smaller than W0's |
| **Component, WASI 0.2** (`wasm32-wasip2`, componentize-py, jco) | Newer Rust, Python, JavaScript | The component model and the 0.2 interfaces (about 40 of them across `cli`, `io`, `filesystem`, `clocks`, `random`, `sockets`, `http`) with synchronous `wasi:io/poll` |
| **Component, WASI 0.3** (`wasm32-wasip3`) | Rust 1.100 and later | The same with async `future`/`stream`. W0's target **[M]** |

Wasmtime can wrap a 0.1 module as a component with an adapter and then run it through the 0.2 host **[G]**. That halves the
host code (one set of interfaces) and costs the component model in the engine for every program.

| Choice | Host code we write | Covers | Cost |
|---|---|---|---|
| 0.1 only | about 1,500 lines **[G]** | most existing tools | A dead end: 0.1 has no sockets that work like others, no async |
| 0.2 plus 0.1 by the adapter | about 4,000 lines **[G]**; `wasmtime-wasi` is not usable (needs `std`, tokio; **[R]** `design-wasi.md`) | all but 0.3 | The adapter is a Wasmtime component we ship in the image |
| 0.3 plus 0.2 plus 0.1 | about 7,000 lines **[G]** | everything above | 0.3's host side is the hard one (async `future`, `stream`, `Store::run_concurrent`), which W0 did for two functions |

**Owner's decision (2026-12-31): 0.3 first; 0.1 after, not now.** My earlier recommendation was the other way round (0.1 has
the most programs for the least host); the owner chose the interface the engine was proved with in W0. 0.2 comes with the
adapter, whenever 0.1 does. The runner of W1 is built for components, and a core module later uses the same engine.

## 5. Limits, and outside code

**Limits that stand in the way.**

| Limit | Value | Where | What it stops | Mark |
|---|---|---|---|---|
| A program file | 4 MiB | `storage.rs` line 812 | The compiler (18.5 MB as built **[M]**, 6 to 10 MiB stripped **[G]**). W0's runner was 2.68 MiB with two components inside **[M]** | **[R]** |
| What a `run` program can have (`--mem`) | comes out of the shell's 16 MiB (`SHELL_PAGES` = 4096) | `user/src/bin/root.rs` line 840 | The 5 and 20 MB components, and the translator's memory | **[R]** |
| Mapped at once | 32 MiB a domain | `docs/limits.md` 1.1 (this text may be older than the code) | A compiled 20 MB component read into the heap | **[R]** |

**Raising them is a change to the shell's limits, outside W0**, and the owner's decision. What it would be: the file limit
to 16 MiB; the shell's pool to 64 MiB, or a pool by policy (`--mem` above 16 MiB asks and is allowed only for named
programs); the domain mapping limit to 128 MiB. **[G]** about 100 lines in `root.rs` and the shell, and the tests that
check the numbers. W0 ran in 8 MiB of heap **[M]**.

**Outside code in master.** Today: `third_party/crates/` holds the crates of TLS, vendored, pruned, hashed
(`third_party/MANIFEST.txt`); never edited by hand; `deny.toml` checks licences; the C tree for the POSIX layer is allowed but
has none yet **[R]** `docs/third-party.md`. Wasmtime and Cranelift would be the second exception and several times larger.

| Question | Proposal | Mark |
|---|---|---|
| Where it lives | A workspace of its own, `wasm/` (as `tls/`), with the vendored crates in `third_party/crates/` beside the TLS ones, listed in the same `MANIFEST.txt`. `deny.toml` takes `Apache-2.0 WITH LLVM-exception` (D4 of the W0 plan, today on the branch only) | **[G]** |
| How it is updated | One long-term line (48 now, to 2028), moved by the owner's yes; security patches of the line (48.0.x) taken by the script `vendor` and checked by `verify`. A move to the next line (60, a year from now) is a stage, not a chore | **[R]** `design-wasi.md` section 3 on lines |
| Size of the tree | 53 outside crates are linked into the runner (x86-64; 52 on AArch64) **[M]** W0, counted with `cargo tree -e normal,no-proc-macro`; 23 more run only at build time on the host (proc-macros and what they use). Cranelift would add its own: **[G]** 25 to 40 more | **[M]**/**[G]** |
| What is in an image | The shell and the **runner** (2.7 MiB **[M]**) if the owner wants `.wasm` from the first boot; the **translator** and the **cache folder** are files on a volume. An image of today holds only what boots | **[G]** |
| What is a file on a volume | The translator (6 to 18 MB **[M]/[G]**), the adapter component (about 100 KB **[G]**), the store, the policy files, every user's `.wasm` | |

**Unpatched code is a cost.** Nobody but us watches security releases of vendored crates. A weekly check that prints
what `cargo audit` says about `wasm/Cargo.lock` runs on a GitHub runner (like `verify`), never on the Mac.

## 6. Stages

Each stage is useful alone. Lines are **[G]**.

| Stage | What the person gets | Needs | Lines | Decision |
|---|---|---|---|---|
| **W0** (done) | Nothing to the person. The engine runs components on Nacre, no `std`, Pulley | **[M]** | about 1,500 (trial) | Results in `docs/wasi-w0-results.md` |
| **W1 runner (approved 2026-12-31, WASI 0.3 only)** | `run [--policy a.toml] FILE` for a compiled component (compiled elsewhere, with `w0-compile` on a runner or a Linux machine), told by content, the policy, the console, clocks, random, arguments, exit status, the folders. It is run as a native program is: its rights are the run's rights, and it is never called sandboxed by WebAssembly. No network, no translator, no native code | ABI 6.0; the guard-page condition of 6.1 | 3,000 | Done as four small pull requests (outside code; runner; the start; how a person gets a compiled file) |
| **W2 core modules, WASI 0.1** | `run /bin/tool.wasm` for the many existing tools, still compiled elsewhere | W1 | 2,000 | After W1, not now |
| **W3 the shell names what lacks** | Says what the component imports and the policy does not give, before the question | W1 | 400 | Inside W1's third pull request |
| **W4 translator** | `run /bin/tool.wasm` of a file that was **not** compiled elsewhere; the store; a first start slower, the next as fast | the compiler as a program (section 2, way B), the raised limits (section 5) | 1,500 plus the `std` port (**[G]** 6,000 to 10,000, owned by `design-posix`) | The port, the limits |
| **W5 native** | The same, 1.5 to 3 times native speed | W4; shell code for `MAP_INTO` of the copy | 800 | If the speed matters |
| **W6 0.2 and 0.3 hosts** | Components from Python and JavaScript, async | W1 | 3,000 and 3,000 | |

**Owner's decisions, with a recommendation:**

1. **Wasmtime in master, as the second outside-code exception?** **Decided yes, 2026-12-31** (53 outside crates linked, kept up
   to date by us, never in the kernel).
2. **Compiler on Nacre: way A (no_std fork), or B (`std` port)?** Recommend **B**, and not before the POSIX layer's `std` is
   under way for its own sake. Until then W4 waits and W2 ships compiled files.
3. **Raise 4 MiB and 16 MiB?** Recommend **yes**, at W4 and not before: a file limit of 16 MiB and an optional larger `--mem`
   granted by policy.
4. **Pulley first, native second?** Recommend **yes**.
5. **A "write, then execute" permission for the runner?** Recommend **no**; the translator makes the code, the shell maps it.
6. **Which WASI first?** **Decided: 0.3 first**, then 0.1 (and 0.2 with the adapter).

## 6.1 A condition for W1: the stacks of a component's fibers

W0 found that a component's fiber stacks come out of the runner's heap, and that **there is no guard page below them**.
**[M]** The guest's own recursion is stopped by Pulley's stack limit (`deep` ended in "call stack exhausted" and the runner
went on). **A host overflow is not stopped:** host frames (the engine's, and ours: a `func_wrap_concurrent` closure, a
`ResourceLimiter`) run on the same stack, and nothing checks them. An overflow writes into the heap beside it, silently.
It stays inside the runner's own domain, so it reaches no other program; but a hostile component could aim at it to
corrupt the runner and then act with the runner's rights.

**Whether we can give Wasmtime our own stacks.** **[R]** Yes, in the version we use:

- `Config::with_host_stack(Arc<dyn StackCreator>)` is gated only on the `async` feature, not on `std` (`config.rs` 48.0.12).
- `StackCreator::new_stack(size, zeroed) -> Result<Box<dyn StackMemory>, Error>`; its documentation says there should be at
  least one guard page below the stack. `StackMemory` has `top()` (page aligned), `range()` and `guard_range()` (`runtime/stack.rs`).
- The on-demand allocator uses it when set (`FiberStack::from_custom`), and the default path in the no-virtual-memory build,
  which W0 runs, is `FiberStack::new`, heap memory with `guard_range() = None` (`crates/fiber/src/nostd.rs`: "without mmap or
  guard pages").
- Both traits are plain `alloc` Rust. **[G]** nothing in them needs `std`; not compiled.

**On Nacre:** the creator maps a memory object with `MAP` at an address chosen from a range kept free, **leaving the page
below unmapped**. There is no `mprotect`, and none is needed: a page nobody mapped faults, and the kernel ends the domain
**[R]** `docs/faults.md` lines 11 and 72 (a fault with no handler ends the whole domain); the person sees "ended", not a corrupted run.
The cost is address space and one `MAP` per stack, and `unmap` when the stack is freed (delete the capability **[R]**
`abi/src/lib.rs`). A stack of 512 KiB is 128 pages **[M]** (W0 sets `async_stack_size(512 KiB)`).

**How deep can host frames get?** **[M]** (part 2a, `w1`, KVM-less TCG boot of 2026-12-31): a host function called from the guest runs
**2,041 bytes** below the top of its fiber stack, at guest recursion depths of 0, 100, 1,000 and 4,000 alike, and the most any fiber
stack had written (first word that is not zero, counted from the bottom) was **3,072 bytes of 524,288**. The guest's frames are
not on the fiber stack: Pulley keeps them on a stack of its own, in the heap. So the host's share is small and does not grow
with the guest's depth. What it will be for the heavier host functions of 2b and 2c (a file read, a write) is measured again when
they exist; `w1` prints the figure each time. Until then the 512 KiB is far more than used, and is not lowered.

**Condition for W1, and for the runner (part 2 of W1), not for the engine crate of part 1 (met in part 2a, 2026-12-31):** the runner uses
`with_host_stack` with a creator that maps its stacks with an unmapped page below (`wasm/runner/src/pool.rs`, `wasm/engine/src/stacks.rs`),
**and** a test overflows a host frame on purpose and sees the domain end (`w1-smash`, matrix machine `x86-full-wasm1-smash`: the host
function is on a pool stack, recurses, and the shell reports `w1-smash crashed: write of ...` and is at its prompt again; the program never
says "survived").


## Part 2b: what a command component is given (built 2026-12-31)

**[M]** boot `x86-full-wasm2` (`w2` running `wasm-guests/cli`, Rust `std` for wasm32-wasip3):

| What | How | Result |
|---|---|---|
| Arguments | `get-arguments` from the shell's start block, the program's own name first | `/bin/w2 hello world` gives 3 |
| Standard output and error | `write-via-stream` makes a consumer that writes each chunk to the lent console as it arrives, and a `future` that is ready, with how it went, when the stream is dropped | both appear at the console (the shell lends one console; the two are not told apart there) |
| Standard input | `read-via-stream`: a producer that reads the console in line mode; **it blocks the whole runner while it waits** (one thread). The shell's prompt comes back only after Enter when stdin is read first, as for any program that reads | a typed line came back as 11 bytes |
| Exit status | `exit-with-code`, or `run` returning `ok` (0) or `error` (1), written on the start block's status page | `exit 7` shows `exited with code 7` |
| Refusal | an import that is not given, a trap, or a file with no `wasi:cli/run`: **one line first**, `NAME: refused: ...`, and exit code `0x7fff_fe01` (2147483137), above anything a component can say (0 to 255), beside `VERSION_MISMATCH` (`0x7fff_fe00`); the shell shows it as a number for a native program, and in words for a component (part 3). Before the line the runner cancels a half-written line of the component (CAN, colours reset, a newline unless the last byte was one). An `exit` while the component is made ready is an exit, not a refusal | `w2: refused: the component asked for 'wasi:clocks/system-clock@0.3.0#now', which it is not given`; `w2: refused: wasm trap: wasm 'unreachable' instruction executed` |

Not given in 2b, so a refusal when asked for: the date and time, files, the network, terminal handles. **Random numbers are given since the owner's decision of 2027-01-01 (every program gets real ones): `wasi:random/random` and `insecure` come from Nacre's generator (the start block's read-only handle `entropy`), whole or a trap that says there is none, and never a number that could be guessed; `insecure-seed` (which Rust's `std` takes its `HashMap` keys from, and which the WIT allows to be deterministic) is the generator's numbers when there is one, otherwise the monotonic clock and a constant (no address of the runner in it): **no secret**, they only slow an attacker's chosen collisions; at most 64 KiB in one call: a request for more gets 64 KiB (a short read, which WASI 0.3 allows), and 0 bytes is an empty list.**
The environment is empty and there is no initial directory. What ends a component, as it ends any program (`docs/terminal.md`: a program that neither reads nor watches is not ended by Ctrl-C):

| Where it is | What ends it | Code |
|---|---|---|
| Reading standard input | Ctrl-C: the console ends the read and the runner ends with it | 130 |
| Waiting for a clock, or writing a great deal | Ctrl-C: the runner **watches the console** and looks at it while it waits and between two messages of output | 130 |
| Computing only | Nothing but Ctrl-] and `end N` of the shell, which end any program. Nothing counts its instructions (a fuel or epoch limit changes the compiled file, a decision for a later stage) | none said |
| Waiting for what can never happen (nothing woken, no timer) | The runner: a refusal, `it waits for something that cannot happen`, not a spin | refused |
| Memory | `run --mem` | |

A component is a program like any other: Ctrl-C does not end the domain, and a compute loop is ended as a native one is.
**Limit, not tested:** a task that a component started and that writes after its `run` returned is not driven by the runner; its
output may be lost. The test component is `std` only and cannot start a task. Everything the runner prints about a component
(import names, trap reasons) has its control characters written out, so that it cannot move the cursor or pass for a line of the
runner's own (the component's own standard output is its own, as any program's is).

## Part 2c: the folders a run was given (built 2026-12-31)

`wasi:filesystem` 0.3 over exactly the folders of `run --read` and `run --write`, and nothing else. The runner holds one file
service session, opened through the grant the shell handed over (`start::kind::PATH`, `PATH_WRITE`, as `docs/design-posix.md` 4.2).
It takes no right that it was not given: the session's handles 1, 2 and so on are the folders, in the order of the start block. No
kernel or ABI change, no raised limit (program 4 MiB, `--mem` 16 MiB). **[R]** until the boot `x86-full-wasm3` has run on the head of the pull request (after the review of 2026-12-31 the rows of *Review* below are new); the first boot passed every earlier row, 21.7 s **[M]**.

| Rule | How it holds | Test (`x86-full-wasm3`, `wasm-guests/cli/src/files.rs`) |
|---|---|---|
| A path cannot leave its folder | `wasm/engine/src/path.rs`: `..` anywhere, a leading `/`, an empty path, a NUL, a name over 255 bytes or a path over 1,024 are refused (`not-permitted`, `no-entry`, `invalid`, `name-too-long`); the service resolves names only below the handle it is given, so this is the second wall | raw `open-at` of `../secret/s`, `/secret/s`, `sub/../../secret/s`, `sub/..`, ``, `a\0b`, 300 bytes; host tests in `start/tests/wasm_text.rs` |
| A folder given for reading refuses every write | A descriptor below it is read-only for good: `open-at` with write, create or truncate, `set-size`, `create-directory-at`, unlink, remove, rename, write and append streams all answer `read-only` before the service is asked; the service's grant has no write right either | the same calls on `/in`, and `set-size` on a file opened for reading |
| `.nacre` is not reachable | Any name `.nacre` is `no-entry` and is not listed | `in/.nacre/x` exists on the pool; opened raw and through `std`, listed through `std` |
| Nothing given, no preopens | `get-directories` is the empty list; there is no descriptor to ask anything of | `run /bin/w2 fs`: `preopens: 0 []` |
| Open files and reads are bounded | 16 open descriptors (`insufficient-memory` after; the session has 32 handles); one read or write passes at most 64 KiB to the service | 20 opens of one file; a read into room for 1 MiB |
| Refusals become the right errors | `not-found` is `no-entry`, `exists` is `exist`, `not-dir` is `not-directory`, `is-dir` is `is-directory`, `not-empty` is `not-empty`, no space is `insufficient-space`, too large is `file-too-large`, a read-only pool is `read-only`, a denied right is `access`, a full session is `insufficient-memory`, the rest `io` | the lines of the boot |
| What the service cannot do is refused | `link-at`, `symlink-at`, `readlink-at`, `set-times`, `set-times-at` answer `unsupported`.  `stat` has no times. `metadata-hash` and `is-same-object` go by the *name* below the folder (the service has no number for a file that holds in two sessions), so two names of one file differ; the C library asks for the hash for every `stat` and every entry of a folder, so it cannot be refused | set times, symlink, readlink; the hash of a name that is there, one that is not, one outside |

**Review of 2026-12-31 (rows added):**

| Rule | How it holds | Test |
|---|---|---|
| `sync` says when a change may be lost | The runner keeps the commit and the generation of the last change (words 2 and 3 of its answer) and passes them to `SYNC`. `LOST`, a session that went with a change in flight, or two changes of different generations is `io`, said once; as `landed` and `settle` of `posix-logic/src/files.rs` do | `sync` of a written file and of a read-only folder: `ok`. The `io` case needs a service that opens its pool again: **not tested** |
| A single file is not a folder | Each root is looked at when the runner starts; a file is refused with a sentence (`/in/a is a file, not a folder: name the folder it is in`) and the exit code of a refusal. A folder of a stick (`STICK_PATH`) and a file handed over by `--read` of a stick (`FILE`) are refused with a sentence as well, and no longer dropped in silence | `run --read /in/a /bin/w2 fs` |
| A descriptor names an object over time | `is-same-object` and `metadata-hash` mix the path (the root's path name by name, then the names below it) with the commit that made the object (word 3 of `STAT`): a file removed and made again under the same name is another | the hash lines of the boot; two objects of one name over time: **not tested** |
| A session the service closed | The runner opens another for the next call that goes to a folder of the grant (a look-up from a root is made again once); a descriptor of the session that went answers `io`, as the C library's does | **not tested** (needs a minute idle) |
| Paths | At most 1,024 bytes (`name-too-long`); `create-directory-at(".")` is `exist` | the lines of the boot |
| A list asks for what it can hold | `LIST_STAT` is asked for `most * ENTRY_ROOM` bytes, `most` being what the reader has room for | 520 names listed whole, thirty directory streams dropped after one piece |
| A rename over a file is whole | One transaction: `BEGIN`, remove the old name, rename, `COMMIT` (`ABORT` on an error, asked again three times on a conflict); this is how nearly every program saves safely. A folder is never taken over (`exist`), a file does not take the place of a folder (`is-directory`), a folder that of a file (`not-directory`) | the lines `rename n over old`, the three kinds, `std` rename over a file |
| A stream dropped halfway gives its handle up | the thirty read streams and thirty directory streams of the boot, and the count of open files after them is 16 again | `open files after dropped streams: 16` |

**What differs from Unix, said once:**
- A file that is removed is gone for its open descriptors too (they answer `no-entry`), not kept until the last one is closed. A
  descriptor follows its object through a rename.
- A folder opened without `mutate-directory` is not stopped from changing names below it: what stops a write is the folder's
  grant, `--write`, not the flag. The sync flags of `open-at` are ignored (every `sync` is the service's checkpoint).
- Ctrl-C does nothing during one write or read (one 64 KiB call to the service); it is looked at between two, as the runner's other
  waits are.
- A descriptor past 16 open is `insufficient-memory`; a written file closed without `sync` is on the drive after the service's next
  checkpoint, as for a native program.

Not in 2c: history, and the length of a path past 1,024 bytes. A component is trusted like a native program (it holds the
grant the shell gave the program, nothing more); this is a runner that keeps a component to the folders it was given, not a sandbox
made by WebAssembly.

**Size and speed [M]** (the program file is read by the shell, at most 4 MiB, and `--mem` comes out of the same 16 MiB):

| Build of `w2` | Bytes | `bench` in the boot (fib 25, a 800k-step loop, a sort of 20k), ms |
|---|---|---|
| opt-level 3 throughout, with symbols (first 2c build) | 4,050,808 | not run |
| opt-level 3 throughout, no symbols | 3,405,000 | 143 / 808 / 193 and 156 / 746 / 194 |
| `s`, Pulley's interpreter at 3, no symbols (now) | 2,127,056 | 145 / 721 / 212 and 150 / 780 / 217 |

The symbols were 0.67 MB and the loader does not read them; `s` takes another 1.3 MB. The interpreter at 3 costs 28 KB (with symbols). The test
component `cli.cwasm` is inside this file (649,488 bytes), so **the runner alone is about 1.4 MiB**, which is what part 3 starts from.
The speed is within what TCG varies between two runs of one build, except the sort, about 10% slower. The cost is per typed host function
(about 12 KB each, 24 for `wasi:filesystem`); making the rarely used ones untyped is the next cut and is not needed now.

## Part 3: `run FILE` of a compiled component (built 2026-12-31)

`run [--mem N] [--read P] [--write P] [--policy F] /bin/x.cwasm ARGUMENTS` starts a compiled WebAssembly component as any program. No
kernel or ABI change, no new start-block version, no raised limit. Booted: `x86-full-wasm4` (run ids in the pull request, #252).

| Point | How it is done |
|---|---|
| Told by content | `nacre_start::wasm::classify` (`start/src/wasm.rs`), on the bytes the shell has read, once: an ELF that Wasmtime made (os-abi 200 and a module or component flag in `e_flags`) is a compiled file; any other ELF is native, which the loader checks as before; `\0asm` is a plain WebAssembly file; the rest is "not a program". The name decides nothing (`/bin/tool` is a component) |
| What is read is what is used | The program file is read once into an object that begins with its length, 8 bytes: the same object is what is classified and what is handed to the runner as a file (`start::kind::FILE`, named `component`, the first of the files). No second look by path. The runner is read the same way, once, into its own place (`RUNNER`), and what is hashed is what is started |
| Where the runner is | One fixed place: **`/bin/wasm-run` in the pool** (never a path that a person or a file names). The shell starts it as a native program from that file, with the component handed over, and the arguments, folders, console and budget of this run: **it has no right that a native program started the same way would not have**, and no right to the folder the component lies in. A compiled component is trusted as native code is, and is never called sandboxed by WebAssembly |
| What the place costs | *On the disk (built):* the image grows by 0 bytes (the runner is 1.4 MiB, in the pool). A program given `--write` over `/bin` can replace it, as it can any program there; **a component's policy may not** (refused, as for the policy file, the program and its libraries, also when the component is on a stick: `the program could change the WebAssembly runner`). The shell hashes the runner (SHA-256, 1.4 MiB) each time it starts it: **about 20 to 120 ms under QEMU TCG** in the boots of 2026-12-31 (`stats` prints it for the last start; the figure varies with the machine that runs the boot), and says one line when it is not the one that was started before in this boot; the new one is remembered only after the component has started, so a "no" to a policy's question does not use the warning up; `stats` shows the hash. **What this does NOT catch:** a runner replaced before the boot, or at the first start. *In the image (not built):* only an image change replaces it, but the boot images are capped by `abi::MAX_IMAGES` (24), and a 25th would be an ABI change; embedding the bytes in the shell program instead adds 1.4 MiB to the kernel image and makes every kernel build compile Wasmtime. *An expected hash in the image:* closes the gap above, and needs a build that knows the runner's hash. The stronger way stays an open choice for the owner |
| A compiled file for another engine | The shell says it plainly, before anything starts: *"this file was compiled by Wasmtime X; this machine runs Wasmtime 48: compile it again with nacre-wasm-compile"* (a compiled file names the major version only), or for another processor (*"compiled for another processor (x86-64); this machine runs pulley64"*), or a core module. The runner checks version and target again itself, when it loads: the shell's sentence is the friendlier one, not the check |
| A plain `.wasm` | Refused with: *"this is a WebAssembly file that is not compiled, and Nacre does not compile it yet: compile it on another machine with nacre-wasm-compile (`wasm-tools/compile` in the Nacre repository, not the wasm-tools of the Bytecode Alliance), and run the .cwasm file it makes"* |
| REFUSED in words | The runner ends with `0x7fff_fe01` after one line of its own (`NAME: refused: ...`). For a job that is a component the shell then says *"N NAME was refused or stopped by the WebAssembly runner (exit code 2147483137): the line above says why"* (the last words only if the console was with it to the end: after Ctrl-] they are left out). A native program that ends with that number is not told this: it is a component's runner only |
| Names | The job's name is the component's file name: `list`, `end`, the "exited with code" line and the refusal show it, not `wasm-run`. `access` shows the component under the name `component` among what it was handed |
| Options | `--mem`, `--read`, `--write`, `--space` as for a native program, except the file itself, which the shell hands over and no option names (the runner's own memory and the component's come out of `--mem`, as `design-wasm-programs.md` section 1 says); `--lib` is refused for a component (**not tested**: the library read comes first). A component counts its `--mem` as asked, as a program does. `--policy` goes through the same path as for a native program (`console/src/policy.rs`, #227): it asks about the file, shows `--read`/`--write`, and nothing about the component's imports yet: *needs / lacks* is not built |
| Memory | **The least `--mem` is 8M** (measured 2026-12-31, `cli hello` and `cli bench`: 8M and 9M ran; 7M, 6M and 5M ended with "no fiber stack" (the heap is about 4.4 MiB, the stack 512 KiB, the runner 1.4 MiB), 4M with an allocation failure, 3M and 2M with a panic of the runner). **Without `--mem` a component is given 8 MiB (decided 2026-12-31)**: a program that is a component by its content (from the pool or a stick; not one that merely has the name) has `COMPONENT_LEAST` when nothing was said, in a policy file too, where the question and `inspect` show that number; an ordinary program keeps its 2 MiB. `--mem` or a policy `memory` below 8M is refused, in one sentence naming `--mem 8M`. On a shell of 64 MiB the automatic 8 MiB is counted like `--mem` (paid from the extra first), under a policy that names no memory too (the person says yes to the question that shows the 8 MiB); what a policy itself names still does not count; on one of 16 MiB what does not fit gets a plain "no room" that names the 8 MiB. A larger component needs more than 8M. In the shell's own 16 MiB, the program file (≤ 4 MiB for a component) and the runner (1.4 MiB) are read, and the shell gives its own capabilities back when the start is made; **but the component's object stays paid from the shell's budget until the job ends** (the runner holds the handed-over file for the whole run), on top of `--mem`. The runner does not drop it after loading: whether Wasmtime keeps referring to the bytes after `deserialize` is not established, so it was left. `--mem 12M` is used by the folder test and passes (the 520-name case needs more than 11M) |

Not in part 3: the imports of a component said before the question (*needs / lacks*), a runner anywhere else, a second runner for core
modules, anything of WASI 0.1 or 0.2.

### The heap does not grow with calls (measured 2026-12-31)

`cli leak` (run by `x86-full-wasm3`) makes the same call 1,000 and then 10,000 times (stat, open, a short read through a stream, a
write to standard output, a 1 ms wait) and the runner says its mapped heap after each count. For every kind it was **4,428 KiB at both
counts**: the mapped heap does not grow with calls (a leak that reuses freed blocks would not show here; one that holds them would). The matrix goes red if 9,000 more calls map more than 64 KiB. The 8.3 MiB seen with
`--mem 11M` failing is the 520-name test (all the names and their listing at once), not growth.

## Part 4: making a `.cwasm` today (the host tool, 2026-12-31)

Nacre does not translate a `.wasm` yet: `run` refuses it in words. A person makes the compiled file on another machine (Linux or macOS,
with Rust), with the tool in this repository, **`nacre-wasm-compile`** (`wasm-tools/compile`; it is not the `wasm-tools` of the
Bytecode Alliance, which does not make this file):

```
cd wasm-tools && cargo build --locked --release -p nacre-wasm-compile
./target/release/nacre-wasm-compile in.wasm out.cwasm
```

| Point | Fact |
|---|---|
| Input | A WebAssembly **component** (WASI 0.3, built for `wasm32-wasip3`) or a core **module** that imports only `wasi_snapshot_preview1` (WASI 0.1, built for `wasm32-wasip1`; Part 5). `wasm-guests/` has examples of both. WASI 0.2 is not taken. The tool tells them by the first eight bytes of the file |
| Version | Wasmtime **48.0.12**, pinned in `wasm-tools/Cargo.lock`; the compiler is Rust 1.101.0 (`wasm-tools/rust-toolchain.toml`). The runner is the same version, and a compiled file names the **major** only (`48`): the runner and the shell refuse another in words |
| Configuration | Taken from `nacre_wasm_engine::config`, the runner's own, so that the file and the runner cannot disagree: target `pulley64`, no native code |
| Output | One `.cwasm`. Made by hand with `/bin/translate`, at most 4 MiB (an `--output`); made and kept by `run FILE.wasm`, at most 8 MiB, which the runner takes; a larger one is refused in words. Copy it to the pool, anywhere a program may be; the name decides nothing |
| Run | `run --mem 8M /bin/out.cwasm ARGS`: 8M is the least that has run anything (part 3); a larger component needs more |
| Trust | The file runs as native code does, with the rights of the run. Run only what the tool made from a `.wasm` you trust; a forged `.cwasm` is part 3's worst case |
| Building here | The matrix builds the same tool with `scripts/wasm-build.sh` on GitHub's runners; nothing is built on a person's Mac by the repository's scripts |


## Part 5: core modules with WASI 0.1 (stage W2, built 2026-12-31)

`run /bin/tool.cwasm ARGS` also takes a compiled **core module** that imports `wasi_snapshot_preview1`, told from a component by the
header of the compiled file (Wasmtime's own ELF flags: module or component) and, for a file not compiled yet, by `is_component` on the first
eight bytes. It is run with **the same rights as a 0.3 component: what the run was given** and nothing more. Nothing in the kernel, the
ABI or any limit changed.

**What is shared with the 0.3 host.** The configuration (`config()`), the compile tool, `translate`, the fibers with a page below each
(a module runs by `instantiate_async` and `call_async`, so its start function and every host function run on a guarded stack), the
console, the folders, and all that a path may be: `path.rs`, `volume.rs` (the service, `Errno`, the limits) and `tree.rs` (the
descriptors and what is done with them: open, stat, make, remove, rename). The 0.3 host and the 0.1 host are thin layers over `tree.rs`.
What is new is `wasi1.rs` (what each call does, over the guest's memory as bytes: no Wasmtime, tested on the host with a hostile guest,
`start/tests/wasm_wasi1.rs`) and `wasi1_link.rs` (the functions defined for an instance, and the check before it starts).

**Before it starts.** Every import of the module is checked: each must be a function of `wasi_snapshot_preview1` that this host knows. What
is not is named, all of it at once, in one line (`the module asked for `env::x`, which it is not given`); the module exports `memory` and
`_start` or it is refused in words. The start function runs after that check.

**The 46 functions.**

| Given | Calls |
|---|---|
| Console, arguments | `fd_write`, `fd_read` on 0, 1 and 2; `args_get`, `args_sizes_get`, `environ_get`, `environ_sizes_get` (empty); `proc_exit` (a code above 255 is 255) |
| Folders | `fd_prestat_get`, `fd_prestat_dir_name` (the folders of `--read` and `--write`, from fd 3, in order), `path_open`, `fd_close`, `fd_read`, `fd_pread`, `fd_write`, `fd_pwrite`, `fd_seek`, `fd_tell`, `fd_readdir`, `fd_filestat_get`, `path_filestat_get`, `fd_filestat_set_size`, `fd_allocate` (growth only), `fd_sync`, `fd_datasync`, `fd_advise` (accepted, no effect), `fd_renumber`, `fd_fdstat_get`, `fd_fdstat_set_flags` (`append` only), `fd_fdstat_set_rights` (narrows only), `path_create_directory`, `path_remove_directory`, `path_unlink_file`, `path_rename` |
| Time, waiting, numbers | `random_get` (the real generator, see below); `clock_time_get` and `clock_res_get` of the monotonic clock; `poll_oneoff` (clock subscriptions wait on the runner's own pause, which the interrupt key ends; a descriptor is ready at once, and standard input is taken as ready: its read then waits; a *length* of time on the realtime clock is counted by the monotonic clock, since it is no time of day, and wasi-libc's `sleep` and `nanosleep` ask that way; only an *absolute* time on it is `notsup`); `sched_yield` |
| The official test suite | The prebuilt `wasm32-wasip1` tests of the assemblyscript and C directories of `WebAssembly/wasi-testsuite` at a pinned commit (`scripts/wasi-testsuite.py`: every file checked by its SHA-256, fetched on the runner, no token), compiled like any module and run one after the other by the boot `x86-full-wasm-testsuite` (daily only) as each test's JSON says: arguments, folders (`--write`), exit status, standard output. What fails is named with its reason in `TESTSUITE_EXPECTED_FAILURES`; the list only shrinks: a failing test that is not on it is red, and so is a passing test that is. The 46 Rust tests of `tests/rust/testsuite/wasm32-wasip1` (files and folders) are the boot `x86-full-wasm-testsuite-rust`, with its list `TESTSUITE_RUST_EXPECTED_FAILURES`; a test that says it skips itself is its own kind (`skipped`), never a pass. Four tests are not started, because the shell cannot type a double quote in an argument and gives no environment variables; until it can, nothing in the suite covers several variables. |
| Refused with an errno | `clock_*` of the time of day (`notsup`, and **one line to the person at the first ask**: "this program asked for the time of day, which no program is given yet"), of the CPU clocks (`notsup`); `fd_filestat_set_times`, `path_filestat_set_times`, `path_link`, `path_symlink`, `path_readlink`, `proc_raise` (`notsup`); `sock_accept`, `sock_recv`, `sock_send`, `sock_shutdown` (`notsock` for a descriptor that is there, `badf` for one that is not: there is no network for WebAssembly) |
| Descriptor flags | `append` is given. `NONBLOCK` on a file or a folder is accepted and changes nothing (POSIX; our files never answer `again`; wasi-libc's `opendir` asks for it) and is reported back as set. `DSYNC`, `RSYNC` and `SYNC` are `notsup`: a promise about what is on the disk must not be swallowed |

**What holds.** Every pointer, length and iovec is checked before use (`fault`, or `inval` for more than 1,024 iovecs), never a fault of the
runner. A path goes down from its folder: `..` and a leading `/` are `notcapable`, `.nacre` is not there. A program that opens `dir/../file` (which stays inside the folder) sees `notcapable` in 0.1 and `not-permitted` in 0.3, the same as for `../file`: the rule is on the text, not on where it leads, so a tool that builds paths with `..` fails here and is reported, not worked around (owner's decision to make; the official test `interesting_paths` is on the list for it). A folder given for reading is
read-only for every descriptor below it. **Rights only narrow**: a descriptor has what its folder and its open allow, `fd_fdstat_set_rights`
can take bits away and never add, a renumbered descriptor keeps the rights it had and is counted once; what a module asks for in `path_open`
widens nothing (the folder decides; asking to write in a folder given for reading is `rofs`, as in 0.3, and truncating needs the folder's own right to set the size, `path_filestat_set_size`: given only to a folder handed over for writing, never to one for `--read`; a program that gives it up does not have it again, not even by opening the folder again (`.` or a name: what is opened has it only if the folder it was opened through does), and the limit stays in what Nacre handed over, so the runner's rights only take away; the right a file inherits to set its size is another, and giving it up does not stop a truncation). The times in a `filestat` are 0: *not known*. The listing has no `.` and `..` in 0.3 and in Nacre's own listings; a WASI 0.1 listing begins with `.` (the folder) and `..` (which says nothing of what is outside the folder handed over: at its top it is the folder itself), as the official tests want, and each name has the number `filestat` gives it; `..` always has the folder's own number, at the top and below. Giving the numbers costs a lookup, a stat and a release of the service for each name listed, again for one that was cut and is read again (a `filestat` gives one for a name below a folder: one file reached by two paths has two). A module's memories and
tables are limited (`wasi1_link.rs`: 128 MiB of linear memory in all, 8 memories, 8 tables, a million elements each), so that too much is a
`memory.grow` of -1 or a refusal to start, not the runner running out.

**`random_get` is the real generator (the owner's decision of 2027-01-01).** Every program on Nacre is given real random numbers, without a
question each time. They come from Nacre's generator (`ENTROPY_READ`, read only) and from nothing else: if there is no generator, or it is not
seeded, or a draw fails, the call is the error `io` with the buffer zeroed and one line to the person ("this program asked for random numbers,
and Nacre has no generator ready to give them"), never numbers that could be guessed. A request is served whole or not at all, and the guest's
pointer and length are checked before a byte is drawn. So Rust's `HashMap` and the tools that insist on random numbers run. The answer is in
one place (`RANDOM_GIVEN` in `wasi1.rs`, and `generator` in the runner's `command.rs`).

**Tests.** `start/tests/wasm_wasi1.rs` (a hostile guest over a service in memory), `start/tests/wasm_file.rs` (headers), and the boot
`x86-full-wasm-wasi1` (a module of `wasm-guests/wasi1` built for `wasm32-wasip1`, and one that asks for what it is not given).
