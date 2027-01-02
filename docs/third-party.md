# Outside code in the tree

Status: in force from stage T0 of `docs/design-tls.md` (approved 2026-12-28);
T1 added the `tls/` workspace that builds from it. Nothing in the kernel or in a
program of the repository's workspace uses it yet (T2).

The owner's decision of 2026-12-28: an established outside library may be used
for TLS, and for TLS only, as the first third-party code in Nacre's programs,
with exact versions fixed. The network stack, the kernel and every other program
stay our own. This file is how that code is held and how it is changed.

The owner's decision of 2026-12-29 adds one exception: C code from outside may be
taken in for the POSIX layer and the programs that run on it
(`docs/design-posix.md`, section 9), in a tree of its own beside this one, with
fixed versions and hashes, and **never in a kernel image**. None is in yet; how
that tree is held is written here when it comes.

The owner's decision of 2026-12-31 adds a third: **Wasmtime**, for the WebAssembly runner
(`docs/design-wasm-programs.md`), in a workspace of its own, `wasm/`, in the same `third_party/crates/`, **in programs only,
never in the kernel**, and kept up to date by us (section "Wasmtime" below).

## What is where

| Path | What |
| --- | --- |
| `third_party/crates/` | The crates, one folder each, as cargo's directory source wants them. **Never edited by hand.** |
| `tls/` | A workspace of its own, which the repository's workspace does not see: `nacre-tls` (the client), `nacre-tls-provider` (the cut of `rustls-rustcrypto`), `nacre-nts` (what Network Time Security needs beside TLS; NTS was approved with `docs/design-time.md` on 2026-12-31, and is why an AEAD that TLS does not use, `aes-siv` with `cmac` and `dbl`, is in the tree), `program` (the `tls` program of the images: it calls both, and takes the repository's own `nacre-rt`, `nacre-net`, `nacre-tlswire`, `nacre-ring`, `abi`, `loader` by path), `time` (the `time` program, the shell's helper for network time: `nacre-tls`, `nacre-nts`, and the repository's `nacre-timerule`, `nacre-rt`, `nacre-net` by path; nothing outside it is new; `verify` checks those: no build script, no outside dependency, `publish = false`). Its `Cargo.toml` pins, with `=`, every outside crate (once, in `[workspace.dependencies]`); its `Cargo.lock` names every crate with its checksum; `rust-toolchain.toml` names one exact compiler; `.cargo/config.toml` replaces crates.io by `third_party/crates/` and sets the portable-code cfgs. |
| `tls-host/` | The host tests, the test server and the known-answer runs: a workspace of its own that uses crates.io (a test tool, in no image). `scripts/check-tls.py` proves that every crate it shares with `tls/` has the same version and checksum. |
| `third_party/MANIFEST.txt` | Each crate: its archive's SHA-256, full or stub, files kept of files in the archive, and a hash of the kept files. |
| `third_party/ROOTS_DATE` | Which `webpki-roots` this is, when it was published, and when somebody last looked at it. |
| `THIRD-PARTY-NOTICES` | The licence of each crate, the licence texts, and the copyright notices that stand only in source files. Made by `scripts/third-party.py notices`; CI fails if it is not what the tree gives. |
| `deny.toml` | `cargo deny`: advisories, licences, banned crates, sources. |
| `scripts/third-party.py` | `vendor`, `verify`, `notices`, `build-check`. |
| `scripts/update-roots` | The root certificates (below). |

Nothing else may be in `third_party/`: `verify` refuses a loose file, a link, an
executable bit, a build script in a crate of `tls/`, a dependency of `tls/` that is
not pinned with `=` or not from crates.io, a dev-dependency, and a `[patch]`.

### Full crates and stubs

A **full** crate is the crates.io archive with these left out: `tests/`,
`benches/`, `examples/`, `fuzz/`, `.github/`, `.gitignore`, `.gitattributes`,
`Cargo.lock`, `Cargo.toml.orig`. Everything else, `build.rs` and every licence
file included, is as the archive has it. A crate is full if a build of `tls/` needs it for one of the three bare targets or
for Linux on x86-64 (the host tests), or a build of `wasm/` needs it for one of its two bare targets. `MANIFEST.txt` says which
of the two (`tls`, `wasm`, `tls+wasm`), and `verify` compares that with what `cargo tree` says for each; a crate that `tls` did
not build and `wasm` does (`serde`, `libc`, `cc`, ...) is therefore not a tripwire lost: it shows in the line as `wasm` only.

