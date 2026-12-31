# The file service as a donating service

Status: **parked**, 2026-12-31: built on the branch `files-donate`, measured, and
not merged, as ordinary use became much slower. No change of the ABI or of the
disk format. Nothing here describes master.

## What was built

The file service takes its calls through a donating endpoint and works on its
caller's context (`docs/realtime.md` section 9). A thread may receive on such an
endpoint only with a home context, so root gives the service one (30 ms in each
100 on the last core). The periodic work and the group's checkpoint are asked for
by a second thread of the service, which has no context.

## Measured

The storage bench in QEMU (TCG) on GitHub's hosted runners, with a part that
makes, lists and removes 300 small files and writes and removes 8 MiB. Two boots
each on master plus that part (runs 53024274037 NVMe, 53024278201 virtio-blk)
and on the branch (53024267448, 53024270785). Emulation's figures, typical of
the boots, first opening of the pool.

| NVMe | master | donating |
|---|---|---|
| read, 4 KiB requests, 2 MiB | 0.54 s | 2.17 s |
| write, 4 KiB requests, 2 MiB | 0.57 s | 2.32 s |
| write, 64 KiB requests, 2 MiB | 0.11 s | 0.26 s |
| 300 small files, each committed | 6.7 s | 11.9 s |
| the same removed | 0.37 s | 1.29 s |
| 8 MiB written | 1.8 s | 3.0 s |
| durable commit, median | 20 ms | 31 ms |

| virtio-blk | master | donating |
|---|---|---|
| read, 4 KiB requests | 1.0 s | 1.7 s |
| write, 4 KiB requests | 1.1 s | 1.8 s |
| 300 small files removed | 0.70 s | 1.05 s |

The longest single call did not get worse (commit 115 to 480 ms on both). The
flood test was not judged further.

The added part of the bench disturbs the matrix's check of the commits' timing
window, so all eight boots are marked failed for that one line, on both sides.

## Which part costs it

One NVMe boot each, variants of the branch:

| | read 4 KiB | small files removed |
|---|---|---|
| master | 0.54 s | 0.37 s |
| the branch's service on a plain endpoint, no home (53025627472) | 0.65 s | 0.45 s |
| donating, home 85 ms in 100 (53025620160) | 1.29 s | 0.87 s |
| donating, home 30 ms in 100 (as built) | 2.17 s | 1.29 s |

A donating service with no home cannot be tried: `RECEIVE` is `INVALID`
(53025614283).

So most of the cost comes with the donating endpoint and its home: part with the
home's size (the bench's client has no context, so the service works on its
home), and about as much remains with a home that is nearly the whole core. The
rest of the branch costs little (one boot, noisy).

The kernel keeps a `CALL` to a donating endpoint off the direct switch
(`Scheduler::handoff`, "A donating endpoint is the general path's"), and the
reply too. That is a likely part of what remains; it was not measured apart from
the home.

**Not the change of `docs/design-ipc-slow-calls.md`** (branch
`mapped-files-measure`): that one puts calls and receives *with a finite
deadline* on the direct switch, and says that a donating endpoint is already
excluded and that it does not touch it. Its option 3 would not be expected to
mend this.
