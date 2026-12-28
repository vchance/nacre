# Outside code in the tree

Status: in force from stage T0 of `docs/design-tls.md` (approved 2026-12-28).
Nothing in the kernel or in a program builds from `third_party/` yet; T1 is the
first stage that does.

The owner's decision of 2026-12-28: an established outside library may be used
for TLS, and for TLS only, as the first third-party code in Nacre's programs,
with exact versions fixed. The network stack, the kernel and every other program
stay our own. This file is how that code is held and how it is changed.

## What is where

| Path | What |
| --- | --- |
| `third_party/crates/` | The crates, one folder each, as cargo's directory source wants them. **Never edited by hand.** |
| `third_party/closure/` | A workspace of its own, which nothing depends on and the repository's workspace does not see. Its `Cargo.toml` pins, with `=`, the direct dependencies of the `tls` program; its `Cargo.lock` names every crate with its checksum; `src/main.rs` is a program that calls each primitive, so that something is compiled and linked; `rust-toolchain.toml` names one exact compiler; `.cargo/config.toml` replaces crates.io by `third_party/crates/` and sets the portable-code cfgs. |
| `third_party/MANIFEST.txt` | Each crate: its archive's SHA-256, full or stub, files kept of files in the archive, and a hash of the kept files. |
| `third_party/ROOTS_DATE` | Which `webpki-roots` this is, when it was published, and when somebody last looked at it. |
| `THIRD-PARTY-NOTICES` | The licence of each crate, the licence texts, and the copyright notices that stand only in source files. Made by `scripts/third-party.py notices`; CI fails if it is not what the tree gives. |
| `deny.toml` | `cargo deny`: advisories, licences, banned crates, sources. |
| `scripts/third-party.py` | `vendor`, `verify`, `notices`, `build-check`. |
| `scripts/update-roots` | The root certificates (below). |

Nothing else may be in `third_party/`: `verify` refuses a loose file, a link, an
executable bit, a build script in the closure, a dependency of the closure that is
not pinned with `=` or not from crates.io, and a `[patch]`.

### Full crates and stubs

A **full** crate is the crates.io archive with these left out: `tests/`,
`benches/`, `examples/`, `fuzz/`, `.github/`, `.gitignore`, `.gitattributes`,
`Cargo.lock`, `Cargo.toml.orig`. Everything else, `build.rs` and every licence
file included, is as the archive has it. A crate is full if a build of the closure
needs it for one of the three bare targets or for Linux on x86-64 (the host tests).

