# Contributing

## A design note is not accepted the day it is written

A note that fixes an ABI, a lock protocol, a capability rule or a limit is
written as a **proposal**. It may be marked **accepted** only after:

1. at least one calendar day has passed since the proposal was committed, and
2. one reader who did not write it has tried to break it (a hostile read), and
   what they found, or that they found nothing, is written in the note or in
   the commit that accepts it.

The commit that marks a note accepted says who read it and when the proposal
was committed. Code for a protocol may be written as a spike before then, but it
does not merge as the protocol until the note is accepted. (Review of
2026-12-15, section 10 and decision 9: "decided" had been cheap.)

## What runs where

| What | Where | When |
|---|---|---|
| Host tests, loom, kernel builds, clippy safety lints | `ci.yml`, on the runner `RUNS_ON_SMALL__<login>` names (Ubicloud) | every push and pull request |
| The QEMU matrix, `scripts/test-matrix.py --ci`, Linux, TCG | `ci.yml` job `matrix` | manual only (Actions tab) until the runner has QEMU, edk2 and dtc |
| The QEMU matrix, all machines, with Apple's hypervisor | a Mac, by hand: `python3 scripts/test-matrix.py --jobs 3 --timeout 240` | before merging kernel changes |
| Miri (`scripts/miri.sh --local`) | `nightly.yml`, self-hosted runner `["self-hosted","nacre-gmktec"]` only | nightly |
| Fuzz targets, five minutes each | `nightly.yml`, the `RUNS_ON_SMALL` runner | nightly |

**Miri never runs on Ubicloud or on GitHub-hosted runners** (owner rule). Do not
add a Miri job to any workflow with another `runs-on`.

If the repository variable `RUNS_ON_SMALL__<your login>` is not set, the first
job of each workflow, `placement`, fails the run with a message. Set it to a JSON
list of runner labels, for example `["ubicloud-standard-4"]`.

### The matrix on Linux

Needs `qemu-system-x86`, `qemu-system-arm`, `qemu-system-data`, `ovmf` and
`device-tree-compiler`; the script says which are missing. The firmware is found
in the usual places, or named by `NACRE_X86_FIRMWARE`. `--ci` runs the biggest
machines (more than 8 cores, or 6 GiB of RAM or more) without letting them fail
the run, because TCG on a small shared runner cannot be trusted with them: look
at their results when you change the SMP code, and promote them to gating once
they have been seen to pass steadily there.

Two checks measure time: "a higher thread woken from another core was slow to
run" (8 of 20 wake-ups within 2 ms) and "a higher thread was late" (40 of 50).
A machine that fails only those is booted again alone, once, with nothing else
running; a second failure fails it. A real regression fails both times; a
loaded host does not.

### One-time setup of the `nacre-gmktec` runner (owner)

The nightly Miri job uses the runner's own homes, never `~/.cargo`, and installs
nothing; it fails with these commands if they have not been run:

    export RUSTUP_HOME=~/actions-runner-nacre/rustup CARGO_HOME=~/actions-runner-nacre/toolchain
    rustup toolchain install nightly --profile minimal -c miri,rust-src
    cargo install cargo-nextest --locked

Steps on that runner that use `Swatinem/rust-cache` keep `cache-bin: false`.
