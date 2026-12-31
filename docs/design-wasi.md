# WASI 0.3 on Nacre, and what is shared with watoots

Status: **W0, the trial, is done (`docs/wasi-w0-results.md`); on 2026-12-31 the owner approved Wasmtime in Nacre's main
version and stage W1 with WASI 0.3 first. `docs/design-wasm-programs.md` is the design that follows and says where it
changes this one; where the two differ, that one stands.** Below, as it was written before W0 (2026-12-31). The owner asked for WASI 0.3
and for a look at the sister project watoots. Read for this note: Nacre at 9fbfc8cb, watoots at 0.7.1 (855a432), the
sources of Wasmtime 48.0.6 and `wasmtime-wasi` 48.0.6, and the pages in section 13. No code was compiled or run. What
was not checked is marked, and listed in section 12.

## 1. Summary

**What it gives.** `run --policy agent.toml agent.cwasm` starts a WebAssembly component that has exactly the folders,
the clock, the random numbers and the web addresses the policy names. It is meant for code nobody has read: a plugin, or
a script an agent has just written. The parts Nacre adds to an ordinary WebAssembly sandbox are a hardware domain
around the runtime, a second program that holds the network, and a file system that can take back what was changed.

**How.** Three pieces, all programs or libraries, none in the kernel:

| Piece | What it is |
|---|---|
| **The runner** | A program: Wasmtime without `std`, its interpreter Pulley, and our own host side of WASI 0.3 over Nacre's capabilities. One domain for each component |
| **The gate** | A program that holds the only network grant and answers web requests, name by name, from a list |
| **The policy** | The permission file of watoots, read by the shell, which turns each line into a capability |

**The boundary is the domain, not the runtime** (`ARCHITECTURE.md` section 13). The runner holds no more than the
component may have. A fault in Wasmtime, or a damaged compiled file, gives an attacker the runner's capabilities, which
the policy already granted, and nothing else.

**No change of the kernel or its ABI** as far as this reading shows.

**The main limits.** A component is compiled outside Nacre (section 4). Code written on the spot therefore has to be a
script, run by an interpreter that was compiled before. CPython does not officially support WASI 0.3 yet (section 9).
Pulley is about ten times slower than compiled code, by its own documentation.

**Recommendation (done).** After ABI 6.0 with its limits: stage W0 only, a trial that answers whether the engine builds, how
large it is and how fast. W0 answered yes, 2.68 MiB, and 11 to 21 times slower than native on a real processor.

## 2. Who is not trusted

| Party | Assumed |
|---|---|
| The component | Hostile. It calls everything it is given, with any values, as fast as it can |
| The compiled file | Hostile. Wasmtime's loader for compiled files trusts their contents, so a crafted one can take over the runner |
| The runner | Correct until taken over. After that it is the attacker, with the runner's capabilities |
| The gate, the shell, the file and network services | Trusted for what they hold, as today |
| Servers the policy names | Not trusted. Their answers are parsed in the gate and in the runner |

**What no design here prevents:** a component can send whatever it may read to any server it may reach. A policy that
grants a private folder and an outside address together allows that folder to leave. The shell says so when it shows
such a policy.

## 3. The engine

| Choice | For | Against | Verdict |
|---|---|---|---|
| **Wasmtime with Pulley** | Components and their async form, which 0.3 is built on; builds without `std`; needs no executable memory | Large; interpreted | **Recommended** |
| Wasmtime, compiled ahead to machine code | Much faster | The parent must map the code executable, so the shell would load it as it loads an ELF file; one file for each processor type | Later, if W0 shows speed matters |
| Wasmi | Small, without `std` | No components (its own table says planned), so no 0.3 | No |
| An engine of our own | Small | Years, and the component model is the hard part | No |

