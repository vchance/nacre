# The storage bench (stage S0)

What the file service's path to a disk costs, measured where it can be: no
claim about a drive comes from it unless it ran on that drive. Under QEMU its
figures are **emulation's** (TCG, an emulated device, the host's page cache):
they say whether a change moved the path's own CPU cost, and nothing about
hardware.

## Running it

    cargo build -p kernel --target x86_64-unknown-uefi --features storage-bench
    python3 scripts/test-matrix.py --only bench --jobs 1

`storage-bench` is a kernel feature on top of `block`: a marker image
(`sbench`) makes the root task start the file service's client as the bench
instead of the boot counter. The matrix lines `x86-virtio-blk-bench` and
`x86-nvme-bench` boot it once on a blank disk and print their figures as a note,
labelled EMULATION. They fail on a missing or non-sane field (absent, zero,
out of order) and **never on speed**.

On the owner's laptop it is a write stick, so it is built only for the owner's
window and run by the owner: `scripts/laptop-stick.py --nvme-bench
NVMEREPORT-<rev>.TXT <revision>` (the checks of `docs/laptop-write-setup.md`
apply as for `--nvme-write`: same gate, same window, nothing outside it). It
runs only behind that gate. Its report is on the screen; there is no report
file on the stick, because the existing report-on-stick mechanisms belong to
runs that write nothing (`nvme-report`, `hw-report`) and this one writes.

## What it measures

All times are the kernel's monotonic clock, printed in microseconds.

Client (`bench:`), one session each, one file each:

| Line | Meaning |
|---|---|
| `write N B per request: K KiB in T us, R requests, X KiB/s` | A file of K KiB (2048) written with requests of N bytes (4096, 16384, 65536) in transactions of 512 KiB, the last one a durable commit; T is begin of the first to the answer of the durable commit. R is the client's calls to the service. |
| `read N B per request: ...` | The same file read back sequentially, every byte checked. The engine may serve from its own cache: this is the service's read path, not necessarily the disk's. |
| `durable commit latency over C commits: median, p90, max` | C (64) one-write transactions committed durable one after another, begin to answer. **Includes the service's 20 ms checkpoint gap**, which is a policy. |
| `the pool opened again holds what the bench wrote` | The pool, opened a second time through the driver, reads. |

Service (`files: timing:`), printed by `files` on the data partition:

| Line | Meaning |
|---|---|
| `open: formatted a blank partition in T us (probe and may_format P us, format F us)` | First start of a blank partition: P is the probe and `may_format`'s reads up to the first write, F from the first write to the end. |
| `open: opened an existing pool in T us (no format)` | A start where the pool is there (the second start; every start on the laptop). Format time is then not measured. |
| `window: reads N (B blocks, T us), writes ..., flushes ...` | The disk calls the service made since the last report (a session's close), with the time inside them, in the device's blocks. These are the service's requests to the driver. |
| `durable requests N: median, p90, max` | The service's own time in each request that makes a checkpoint, without the wait before it. |

The counters are `user::storetime`; the arithmetic (median, 90th percentile,
rates) is `nacre_files::bench` and is tested under `cargo host-test`.

## Reading the numbers

- Compare two runs of the same machine and kind, not machines.
- A 4 KiB request costs a driver call (and under TCG an interrupt round trip)
  per request; the 64 KiB figures are closer to the path's bulk copy cost.
- The laptop's figures need the owner's run; nothing here is a prediction of them.
