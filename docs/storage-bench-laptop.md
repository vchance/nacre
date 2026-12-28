# The storage bench on the owner's laptop (2026-12-22)

Drive: Toshiba KXG6AZNV1T02 (NVMe 1.3, volatile write cache), Pearl window of
20 GiB, `files` on the user-space `nvme` driver, one queue, queue depth 1.
Build `be7c76c`; raw report, without the drive's serial number: `docs/bench-results/laptop-nvme-be7c76c.txt`
(written by the stick itself). A first run (`45a9d34`, report not kept in the
repository) gave the same three size figures within about 7%; it stopped at
the commit phase because of the bug fixed in #44. **Two runs on one machine:
treat the figures as the order of magnitude, not as a benchmark.**

## Figures

| Request size | Write | Read (may be the service's cache) |
|---|---|---|
| 4 KiB | 53.5 MiB/s (521 requests, 38.3 ms) | 87.8 MiB/s |
| 16 KiB | 70.4 MiB/s (137 requests, 29.1 ms) | 106.5 MiB/s |
| 64 KiB | 77.7 MiB/s (41 requests, 26.4 ms) | 142.6 MiB/s |

Durable commits (64 one-write transactions): client median 20.0 ms, p90 21.1
ms, max 22.5 ms. The service's own time per durable request: median 2.25 ms,
p90 3.4 ms. Opening an existing pool: 17 to 18 ms. The drive was shut down
cleanly (shutdown complete reported) and the pool read back correctly.

## What the figures say

- **Commit latency is the policy, not the drive.** 20 ms of the 20 ms median
  is the service's 20 ms checkpoint gap; its own work is about 2.3 ms (130
  flushes for 64 commits, 0.84 ms each). Group commit or a shorter gap (S5)
  is a policy decision, not an engineering one: it would cut the latency
  about ten times for a lone commit.
- **Under half of a write's time is in the disk.** For 2 MiB, the service's
  disk writes took 13.2 to 13.6 ms (about 160 MiB/s inside the disk calls)
  out of 26 to 38 ms. The rest is the path: copies, calls and waiting between
  them. This is what S2 (take `store` off the data path) and S3 (vectored
  requests) attack; they can win at most the non-disk share.
- **Per-request cost is about 25 us:** (38.3 - 26.4 ms) / (521 - 41 requests).
  The 4 KiB case pays that 521 times.
- **The disk is far from its limit** (the drive does GB/s): one command at a
  time with a flush per checkpoint caps the stack. S4 (queue depth) is the
  step that changes this, and it is the one with a write-safety review.
- **Reads:** 16 disk reads of 4096 blocks per phase are the pool's metadata
  and the file; the later reads are served from the engine's cache, so the
  read column is the service's path, not the disk.

## Not shown

One drive, one machine, one run of the fixed build, cold of other load but
with Windows' leftovers on the drive. No latency distribution beyond 64
commits. Numbers from QEMU in `docs/storage-bench.md` are emulation and are
not comparable.