A **stub** is a crate that cargo has to *find* in order to resolve the lock file
offline but that no such build compiles (an optional dependency that is off; a
Windows crate; `libc`, which only Apple's targets use). It has its own
`Cargo.toml`, its licence files, and one added `src/lib.rs` that is a
`compile_error!`: a build that reaches a stub fails at once and says so, and
cannot use something that looks like the crate. `verify` lists the stubs.

## Proving the tree is what crates.io has

    python3 -I scripts/third-party.py verify

For every folder in `third_party/crates/` it downloads the `.crate` from
`static.crates.io`, checks that its SHA-256 is the one in
`third_party/closure/Cargo.lock`, and compares file by file: each file there is
byte-for-byte the archive's, nothing is there that the archive lacks, and each
file the archive has and the tree lacks is one the rules above allow (it prints
how many, by kind; `--list-pruned` prints every file). It checks the
`.cargo-checksum.json` of each crate and `MANIFEST.txt` (hashes and counts), that
the set of full crates is exactly what `cargo tree` gives for the closure, that
cargo can resolve the closure from the tree alone, the layout of `third_party/`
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
their own, with their own lock file, and every crate comes from the tree.** In T1
the closure's job passes to that workspace, at `tls/`:

- `tls/Cargo.toml` (`[workspace]`, members: the `tls` program, `nacre-tls-provider`,
  `nacre-tls`), `tls/Cargo.lock`, `tls/.cargo/config.toml` (source replacement
  pointing at `../third_party/crates`, the portable-code cfgs, the position
  independent flags), `tls/rust-toolchain.toml` (the exact compiler). The
  closure is deleted and `scripts/third-party.py` reads the lock file of `tls/`;
  `verify` and the daily checks then cover what is built, not a stand-in.
- `ring` is banned from the crates.io side by `deny.toml`; with the lock files
  apart, our own `ring` crate (the kernel's ring buffer) and crates.io's never meet.
- `kernel/build.rs` builds it as it builds `user/` (it already runs a second cargo for
  that): `cargo build --release --locked --target <target> --manifest-path tls/Cargo.toml`
  with **its current directory set to `tls/`**, so that cargo reads `tls/.cargo/config.toml`
  and rustup reads `tls/rust-toolchain.toml`; `RUSTUP_TOOLCHAIN` removed from the
  environment (the outer cargo's value would override the file), and `RUSTFLAGS`,
  `CARGO_ENCODED_RUSTFLAGS` and `CARGO_BUILD_TARGET` removed. A target folder of its own under `OUT_DIR`. If a flag has to be
  passed from the environment, it is passed together with the cfgs of the config, because
  a rustflags environment variable replaces the config's, cfgs included (`build-check` is
  the one place that does this, and says why).
- The repository's two compilers (the stable of `rust-toolchain.toml` for the kernel and
  programs, the pinned one for `tls/`) are both needed for a full build; the second
  is installed by rustup the first time.

In T0 the closure plays that part: `cargo` is run **from `third_party/closure/`**,
nowhere else.

### The compiler

`third_party/closure/rust-toolchain.toml` (and `tls/rust-toolchain.toml` after T1)
names one exact version, not `stable`: cryptographic code must not change compiler
unnoticed. A new release can change what is generated for constant-time code, and
rustc 1.97.1 itself crashes on the vector backends of two crates (below).

It is raised by hand, in a change of its own to that one file, with: the release
notes read for changes to code generation, `scripts/third-party.py build-check` (no
vector code, links), and from T1 the known-answer tests, the size of the `tls` image
before and after, and the boots, as for a crate update (checklist below). Nothing
raises it as a side effect of `rustup update` or of the repository's `stable`.

### The portable code

Several crates have a vector backend chosen by `cfg`: AVX2 or SSE2 for x86-64,
NEON for aarch64. They use `#[target_feature(enable = "avx2")]` functions, which
on a soft-float bare target make rustc 1.97.1 crash (SIGTRAP in LLVM) when LTO
is off; under LTO the vector code is merely dead. The portable code is constant time
without any CPU feature, and `cpufeatures` finds none on a bare target. So the
config forces it by `cfg`, not by luck:

    poly1305_backend, aes_backend, polyval_backend, chacha20_backend, sha2_backend = "soft"
    curve25519_dalek_backend = "serial"

(The names are those in each crate's source.) `scripts/third-party.py build-check`
builds the closure's program for the three bare targets with the repository's
release profile, without LTO, and in debug, and then reads the x86-64 machine code
with `objdump`: no `xmm`, `ymm` or `zmm` register, no `cpuid`, no `xgetbv`. Without
the cfgs and without LTO the build crashes, which is the test that they are what
makes the difference. The program is never run in T0; the known-answer tests are
T1's, and they also run inside a boot, on the same LTO build.

## Changing it: the checklist

Every change to `third_party/` or to the closure's `Cargo.toml` goes through all
of these, in the pull request's description, each with its answer.

1. **Advisories.** `cargo deny --manifest-path third_party/closure/Cargo.toml check`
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

How to update one crate: change its pin in `third_party/closure/Cargo.toml` if it
is a direct dependency; `cargo update --precise VERSION -p CRATE` in a copy of the
closure outside the repository (`scripts/update-roots` does this for `webpki-roots`),
never `cargo generate-lockfile`, which moves every crate to the newest version, and
never in `third_party/closure/` itself, whose config only knows the tree; then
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

- Every change (`ci.yml`, job `third-party`): the self-test and `verify`;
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
  `third_party/closure/src/main.rs` is ours (a test program) and its `unsafe` has a
  safety comment, but it is not a workspace package and clippy does not see it.
- There is no `cargo fmt` check in CI; nothing formats `third_party/`.
- `scripts/check-addresses.py` reads `user/src` only.
- `.gitattributes` is untouched; the files are stored exactly as the archive has them.
