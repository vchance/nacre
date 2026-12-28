# Outside code in the tree

Status: in force from stage T0 of `docs/design-tls.md` (approved 2026-12-28).
Nothing builds from `third_party/` yet; T1 is the first stage that does.

The owner's decision of 2026-12-28: an established outside library may be used
for TLS, and for TLS only, as the first third-party code in Nacre's programs,
with exact versions fixed. The network stack, the kernel and every other program
stay our own. This file is how that code is held and how it is changed.

## What is where

| Path | What |
| --- | --- |
| `third_party/crates/` | The crates, one folder each, as cargo's directory source wants them. **Never edited by hand.** |
| `third_party/closure/` | A package that is not part of the workspace and nothing depends on. Its `Cargo.toml` pins, with `=`, the direct dependencies of the `tls` program; its `Cargo.lock` is the list of every crate with its checksum. T1 takes the same dependencies into the real packages, and the root `Cargo.lock` must then agree with this one. |
| `third_party/config.toml` | Cargo's source replacement: crates.io is replaced by `third_party/crates/`. Used as `cargo --config third_party/config.toml ...` from the repository root. |
| `third_party/MANIFEST.txt` | Each crate, its archive's SHA-256, whether it is full or a stub, and how many files were kept. |
| `third_party/ROOTS_DATE` | Which `webpki-roots` this is, when it was published, and when somebody last looked at it. |
| `THIRD-PARTY-NOTICES` | The licence of each crate and the licence texts. Made by `scripts/third-party.py notices`; CI fails if it is not what the tree gives. |
| `deny.toml` | `cargo deny`: advisories, licences, banned crates, sources. |
| `scripts/third-party.py` | `vendor`, `verify`, `notices`. |
| `scripts/update-roots` | The root certificates (below). |

### Why the source replacement is not in `.cargo/config.toml`

The root `Cargo.lock` already holds crates.io crates that are not part of TLS (the
host tests' `proptest`, `loom`, the fuzz targets, ...). Cargo replaces a whole
source, not single crates, so replacing crates.io in `.cargo/config.toml` would stop
every host test from building. The replacement is therefore in a file of its own
that the TLS builds name explicitly, and the existing builds are as they were. When
T2 builds `tls` from `kernel/build.rs` it passes `--config third_party/config.toml`;
what that means for the lock file the `tls` package shares with the workspace is
decided there, not here.

### Full crates and stubs

A **full** crate is the crates.io archive with these left out: `tests/`,
`benches/`, `examples/`, `fuzz/`, `.github/`, `.gitignore`, `.gitattributes`,
`Cargo.lock`, `Cargo.toml.orig`. Everything else, `build.rs` and every licence
file included, is as the archive has it. A **stub** is a crate that cargo has to
*find* in order to resolve the lock file offline but that no build compiles (an
optional dependency that is off, a Windows crate): its own `Cargo.toml` and
licence files and one added `src/lib.rs` that says it is a stub. A build that did
need one would fail to compile; it would not use a wrong one. `verify` lists them.

## Proving the tree is what crates.io has

    python3 -I scripts/third-party.py verify

For every folder in `third_party/crates/` it downloads the `.crate` from
`static.crates.io`, checks that its SHA-256 is the one in
`third_party/closure/Cargo.lock`, and compares file by file: each file there is
byte-for-byte the archive's, nothing is there that the archive lacks, and each
file the archive has and the tree lacks is one the rules above allow (it prints
how many, by kind; `--list-pruned` prints every file). It also checks the
`.cargo-checksum.json` of each crate, that the set of full crates is exactly what
`cargo tree` gives for the closure, and that cargo can resolve the closure from
the tree alone. CI runs it on every change.

## Changing it: the checklist

Every change to `third_party/` or to the closure's `Cargo.toml` goes through all
of these, in the pull request's description, each with its answer.

1. **Advisories.** `cargo deny --manifest-path third_party/closure/Cargo.toml check`
   with a fresh database. A new advisory on a crate in the tree is a reason to
   update that crate; an entry in `deny.toml`'s `ignore` needs the advisory, the
   reason and who agreed.
2. **What changed.** `git diff --stat third_party/crates` and a read of the
   changes to crates that run (not `syn`, `quote`, ...).
3. **New crates; `build.rs`; `unsafe`; assembly.** Which crates are new, which
   have a `build.rs` or a procedural macro, and the places a crate says `unsafe`
   or `asm!` that it did not before. A crate that needs a C compiler is refused.
4. **Licences.** `deny.toml` allows Apache-2.0, MIT, ISC, BSD-3-Clause, Zlib,
   Unicode-3.0 and CDLA-Permissive-2.0. Another one is for the owner.
   `scripts/third-party.py notices` and the result committed.
5. **Size.** The `tls` image before and after (from T1; until then, none).
6. **Tests.** The host tests, the vectors, the fuzz targets and the boots that
   `docs/design-tls.md` section 10 lists for the stage (from T1).
7. **Roots.** If `webpki-roots` changed: the anchors that came and went, by name,
   and `third_party/ROOTS_DATE` (below).

How to update one crate: change its pin in `third_party/closure/Cargo.toml` if it
is a direct dependency; `cargo update --precise VERSION -p CRATE` in
`third_party/closure/` (never `cargo generate-lockfile`, which moves every crate
to the newest version); `python3 -I scripts/third-party.py vendor`, `notices`,
`verify`; then the checklist. The vendored tree goes in a commit of its own,
without other changes, so that it can be checked by machine; our own edits to a
vendored crate (there are none) would be a separate commit, marked as such in its
message and in a `NACRE-EDIT` comment at each place, and `verify` would then
need to know them.

## The roots

`webpki-roots` is the one part that goes stale with no bug: a CA that browsers
stop trusting stays in a pinned copy. `scripts/update-roots VERSION` fetches that
version, checks the archive against the crates.io index, pins it, vendors it and
writes `third_party/ROOTS_DATE`. It commits nothing. The daily workflow fails when
`checked` in `ROOTS_DATE` is more than 90 days old: somebody then runs
`scripts/update-roots` with the newest version (or the same one, if there is
none), reads which anchors changed, and commits.

## What CI does with it

- Every change (`ci.yml`, job `third-party`): the self-test and `verify`;
  `THIRD-PARTY-NOTICES` current; `cargo deny check bans licenses sources`; the
  closure builds from the tree with no network, for the three bare targets and the
  host; no build downloaded a crate.
- Every day (`daily.yml`, job `third-party`): `cargo deny check advisories` against
  the newest database, and the age of the roots. These are not part of a pull
  request's checks, because an advisory on the day a branch is merged is not
  that branch's fault.
- `cargo-deny` is a downloaded program of a fixed version with its SHA-256 in the
  workflow; both change together, by hand.

## How the existing checks treat `third_party/`

Our own code is held to the rules it was before; the outside code is held to the
checks above instead, and is not counted in ours.

- `scripts/unsafe-lines.py` reads only `kernel/src` and `core/src`; the share of
  unsafe lines does not count outside code. (The `tls` program that will use the
  crates is our code and is under the clippy rule below.)
- `cargo clippy` with `undocumented_unsafe_blocks` and the lists in
  `scripts/ci-parts.py` name workspace packages; the crates in `third_party/` are
  not members, so they are not linted. The vendored crates are built with
  `--cap-lints allow` by cargo's rule for non-path sources, so nothing in them
  is a warning of ours.
- There is no `cargo fmt` check in CI; nothing formats `third_party/`.
- `scripts/check-addresses.py` reads `user/src` only.
- `.gitattributes` is untouched; the files are stored exactly as the archive has them.
