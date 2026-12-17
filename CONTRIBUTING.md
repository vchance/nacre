# Contributing

## A design note is accepted after a hostile read

A note that fixes an ABI, a lock protocol, a capability rule or a limit is
written as a **proposal**. It may be marked **accepted** only after a reader
who did not write it has tried to break it (a hostile read), and what they
found, or that they found nothing, is written in the note or in the commit
that accepts it.

The commit that marks a note accepted says who read it and when the proposal
was committed. Code for a protocol may be written as a spike before then, but
it does not merge as the protocol until the note is accepted.

There is no wait between the proposal and that commit. The one-day wait
(review of 2026-12-15, section 10 and decision 9) is withdrawn (owner,
2026-12-17, `docs/review-2026-12-15.md` 12w). It may come back when the OS
is more mature. The hostile read stays.

## What runs where

| What | Where | When |
|---|---|---|
| Host tests, loom, kernel builds, clippy safety lints | `ci.yml`, on the runner `RUNS_ON_SMALL__<login>` names (GitHub-hosted) | every push and pull request |
| The QEMU matrix, `scripts/test-matrix.py --ci`, Linux, TCG | `ci.yml` job `matrix` | manual only (Actions tab) until the runner has QEMU, edk2 and dtc |
| The QEMU matrix, all machines, with Apple's hypervisor | a Mac, by hand: `python3 scripts/test-matrix.py --jobs 3 --timeout 240` | before merging kernel changes |
| Miri (`scripts/miri.sh --local`) | `nightly.yml`, on the placement runner (GitHub-hosted) | nightly |
| Fuzz targets, five minutes each | `nightly.yml`, the `RUNS_ON_SMALL` runner | nightly |

Miri runs nightly on the placement runner, GitHub-hosted since the repository
became public (owner, 2026-12-15; this withdraws the rule of 2026-12-14 that
kept Miri off hosted runners). It takes hours: a hosted job may run 6 hours at
most, and the workflow's timeout is just under that.

If the repository variable `RUNS_ON_SMALL__<your login>` is not set, the first
job of each workflow, `placement`, fails the run with a message. Set it to a JSON
list of runner labels, for example `["ubuntu-latest"]`.

### The matrix on Linux

Needs `qemu-system-x86`, `qemu-system-arm`, `qemu-system-data`, `ovmf` and
`device-tree-compiler`; the script says which are missing. The firmware is found
in the usual places, or named by `NACRE_X86_FIRMWARE`. `--ci` runs the machines the
runner cannot host faithfully (more emulated cores than the runner has real
ones, 4 on a GitHub-hosted runner, or 6 GiB of RAM or more) without letting them
fail the run, because QEMU's cores are host threads and an oversubscribed runner
pauses them, which fails the timing checks without the kernel being wrong (owner
decision, 2026-12-16). Machines with more than 4 cores are therefore checked on a
Mac by hand before big changes to the SMP code; look
at their results when you change the SMP code, and promote them to gating once
they have been seen to pass steadily there.

Two checks measure time: "a higher thread woken from another core was slow to
run" (8 of 20 wake-ups within 2 ms) and "a higher thread was late" (40 of 50).
A machine that fails only those is booted again alone, once, with nothing else
running; a second failure fails it. A real regression fails both times; a
loaded host does not.

Steps that use `Swatinem/rust-cache` keep `cache-bin: false`, so the action never touches a binary directory that is not the job's own.
