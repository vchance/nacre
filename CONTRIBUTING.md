# Contributing

## A design note is a proposal until the owner accepts it

A note that fixes an ABI, a lock protocol, a capability rule or a limit is
written as a **proposal**. The owner marks it **accepted**. The commit that
does says when the proposal was committed.

Code for a protocol may be written before that commit. It is the protocol
when the note is accepted.

There is no wait, and no hostile read. The one-day wait (review of
2026-12-15, section 10 and decision 9) was withdrawn on 2026-12-17
(`docs/review-2026-12-15.md` 12w). The hostile read was withdrawn on
2026-12-18 (12x). Either may come back when the OS is more mature.

## What runs where

| What | Where | When |
|---|---|---|
| Host tests of what the change touches, without the longest; the kernel's release builds; the scripts' own checks | `ci.yml`, on the runner `RUNS_ON_SMALL__<login>` names (GitHub-hosted) | every pull request |
| Loom, outside code and TLS, the C programs | `ci.yml` | a pull request that touches them (`scripts/ci-changed.py` says which files), and all once a day on master (`daily.yml`) |
| The longest host tests, debug builds, the safety comments (clippy), Secure Boot, the report sticks, KVM, the counters' cost | `ci.yml`, called by `daily.yml` | once a day on master |
| The QEMU matrix, `scripts/test-matrix.py --ci`, Linux, TCG | `daily.yml` | once a day on master; by hand for any branch, `-f only=<name>` for a few machines |
| A pool on a disk: two boots, three kills | `daily.yml` | once a day on master |
| The QEMU matrix, all machines, with Apple's hypervisor | a Mac, by hand: `NACRE_MAC_BOOTS=allowed python3 scripts/test-matrix.py --only hvf` | only when the Mac's user asks for it: without that variable the script refuses to boot on a Mac, and a change's boots run through `daily.yml` |
| Miri (`scripts/miri.sh --local`) | `nightly.yml`, on the placement runner (GitHub-hosted) | nightly |
| Fuzz targets, five minutes each | `nightly.yml`, the `RUNS_ON_SMALL` runner | nightly |

Miri runs nightly on the placement runner, GitHub-hosted since the repository
became public (owner, 2026-12-15; this withdraws the rule of 2026-12-14 that
kept Miri off hosted runners). It takes hours of one core, and a hosted job may
run 6 hours at most, so the nightly is 22 jobs: `ring` and nacre-core under
Stacked Borrows (`scripts/miri.sh --local ring`, then `sb`), and the rest of
nacre-core under Tree Borrows as 20 shards (`scripts/miri.sh --local tb I/N`;
nextest gives each test to the shard its name hashes to, and each job runs as
many tests at once as it has cores; `MIRI_JOBS` sets that number). On a build
box, `scripts/miri.sh --local` with no part runs them all in turn.
A test that is slow under Miri is shrunk under `cfg!(miri)` (a smaller machine,
`Rig::large` where a test needs more than 512 frames; fewer mappings; a check
of the whole scheduler, which costs seconds, every eighth step), never skipped.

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
run" and "a higher thread was late" (40 of 50 within 100 ms). The first needs 8
of 20 wake-ups within a limit the guest scales to the host: 2 ms, or 6 round
trips between the same two cores through memory alone (timed before each
wake-up, median) if that is longer, but never 7 ms or more. The log line gives
the limit and the round trip. On GitHub's runners the median wake-up took 1 to
3.5 round trips whether the host was fast (0.6 to 1 ms) or slow (3 to 3.5 ms;
the old fixed 2 ms failed those), while one that waits for the spinner's 10 ms
slice instead of the interrupt stays above 7 ms on any host, so it still
fails. A machine that fails only these checks is booted again alone, once,
with nothing else running; a second failure fails it. A real regression fails
both times; a loaded host does not.

Steps that use `Swatinem/rust-cache` keep `cache-bin: false`, so the action never touches a binary directory that is not the job's own.