A **stub** is a crate that cargo has to *find* in order to resolve the lock file
offline but that no such build compiles (an optional dependency that is off; a
Windows crate; for `tls`, `libc`, which only Apple's targets use, but which `wasm/` compiles). It has its own
`Cargo.toml`, its licence files, and one added `src/lib.rs` that is a
`compile_error!`, and, if its `Cargo.toml` names a build script (`libc`, `ring`,
`serde`, `serde_core` do), a `build.rs` that is the same `compile_error!`: a build that
reaches a stub fails at once and says so (without the `build.rs` cargo would say only that a
file is missing), and cannot use something that looks like the crate. `verify` lists the stubs.

## Proving the tree is what crates.io has

    python3 -I scripts/third-party.py verify

For every folder in `third_party/crates/` it downloads the `.crate` from
`static.crates.io`, checks that its SHA-256 is the one in
the lock file of `tls/` or of `wasm/`, and compares file by file: each file there is
byte-for-byte the archive's, nothing is there that the archive lacks, and each
file the archive has and the tree lacks is one the rules above allow (it prints
how many, by kind; `--list-pruned` prints every file). It checks the
`.cargo-checksum.json` of each crate and `MANIFEST.txt` (hashes and counts), that
the set of full crates is exactly what `cargo tree --workspace` gives for `tls/` and `wasm/` together, and for each as `MANIFEST.txt` says,
that cargo can resolve both from the tree alone, that the crates with a build script, the proc-macros and the files that are code
are those of the lists in the script (below), the layout of `third_party/`
(above), and that every copyright holder a vendored source names is in
`THIRD-PARTY-NOTICES`. CI runs it on every change.

## Where the crates are used from, and the compiler

**The repository's workspace does not use `third_party/`.** Its `Cargo.lock`
already holds crates.io crates (the host tests' `proptest` and `loom`, the fuzz
targets, ...), and cargo replaces a whole source, not single crates: replacing
crates.io for the root workspace would stop every host test from building. Naming
the replacement with `--config third_party/config.toml` from the root does not work
either (tried: the relative path does not resolve for the root workspace).

**Decision (2026-12-28): the `tls` program and its two libraries are a workspace of
their own, with their own lock file, and every crate comes from the tree.** It is at `tls/`
(made in T1; in T0 a stand-in, `third_party/closure/`, played the part, and is gone):

- `tls/Cargo.toml` (`[workspace]`, members `nacre-tls`, `nacre-tls-provider`, `nacre-nts`, `program`),
  `tls/Cargo.lock`, `tls/.cargo/config.toml` (source replacement pointing at
  `../third_party/crates`, the portable-code cfgs, the position independent flags),
  `tls/rust-toolchain.toml` (the exact compiler).
- cargo reads `.cargo/config.toml` from the current directory **and every folder above it**, and
  merges them; so the repository root's config is read too. `tls/.cargo/config.toml` says
  everything it needs itself, and the target tables replace the root's `[build]` flags.
- `ring` is banned from the crates.io side by `deny.toml`; with the lock files
  apart, our own `ring` crate (the kernel's ring buffer) and crates.io's never meet.
- `kernel/build.rs` (T2) builds it as it builds `user/` (it already runs a second cargo for
  that): `cargo build --release --locked --target <target>` (no `--manifest-path`: the manifest is
  the one in the current directory) with **its current directory set to `tls/`**, so that cargo
  reads `tls/.cargo/config.toml` and rustup reads `tls/rust-toolchain.toml`. The environment is
  `clean_env()` of `scripts/third-party.py`: `RUSTUP_TOOLCHAIN` **removed** (the outer
  cargo's value would override the file), `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`,
  `CARGO_BUILD_TARGET`, `CARGO_BUILD_RUSTFLAGS`, `RUSTC`, `RUSTC_WRAPPER` removed. **The cargo it
  runs is the pinned one, not `env!("CARGO")`**: `env!("CARGO")` is the outer toolchain's cargo
  (a path inside that toolchain), and with it the file would not pick the compiler; the command is
  `cargo` found through rustup's proxy, which reads the file. And before it builds, `build.rs`
  runs `rustc -V` in the same folder and environment and refuses to go on unless it is the version
  `tls/rust-toolchain.toml` names (`check_compiler` does this in `build-check`). A target folder
  of its own under `OUT_DIR`. A flag that has to come from the environment is passed together
  with the cfgs of the config, because a rustflags environment variable replaces the config's,
  cfgs included; and since a build that loses the cfgs must not succeed, `nacre-tls`,
  `nacre-tls-provider` and `program` carry a `compile_error!` for a bare target without all six (below).
- The repository's two compilers (the stable of `rust-toolchain.toml` for the kernel and
  programs, the pinned one for `tls/`) are both needed for a full build; the second
  is installed by rustup the first time.

### The compiler

`tls/rust-toolchain.toml` names one exact version, not `stable`: cryptographic code must not change compiler
unnoticed. A new release can change what is generated for constant-time code, and
rustc 1.97.1 itself crashes on the vector backends of some crates (below).

It is raised by hand, in a change of its own to that one file, with: the release
notes read for changes to code generation, `scripts/third-party.py build-check` (no
vector code, links), and from T1 the known-answer tests, the size of the `tls` image
before and after, and the boots, as for a crate update (checklist below). Nothing
raises it as a side effect of `rustup update` or of the repository's `stable`.

### The portable code

Several crates have a vector backend chosen by `cfg`: AVX2 or SSE2 for x86-64,
NEON and the crypto extensions for aarch64. They use `#[target_feature(enable = "avx2")]`
functions, which on a soft-float bare target make rustc 1.97.1 crash (SIGTRAP in LLVM)
when LTO is off; under LTO the vector code is merely dead. (Of the six crates, the crash
was seen with two of them; the others are forced all the same, because a bare target must not
have the code, crash or not.) The portable code is constant time without any CPU feature,
and `cpufeatures` finds none on a bare target. So the config forces it by `cfg`, not by luck:

    poly1305_backend, aes_backend, polyval_backend, chacha20_backend, sha2_backend = "soft"
    curve25519_dalek_backend = "serial"

The names are those in each crate's source: `build-check` compares each table of the config,
as a whole list, with the one it expects, and looks for each name and each value in the source
of the crate it is for, so that a misspelling does nothing quietly. A `RUSTFLAGS` in the
environment replaces the config's flags, cfgs included; a lost cfg is noticed by nothing in the
crypto crates for `aes`, `polyval`, `chacha20` and `sha2` (they pick the portable code on
their own when the CPU feature is not there, but the day they do not, nothing says so). So
**our own crates** (`nacre-tls-provider`, `nacre-tls`, `program`) have
`#[cfg(all(target_os = "none", not(all(poly1305_backend = "soft", ...))))] compile_error!`: a bare-target
build that lost any of the six does not compile, and `build-check` builds once with a `RUSTFLAGS`
that replaces the config's to prove the build is refused.

`scripts/third-party.py build-check` builds `program` for the three bare targets with the
repository's release profile, without LTO, and in debug, and then reads the machine code with
`objdump`, by the machine type in the ELF header: x86-64, no `xmm`, `ymm` or `zmm` register, no
`cpuid`, no `xgetbv`; AArch64 `softfloat`, no `v`, `q`, `d`, `s`, `h` or `b` register at all;
AArch64 with floating point, no `aes*`, `pmull*`, `sha*` or `sm*` instruction. It looks in the
symbols of each program for each of `EXPECTED_SYMBOLS` (RSA-PSS and PKCS#1, P-256 ECDH, ECDSA,
X25519, AES-GCM, ChaCha20-Poly1305, HMAC, HKDF, rustls, webpki, our driver) and in its bytes for
the names of some real roots, so that a primitive that is not linked fails the check; a count
of symbols would not. `program` calls every known-answer test of the provider and a whole fetch
with the real roots against a transport with nothing at the other end. Without the cfgs and
without LTO a build crashes, which is the test that they are what makes the difference. The
known-answer tests also run inside a boot (T2), on the same LTO build.

## Changing it: the checklist

Every change to `third_party/` or to the `Cargo.toml` of `tls/` goes through all
of these, in the pull request's description, each with its answer.

1. **Advisories.** `cargo deny --manifest-path tls/Cargo.toml check`
   with a fresh database (CI runs it on a change to `third_party/`, and daily). A new
   advisory on a crate in the tree is a reason to update that crate; an entry in
   `deny.toml`'s `ignore` needs the advisory, the reason, and the stage by which it goes.
2. **What changed.** `git diff --stat third_party/crates` and a read of the
   changes to crates that run (not `syn`, `quote`, ...).
3. **New crates; `build.rs`; `unsafe`; assembly.** Which crates are new, which
   have a `build.rs` or a procedural macro, and the places a crate says `unsafe`
   or `asm!` that it did not before. A crate that needs a C compiler is refused.
4. **Licences.** `deny.toml` allows Apache-2.0, MIT, ISC, BSD-3-Clause, Zlib,
   Unicode-3.0 and CDLA-Permissive-2.0. Another one is for the owner.
   `scripts/third-party.py notices` and the result committed; a new copyright notice
   in a source file shows up in it.
5. **Size.** The `tls` image before and after (from T1; until then, none).
6. **Tests.** The host tests, the vectors, the fuzz targets and the boots that
   `docs/design-tls.md` section 10 lists for the stage (from T1), and `build-check`.
7. **Roots.** If `webpki-roots` changed: the anchors that came and went, by name,
   and `third_party/ROOTS_DATE` (below).

How to update one crate: change its pin in `tls/Cargo.toml` if it
is a direct dependency; `cargo update --precise VERSION -p CRATE` in a copy of
`tls/` outside the repository (`scripts/update-roots` does this for `webpki-roots`),
never `cargo generate-lockfile`, which moves every crate to the newest version, and
never in `tls/` itself, whose config only knows the tree; then
`python3 -I scripts/third-party.py vendor`, `notices`, `verify`, `build-check`; then
the checklist. The vendored tree goes in a commit of its own, without other
changes, so that it can be checked by machine; our own edits to a vendored crate
(there are none) would be a separate commit, marked as such in its message and in a
`NACRE-EDIT` comment at each place, and `verify` would then need to know them.

## The roots

`webpki-roots` is the one part that goes stale with no bug: a CA that browsers
stop trusting stays in a pinned copy. `scripts/update-roots VERSION` fetches that
version, checks the archive against the crates.io index, pins it, vendors it and
writes `third_party/ROOTS_DATE`. It commits nothing. The daily workflow fails when
`checked` in `ROOTS_DATE` is more than 90 days old, and says (a notice, not a
failure) when a newer `webpki-roots` is published: somebody then runs
`scripts/update-roots` with the newest version (or the same one, if there is
none), reads which anchors changed, and commits.

## What CI does with it

- Every change to outside code, `tls/` or their scripts, and once a day on master
  (`ci.yml`, job `third-party`, in parts at once: a bare target of `build-check` each, and `wasm/`; the files are in `scripts/ci-changed.py`): the self-test and `verify`;
  `THIRD-PARTY-NOTICES` current; `cargo deny check bans licenses sources`; **the
  advisories too when the change touches `third_party/`, `deny.toml` or the script**;
  `build-check` (the program links for the three bare targets, three ways each,
  from the tree alone, with no download and no vector code); no workspace package
  under `third_party/`.
- Every day (`daily.yml`, job `third-party`): `cargo deny check advisories` against
  the newest database, the age of the roots, and whether a newer one exists. These
  are not part of a pull request's checks, because an advisory on the day a branch is
  merged is not that branch's fault.
- Both jobs run their steps with `shell: bash`, which is `bash -eo pipefail`: GitHub's
  default, `bash -e`, passes a step whose failing command is on the left of a pipe.
  No step pipes a build or a check into anything; the scripts' own subprocesses have
  their exit status checked.
- `cargo-deny` is a downloaded program of a fixed version with its SHA-256 in the
  workflow; both change together, by hand.

## How the existing checks treat `third_party/`

Our own code is held to the rules it was before; the outside code is held to the
checks above instead, and is not counted in ours.

- `scripts/unsafe-lines.py` reads only `kernel/src` and `core/src`; the share of
  unsafe lines does not count outside code. (The `tls` program and the provider that
  will use the crates are our code and are under the clippy rule below.)
- `cargo clippy` with `undocumented_unsafe_blocks` and the lists in
  `scripts/ci-parts.py` name workspace packages; the crates in `third_party/` are
  not members, so they are not linted. Cargo builds a crate from a replaced source
  with `--cap-lints allow`, so nothing in them is a warning of ours.
  `tls/program/src/main.rs` is ours (the `tls` program) and its `unsafe` has a
  safety comment, but `tls/` is not a package of the repository's workspace and its clippy
  is run by its own CI step (`cd tls && cargo clippy`).
- There is no `cargo fmt` check in CI; nothing formats `third_party/`.
- `scripts/check-addresses.py` reads `user/src` only.
- `.gitattributes` is untouched; the files are stored exactly as the archive has them.

## `std`'s own crates

A program built with Rust's `std` for Nacre (`docs/plan-rust-std.md`, `rust-std/`) has outside code that is **not in the
tree**: the library itself, from the `rust-src` component of one stable release, and the crates cargo takes from crates.io to
build it. Nothing of either is stored here; a program that has them is built by a test, and is in no kernel image and on no
stick.

- **The compiler and the library.** `rust-std/rust-toolchain.toml` names the release exactly. The compiler and cargo are
  held by that version and by rustup, with **no hash of ours**. The library is held by ours: `rust-std/library.sha256` is one
  digest over every file of the `rust-src` library (`scripts/rust-std.py digest`), taken of the copy that is compiled, before
  it is edited; the script refuses to build from any other. The edits to it are in the script, each found exactly once or
  nothing is built. To raise the release: change the pin, read the changes to the places edited, write the new digest.
- **The crates.** `rust-std/crates.txt` lists what the library's build takes from crates.io, by name, version and licence:
  `cfg-if`, `hashbrown`, `libc`, `rustc-demangle`, `rustc-literal-escaper`, all MIT or Apache-2.0. Their versions and
  SHA-256 are in the library's `Cargo.lock`, which the digest covers, and cargo builds with `--locked`. A program (a
  folder directly in `rust-std/` with a `Cargo.toml`) lists those of its own in `crates.txt` beside it, held by its own
  `Cargo.lock`; one of `std`'s that the program uses itself is in both lists. A program that is std's own tests (it has
  `[[test]]` targets, built with libtest) also lists in `std-crates.txt` what `test` takes beyond `crates.txt` (`getopts`), and
  a pull request's `verify` leaves such programs out: `verify --tests`, in the daily, builds them. `compiler_builtins`, `std_detect` and the
  rest of the library are part of `rust-src`, under the digest.
- **Before anything is compiled**, so before any build script or macro of an outside crate runs on the machine that
  builds, `scripts/rust-std.py` refuses:
  - a lock file that is missing, cannot be read, or has a source other than crates.io;
  - what cargo says it would compile (`--unit-graph`) where the crates from crates.io, by name and version, are not the
    two lists, `std`'s own and the program's, no more and no fewer;
  - in it, a folder that is not the program, the prepared library or one named in `PATH_CRATES`, and any other source;
  - in `rust-std/`: `.cargo`, `rust-toolchain`, and in a program's folder also `rust-toolchain.toml` and `deny.toml`,
    which would change how cargo, rustup or cargo-deny behave; links; a program inside another, or one whose manifest has
    `package.workspace`;
  - a cargo configuration above `rust-std/` (the repository's `.cargo/config.toml`, the folders above it, `CARGO_HOME`)
    that may change what is built or how, by the rule for `tls/` and `wasm/` (`harmless_config`); the repository's own may
    set its AArch64 `rustflags`. `RUSTC_WRAPPER` is set empty.

  After the build the licence each compiled crate states is held to the lists too. A licence text is therefore read only
  once its crate's build script has run.
- **Checked** on a change to `rust-std/`, `.cargo/`, the script, `third-party.py`, `deny.toml` or a file of the repository
  that goes into `std`, before it is merged (`ci.yml`, job `std-crates`), and once a day (`daily.yml`, job
  `third-party`). First `scripts/rust-std.py deny`, which builds nothing: `cargo deny` by `rust-std/deny.toml`, which names
  no targets, so no crate is left out for the system it is for; the advisories of the library's whole lock, and for every
  program its advisories, licences, bans and sources. Those rules are `deny.toml`'s but for the targets, which the
  self-test holds. Then, only if that passed, `scripts/rust-std.py verify` builds every program and downloads each outside
  crate's archive from crates.io, compares its SHA-256 with the lock's, and its files with the folder compiled from: a
  changed, missing or added file fails the step.
- `scripts/rust-std.py notices DIR OUT` makes the notices of such a program: every licence file of the crates in its build, and for a crate with none one borrowed only from a crate of the same git commit, the same repository and the same stated licence (each loan is printed, and a crate that would need one from elsewhere is an error); `scripts/stick-programs.py` ships them with the programs.
- **Not done:** nothing here is checked by a person's reading of the text itself; the notices say what the crates' files say.

### `translate`'s crates

`rust-std/translate` is Wasmtime's compiler as a program on Nacre (`docs/plan-rust-std.md`, S1). Its crates are listed in
`rust-std/translate/crates.txt` (106, under the rules above: from crates.io, not in the tree, in no kernel image and on no
stick). Each version is the one in `wasm-tools/Cargo.lock` (but `talc`'s, below), so that the compiler on Linux and the one on Nacre are built from
the same source; `scripts/rust-std.py self-test` holds that. It also builds by path the repository's own `abi` (the system
call numbers). No crate compiles C: the build runs with `CC` and `CXX` set to `/bin/false`.

Those also in `third_party/` are there at the same version. These 25 are not:

| Crate | Version | Licence | Why it is there |
| --- | --- | --- | --- |
| `allocator-api2` | 0.2.22 | MIT OR Apache-2.0 | `bumpalo` and `regalloc2`: allocation |
| `arbitrary` | 1.5.0 | MIT OR Apache-2.0 | `cranelift-control` |
| `cranelift-assembler-x64` | 0.135.12 | Apache-2.0 WITH LLVM-exception | the compiler's own assembler |
| `cranelift-assembler-x64-meta` | 0.135.12 | Apache-2.0 WITH LLVM-exception | generates the assembler, at build time |
| `cranelift-codegen` | 0.135.12 | Apache-2.0 WITH LLVM-exception | the compiler |
| `cranelift-codegen-meta` | 0.135.12 | Apache-2.0 WITH LLVM-exception | generates the compiler's tables, at build time |
| `cranelift-codegen-shared` | 0.135.12 | Apache-2.0 WITH LLVM-exception | shared by the compiler and its generator |
| `cranelift-control` | 0.135.12 | Apache-2.0 WITH LLVM-exception | the compiler |
| `cranelift-frontend` | 0.135.12 | Apache-2.0 WITH LLVM-exception | builds the compiler's input |
| `cranelift-isle` | 0.135.12 | Apache-2.0 WITH LLVM-exception | the compiler's rule language, at build time |
| `cranelift-native` | 0.135.12 | Apache-2.0 WITH LLVM-exception | a dependency of Wasmtime's use of the compiler; the target is named, not detected |
| `cranelift-srcgen` | 0.135.12 | Apache-2.0 WITH LLVM-exception | writes source for the two generators, at build time |
| `crc32fast` | 1.5.6 | MIT OR Apache-2.0 | `object`, which writes the compiled file |
| `either` | 1.19.0 | MIT OR Apache-2.0 | `itertools` |
| `fnv` | 1.0.7 | Apache-2.0 / MIT | `gimli` |
| `hashbrown` | 0.16.1 | MIT OR Apache-2.0 | 0.16, `gimli` |
| `itertools` | 0.14.0 | MIT OR Apache-2.0 | Wasmtime's use of the compiler |
| `regalloc2` | 0.15.4 | Apache-2.0 WITH LLVM-exception | the compiler's register allocator |
| `rustc-hash` | 2.1.5 | Apache-2.0 OR MIT | the compiler |
| `smallvec` | 1.16.8 | MIT OR Apache-2.0 | the compiler and Wasmtime |
| `talc` | 4.4.3 | MIT | the heap of `translate` alone, below |
| `termcolor` | 1.4.1 | Unlicense OR MIT | `wasmprinter` |
| `wasmprinter` | 0.254.2 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | `wasmtime-environ` |
| `wasmtime-internal-cranelift` | 48.0.12 | Apache-2.0 WITH LLVM-exception | joins Wasmtime to the compiler |
| `wasmtime-internal-jit-icache-coherence` | 48.0.12 | Apache-2.0 WITH LLVM-exception | Wasmtime, with its `runtime` feature |

`talc` is `translate`'s allocator, in place of `std`'s, and is not in `wasm-tools/Cargo.lock`: it is no part of what the
compiler makes. It is taken without its default features, so that it has no dependency and builds on stable Rust, and has
no build script. It holds about 100 lines with `unsafe` in 2,600; `translate` trusts it as it trusts its compiler, and
what it holds is `translate`'s own memory. 4.4.3 was chosen over 5.2.0 (four weeks old when chosen, needs
`allocator-api2`, and about 1.4 MiB more on the largest component tried) and over `rlsf` 0.2.3, which depends on
`rustversion`, a crate with a build script. It is the older line of the crate (last release June 2025): what is found in
it will be mended in 5, and this is to be looked at again then.

## Wasmtime

The `wasm/` workspace (`docs/design-wasm-programs.md`) is held as `tls/` is: its own lock file, every outside dependency pinned with
`=` in `wasm/Cargo.toml` alone, no build script or dev-dependency in a member, builds from `third_party/crates/` with no network
(`wasm/.cargo/config.toml`, which `build-check` compares with its fixed content, and `build-check` refuses outside cargo
configuration there as for `tls/`), the same compiler as `tls/` (`wasm/rust-toolchain.toml`; `verify` fails if the two differ). The
crates of both workspaces are in one tree: a crate both need is there once, in full if either needs it.
`scripts/third-party.py` reads both lock files.
The runner is made with `nacre-rt` and what it uses (`WASM_OWN_CRATES`: those of `tls`'s list but the TLS wire crate), checked by the same
rules as for `tls`: each at its folder, no build script, no `[target]` table, path dependencies only to the others.

- **What it is.** Wasmtime 48 (the long-term-support line, security fixes to 2028) with `default-features = false` and the features
  `runtime, component-model, component-model-async, pulley, anyhow`: no `std`, no virtual memory, no signals, no compiler. The
  compiler (Cranelift) is not in this tree. It will run on a Linux machine, from a host tool that uses crates.io and is in no
  image. Today it is `wasm-tools/compile` (`nacre-wasm-compile in.wasm out.cwasm`, built from crates.io on a GitHub runner by
  `scripts/wasm-build.sh`, for the test components only); the one a person uses is part 4 of W1, not written yet.
- **How many.** 53 outside crates are linked into the engine's probe on x86-64, 52 on AArch64 (W0, `docs/wasi-w0-results.md`
  section 1); the tree holds more, because it also holds what only the build uses (proc-macros and what they use), and every crate
  that a lock file names but no build compiles is a stub, as for `tls`.
- **`cc` is compiled and runs, and compiles no C.** Wasmtime's runtime names it as a build dependency, for the assembly of its
  fibers on Windows; the build scripts of `wasmtime` and `wasmtime-internal-fiber` call its `Build::new`, which looks for a compiler
  and does not run one. `deny.toml` bans `cc` for every crate but those two, and CI builds `wasm/` with `CC` and `CXX` set to
  `/bin/false`, so that a build script that did compile C would fail the build.
- **`libc` is compiled for the bare targets.** `cargo tree -i libc --target x86_64-unknown-none` (and for AArch64; in the CI
  log of the vendoring run of 2026-12-31) answers `libc` <- `wasmtime` <- `nacre-wasm-engine`: Wasmtime itself asks for it, and
  nothing else does. Whether its code is called on a bare target is **not known**: there is no C library there, so it is most
  likely declarations and constants only, but that is a guess, not a reading.
- **Licence.** Its own crates are `Apache-2.0 WITH LLVM-exception`, which `deny.toml` allows; it only adds permissions.
- **Updates.** Patch releases of the 48 line (security) are taken by editing the `=` pins, running `vendor` and `notices` on a
  runner, and reading the diff; a move to the next long-term line is a stage of its own, decided by the owner. Advisories for
  `wasm/` are checked every day with those of `tls/` (`daily.yml`) and on every change to the tree.
- **No patch.** No crate is edited. If one has to be, it is a change to this file and the owner's yes first.

### What runs at build time

Of the full crates, `scripts/third-party.py` (`BUILD_SCRIPTS`, `PROC_MACROS`, `CODE_FILES`) lists by name and version the **24 with a
build script** (anyhow, cpufeatures 0.3, curve25519-dalek, encoding_rs, generic-array, libc, libm, num-traits, object, proc-macro2,
quote, rustls, rustversion, serde, serde_core, serde_json, target-lexicon, thiserror, wasmtime, wasmtime-internal-component-macro,
-core, -fiber and -unwinder, zmij), the **9 proc-macros** (async-trait, curve25519-dalek-derive, multiversion_no_op, pulley-macros,
rustversion, serde_derive, thiserror-impl, wasmtime-internal-component-macro, wasmtime-internal-versioned-export-macros), and the
one file that is code and not text: `wit-component-0.254.2/libdl.so`, a WebAssembly module of 1,728 bytes that is a test fixture of
`wit-component` (a crate the proc-macro of Wasmtime's component model uses at build time; nothing links or loads the file). `verify`
fails if a full crate gains a build script, becomes a proc-macro or brings in code, or if one on the list is gone, so that an update
that adds one is read before it is let in. The proc-macros and their helpers (`syn` in two versions, `quote`, `proc-macro2`,
`wit-parser`, `wit-component`, `wasm-encoder`, ...) run on the build machine and are in no program.

## The official WASI test suite (test programs, not code of Nacre's)

`scripts/wasi-testsuite.py` downloads the prebuilt `wasm32-wasip1` tests of the assemblyscript, C and Rust directories of
<https://github.com/WebAssembly/wasi-testsuite> (Apache-2.0) for the boots `x86-full-wasm-testsuite` and `x86-full-wasm-testsuite-rust`, in the daily run only.
They are run as test input by the WebAssembly runner, never built into Nacre or its programs, and none is kept in the repository.
The commit is named in the script (a commit names its whole tree) and the SHA-256 of every file is in its table: a file that is
not the one in the table ends the run before anything of it is compiled. The download uses no token and no secret, and the
step that makes it has the workflow's read-only permission (`contents: read`). Moving to another commit is a change of the
table, read like any other change.

## Known tools (programs of other people, run as input, never part of Nacre)

`scripts/known-tools.py` names two tools that are built on a runner for `wasm32-wasip1` and run by the boot `x86-full-wasm-tools` (daily only), to
see that what people really use runs on Nacre. Nothing of them is in the repository; this section is their notice.

| Tool | Version | SHA-256 of its `.crate` (the checksum of crates.io) | Licence | Source |
|---|---|---|---|---|
| jaq, a JSON query tool | 3.3.0 | `d937448a41dd569c373b6579a12b5392466248c37a1b9f5bd933182f8bfd2477` | MIT (Michael Färber) | <https://github.com/01mf02/jaq>, commit `aba8cad2067e7e854a6fc4f1879bb728150e1a0a`, folder `jaq` |
| hexyl, a hex viewer | 0.17.0 | `e0df0c7b9afa020673c0942ae257a938b257d79e6395d8f1b8b45898f3391c5e` | MIT OR Apache-2.0 (David Peter) | <https://github.com/sharkdp/hexyl> |

- **How they are built:** the crate is downloaded without a token, its SHA-256 is checked against the table (a crate that is not the one ends the
  run before anything is built), and it is built with `cargo install --locked --path`: the crates it depends on are those of the crate's own
  `Cargo.lock`, each checked by the checksum in it. Nothing of the source is changed. The compiler is that of `wasm-guests/`. The build scripts and
  proc-macros of the dependencies run on the runner, in the job whose token can only read. The step has the workflow's read-only permission. If a tool
  needed a patch, it would be left out, with the reason.
  - **hexyl** is built as its authors ship it, at the crate's own optimisation level.
  - **jaq is built for size, and not as its authors ship it:** `--no-default-features` (which drops `mimalloc`, a C allocator) and the profile setting
    `opt-level="s"` given on the command line (`cargo install --config`; the source and the crate's `Cargo.toml` are not changed). As its authors ship it the
    compiled program is 8,662,400 bytes (8.26 MiB), over the 8 MiB that the shell reads and that the WebAssembly runner now takes (`nacre_start::COMPONENT_MOST`);
    built for size it is 6,790,344 bytes (6.48 MiB). The runs that measured it: 53149017596 and 53154418521.
    Run on a shell of 64 MiB (a machine with 512 MiB or more of memory free at start; run 53176948669, `x86-full-wasm-tools-large`), **the least `--mem` that runs jaq was 15M** (before #347, when the runner copied the file; 9M since, see design-wasm-direct.md 13.1) (measured at
    1 MiB steps: 14M, 13M and 12M fail with `memory allocation of 12288 bytes failed`). On a shell of 16 MiB it is refused with "this computer has too little memory".
- **What is kept:** on the boot's runner, nothing. By hand, `stick-programs.yml` (`docs/laptop-write-setup.md` section 9) builds both for the owner's stick and keeps them, with the licence texts of their crates (`NOTE-HEX.TXT`, `NOTE-JAQ.TXT`), in an artifact for three days; the repository is public, so that artifact is visible to anyone who can read it. The tools are not a program of Nacre, are not
  part of a release, and their dependencies are not in `Cargo.lock`, `deny.toml` or `THIRD-PARTY-NOTICES`. Whoever hands such a program out needs the notices
  of its whole tree: the notes of the artifact gather the licence files of every crate of the build (`tool_notices` in `scripts/wasm-build.sh`), and the standard library's are in `TRANSLAT-NOTICES.TXT`.
- **The licence of jaq** (`LICENSE-MIT` at the commit above, as published; the copyright holder is named in its `Cargo.toml`: Michael Färber):

  > Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the
  > "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish,
  > distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to
  > the following conditions: The above copyright notice and this permission notice shall be included in all copies or substantial portions of
  > the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES
  > OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR
  > ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
  > SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

- **The licence of hexyl** is MIT OR Apache-2.0 (`LICENSE-MIT` and `LICENSE-APACHE` in its crate, the same MIT text as above without a holder's
  line; Apache-2.0 is the standard text).