**What the engine asks of a system.** With `signals_based_traps` off and no `custom-virtual-memory`, the platform file
of 48.0.6 leaves two functions: read and write a thread-local pointer, with two slots when async components are on
(the platform header of 48.0.12 agrees; **unverified:** whether loading a Pulley file needs virtual memory, which would add more). Its
locks panic when two threads meet unless we supply our own, so **the runner uses one thread for the engine**. The
feature `component-model-async` does not switch `std` on. The features `cranelift`, `wave`, `threads` and `cache` do, so
the runner has none of them.

**Version.** 48, the long-term line that watoots already pins (every multiple of 12 is one, with 24 months of support:
<https://docs.wasmtime.dev/stability-release.html>), so both projects follow one set of security fixes. The newest 48
patch on 2026-12-31 is 48.0.12 (security fixes, 2026-12-17; <https://github.com/bytecodealliance/wasmtime/releases>);
the latest line is 52. The text below was read at 48.0.6; use the newest 48 patch. **Support tier of async: unverified.**
`docs/stability-tiers.md` at v48.0.12 does not mention async or WASIp3 (only the component model, tier 1), so the claim
that they stand in the top tier is not confirmed for 48.
`no_std` is tier 2 as a feature, the bare x86-64 target tier 3.

**Not used: `wasmtime-wasi`.** Its 0.3 module needs tokio, and says of itself that it is experimental and that fixes
limited to it get no patch releases. watoots stays on 0.2 for that sentence. It does not concern us, because the host
side is ours to write. It also means that nobody else patches ours.

**Outside code.** Until now only TLS may use some (`docs/design-tls.md`). The engine would be the second exception and
a larger one. It would be vendored, pruned and checked by the same rules. **This is the owner's decision.**

## 4. From source to a running component

```
source --> component (.wasm) --> compiled for Pulley (.cwasm) --> copied to a volume --> run
           cargo, wasi-sdk        on a build machine                                     Nacre
```

Wasmtime's compiler needs `std`, so Nacre cannot compile a `.wasm` file itself. A small host tool does it with fixed
settings, and writes the component's SHA-256 and the engine's version beside the result. The runner refuses a file made
for another engine version, which means recompiling after an engine update.

**For an agent this decides the shape.** It cannot write Rust on Nacre and run it. It can write a script and hand it to
an interpreter that was compiled once. That interpreter gets the script as a file or as input and nothing more.

## 5. WASI 0.3 on Nacre

The names are those of the 0.3.0 interfaces in `wasmtime-wasi` 48.0.6. `wasi:http` is not among them; its current
version upstream is 0.3.3. An interface that the policy does not grant is not linked at all.

| Interface | On Nacre | State |
|---|---|---|
| `cli/environment`, `exit`, `run` | Start block and status page | There. The environment holds only what the policy lists |
| `cli/stdin`, `stdout`, `stderr` | Console handle | There. Each is a stream of bytes |
| `cli/terminal-*` | Console | Answers "no terminal" at first |
| `clocks/monotonic-clock` | `clock()` and a deadline | There, needs no capability |
| `clocks/system-clock` | Wall-clock capability | There. Not linked if the policy says `monotonic` |
| `clocks/timezone` | None | Answers "none" |
| `random/random` | Entropy capability | There. Refuses while the generator is not seeded |
| `random/insecure*` | The same capability | Never weaker than asked for |
| `filesystem/preopens` | One handle for each folder of the policy, made by `DERIVE` | Reading is on master; writing waits for #196 |
| `filesystem/types` | File service | See below |
| `sockets/*` | Network grant | Not in the first stages. Linked and refusing, if the policy says `linked` |
| `http/client` | The gate | New, section 6 |

**Files, call by call.**

| WASI | File service |
|---|---|
| `open-at`, `stat`, `stat-at`, `read-directory` | `LOOKUP`, `CREATE`, `STAT`, `LIST_STAT`, with the path resolved name by name inside the handle |
| `read-via-stream`, `write-via-stream`, `append-via-stream` | `READ`, `WRITE`, `APPEND`, 64 KiB at most each |
| `set-size`, `unlink-file-at`, `create-directory-at`, `remove-directory-at` | `TRUNCATE`, `REMOVE`, `CREATE` |
| `rename-at` over an existing file | Remove and rename in one transaction, as the C library does |
| `sync`, `sync-data` | `SYNC`. A lost generation is an error, never a success |
| `link-at`, `symlink-at`, `readlink-at`, `set-times*` | `unsupported` |
| Times in `stat` | "none", until the service gives times instead of commit numbers |
| `is-same-object`, `metadata-hash` | From the volume and the file's number, hashed with a key of the run so that numbers do not leave |

A name with `..` or a leading `/` that leaves the folder is refused in the runner. A runner that has been taken over
gains nothing by skipping that, since the service resolves names only under the handle it was given.

**Async.** In 0.3 a component can have several calls under way. The runner keeps a table of operations, posts them to
the file session, the gate and a deadline, and sleeps on one notification. No thread for each call. The table has a
fixed size; a component that asks for more waits. A stream that nobody reads holds one buffer and stops there. The file
service itself works on one request after another, so overlapping calls on files gain order, not speed.

## 6. The gate

**Why a program of its own.** A network grant names an address prefix and ports (`net/src/grant.rs`), not a host name,
and many hosts share an address. A rule about `api.example.org` can only be kept by whoever sees the request. If the
runner kept it, a runner that has been taken over would not. So the runner has no network grant, only an endpoint to
the gate.

```
component -- wasi:http/client --> runner -- request --> gate -- TLS --> server
             no capability                  endpoint    grant, list, secret, record
```

- **The list** is host, port and methods. `https` only. The gate looks the name up itself, checks the certificate for
  that name, and refuses private and local addresses unless the list names them as addresses.
- **Redirects** are returned, not followed. The component may ask again, and the list is checked again.
- **Secrets.** The gate can add a header, such as an API key, for one host of the list. The component never holds it. A
  server that repeats the header in its answer would still give it away, so the gate looks for the secret in what comes
  back and ends the answer. That catches a plain copy, not a changed one.
- **The record.** Time, method, host, path, sizes and result, refusals included. Not bodies or headers. It goes to a
  file the runner has no handle for, with a limit on its size; when it cannot be written, requests are refused.
- **Limits.** Requests under way, bytes each way, time for each request, and a total for the run.

**One program, not two.** `fetch` starts a TLS helper for each connection. The shell's share in ABI 6.0 is planned as
three domains, itself included, so runner, gate and helper would not fit. The gate therefore contains the TLS client,
and one gate serves one run. A fault in certificate parsing then reaches the secret and the list of that run, which is
worse than today's helper. Splitting them again is better once there are more domains (`docs/limits.md`, L4).

**For HTTP** the gate needs HTTP/1.1 with chunked answers and request bodies. `net/src/http.rs` has 1.0 and downloads.

## 7. The policy

The file format is watoots' (`docs/MANIFEST.md` there), so that one file describes a component in both places:

```toml
[permissions]
fs.read  = ["/work/src"]
fs.write = ["/work/out"]
clocks   = "monotonic"
random   = true

[limits]
memory  = "64MiB"
timeout = "60s"

[http]                                  # new, see below
allow = ["GET https://api.example.org", "POST https://api.example.org/v1/run"]

[signature]
required = false
```

**Who grants.** The person who runs it, by naming the policy file. A policy that comes with a program is a request: the
shell shows it and asks. This is the rule of `docs/design-posix.md` 4.3.

**How each key is kept.**

| Key | Kept by |
|---|---|
| `fs.read`, `fs.write` | The file service, through derived handles. Nacre can also grant a single file |
| `clocks`, `random` | The kernel, for the wall clock and the generator |
| `memory` | The run's budget: the kernel. The runner's own use comes on top and is measured in W0 |
| `timeout` | The shell ends the domain. The runner's own check only gives a better message |
| `fuel`, `log_*`, `transfer` | The runner, so a convenience and not a boundary |
| `[http]` | The gate |

**`net` keeps watoots' meaning.** Its decision 12 says that `net` never takes a list, because it cannot be kept at the
level of sockets, and that host names belong to whatever stands behind `wasi:http`. That is the gate. Hence a table of
its own. **A host that does not know `[http]` must refuse the file, not ignore the table.** watoots does: its types
refuse unknown keys (`deny_unknown_fields`).

**Before the start** the shell prints what the component asks for and what it gets, as `watoots inspect` does. What it
asks for is read from the compiled file. A false list there gains nothing, since the capabilities come from the policy.

## 8. What is shared with watoots

| Part | In watoots today | For Nacre | Work |
|---|---|---|---|
| Policy: types, reading, checks | `crates/host/src/manifest.rs`, 787 lines; `serde`, `toml`, paths and durations of `std` | The same types, in the shell | A crate without `std`. Whether `toml` serves there was not checked |
| Import check | `imports.rs`, 920 lines; collections and strings only | The same table of interface to permission. It knows the 0.3 names already, tested in `wasip3_shape.rs` | Small, once the policy types are apart |
| Recording: events and text form | `crates/trace`, 1,485 lines; depends on the host crate for its values | The writer | The format apart from the host crate; a form for streams, below |
| Replay | `replay.rs`, on Wasmtime with `std` | Not on Nacre | See below |
| Signatures | `signature.rs`, P-256 | Later | Our TLS code has P-256 already |
| Audit words | `audit.rs` | The gate's record uses the same names for decisions | Words only |
| Running a component | `host.rs`, `plugin.rs`; `std`, files, `wasmtime-wasi` 0.2 | Not usable | None |

**Recording has three gaps.** The format knows calls and their results; streams and asynchronous imports are out of its
scope, by its own words. In 0.3 a call may hand over a stream that goes on after it returned, and several calls overlap.
It has no form for resource handles, which an open file is. And replay sets up WASI itself, version 0.2, so **a recording made on
Nacre does not replay in watoots until watoots serves 0.3**, or until the recording also holds every WASI answer. The
second would make replay independent of the system, and recordings large and full of private file contents, and it needs the forms that are missing.

**A recording is not evidence.** The runner writes it, so a runner that has been taken over can write anything. What
happened is told by the gate's record and the file system's history.

**What watoots could take from here:** the gate, as a program or library behind `wasi:http`; the form for streams; and
experience with 0.3. Its own rule to stay on 0.2 names two conditions. The Rust target is tier 2 now. The sentence about
patches still stands on Wasmtime's main branch today. **Nothing in this note asks watoots to move.**

**Where shared code lives.** In watoots, published, and vendored here at a fixed version. It is the smaller tree, it is
the one with other users, and Nacre already vendors.

## 9. What could run

| Program | State |
|---|---|
| Rust, target `wasm32-wasip3` | Tier 2, stable since Rust 1.100 (2026-11-12), so no nightly is needed (<https://doc.rust-lang.org/stable/rustc/platform-support/wasm32-wasip3.html>, <https://component-model.bytecodealliance.org/design/migrating-to-p3.html>). Whether the `wasm-component-ld` that stable bundles suits the newest `wit-bindgen` is unverified. The first guest |
| C and C++ | wasi-sdk 34 has the 0.3 system files, by watoots' notes |
| Python | CPython 3.14 supports WASI 0.1 officially and has skipped 0.2 to go to 0.3. No confirmation was found that 0.3 works. `componentize-py` is reported to support it through generated bindings |
| JavaScript | watoots runs it as a 0.2 component. 0.3 not checked |
| Lua | Runs on Nacre already without WebAssembly |

**Serving 0.2 as well** would open Python and JavaScript now. It is a second host side with another model for waiting,
about as large as the first. Recommended only if W3 comes and Python still is not ready.

**Not possible in any of them:** starting other programs, Git as it is, compilers that start others, and packages with
native parts that were not compiled into the component.

## 10. Taking changes back

The history belongs to the file system and needs nothing from WASI. The shell notes the commit number at the start of a
run and says at the end which files under `fs.write` changed. `restore` brings one back today. "Undo the whole run" is
one command more: the same for each changed file, in transactions. Two limits: history is given up when a pool is full
(the oldest first), and other programs may have changed the same files since.

## 11. Limits and stages

| Limit | Today | Needed |
|---|---|---|
| Memory of a `run` program | 2 MiB by default; `run --mem` already sets it on master (`shell.rs`), out of the shell's 16 MiB | 64 MiB and more for an interpreter does not fit the shell's 16 MiB: the shell's share must grow |
| Size of a program file | 4 MiB (`user/src/bin/shell/storage.rs`) | The runner must fit, or the limit is raised |
| Domains | 16; the shell's share is planned as itself and 2 programs | Runner and gate fill it: **one agent at a time** |
| Threads in a budget by default | 4 | Enough |
| File sessions | 8, whole machine | One for each run |
| Network sessions | 10 | One for each gate |
| IPv6 | None | Not needed at first |

| Stage | What | Decides |
|---|---|---|
| **W0** | The engine alone: a component that adds two numbers and one that waits for a clock, in QEMU. Measured: size of the runner, memory at rest, time to start, speed of three small programs against the same ones compiled | **Whether to go on** |
| W1 | `cli`, `clocks`, `random`, one read-only folder; the policy file and the list before the start | |
| W2 | Writing, all of `filesystem` that section 5 promises; the list of changes at the end | |
| W3 | The gate: list, record, limits; then secrets | |
| W4 | An interpreter as a component, and a script given to it | Whether it serves agents |
| W5 | Recording, with watoots | |

**Tests.** The component is an attacker in the tests: every call with bad handles, paths, lengths and streams that are
never read; a fuzz target for the compiled-file loader is of little use, since that file is not trusted anyway. For the
gate: hosts beside the list, names that point to local addresses, redirects, a server that repeats the secret. The WASI
project has a test suite; how much of it covers 0.3 was not checked. All of it runs on GitHub.

**Order.** Not before ABI 6.0 with limits for each program: without them a component's runner could take every thread or
device space of the machine. The delay while the kernel prints does not matter here.

## 12. Not verified

- That Wasmtime 48 with `component-model-async` compiles for Nacre's program targets, and that its stack switching
  works there. The features suggest it; W0 answers it.
- Whether its build needs a C compiler for these targets, and whether every crate it pulls in does without `std`.
- Its size and memory. No figure is given in this note for that reason.
- How well async components are covered by security support in version 48.
- How much CPU and memory Pulley needs with a real interpreter inside it.
- How many requests one file session can have posted at once, and whether that suits section 5.
- Whether `toml` and the text form for values work without `std`.
- The state of Python, JavaScript and the WASI test suite on 0.3.

## 13. Decisions for the owner

| # | Question | Recommended |
|---|---|---|
| 1 | Build W0 after ABI 6.0 | **Yes, W0 only**, then decide with its numbers |
| 2 | Wasmtime as the second outside code in Nacre's programs | **For the trial, on a branch. For good only after W0** |
| 3 | WASI 0.3 only, or 0.2 too | **0.3 only**, and look again when W3 is done |
| 4 | The policy format of watoots, with a new `[http]` table | **Yes.** It needs a change in watoots, small, and to be asked there |
| 5 | The gate holds secrets | **Yes, in the second part of W3** |
| 6 | Shared crates live in watoots | **Yes, from W1 on** |

**Sources.** WASI releases: <https://wasi.dev/releases/wasi-p3>. Wasmtime's tiers:
<https://github.com/bytecodealliance/wasmtime/blob/main/docs/stability-tiers.md>; Pulley:
<https://docs.wasmtime.dev/examples-pulley.html>. Rust targets:
<https://doc.rust-lang.org/stable/rustc/platform-support.html>. Python: <https://peps.python.org/pep-0816/>. Wasmi:
<https://github.com/wasmi-labs/wasmi>. `wasi:http`:
<https://github.com/WebAssembly/WASI/tree/main/proposals/http>. In watoots: `docs/MANIFEST.md`, `docs/adr/0012`,
`docs/adr/0013`.
