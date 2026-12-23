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
out of order) and **never on speed**. With S3 (vectored calls,
`docs/design-storage-perf.md` section 9) they also fail if the durable-commit window
shows more than four driver calls a checkpoint (two batched writes, two flushes), which is a
count, not a speed; the line `files: timing: window: ... writes N` now counts one
`WRITEV` as one write (its blocks are all of the batch's).

On the owner's laptop it is a write stick, so it is built only for the owner's
window and run by the owner: `scripts/laptop-stick.py --nvme-bench
NVMEREPORT-<rev>.TXT <revision>` (the checks of `docs/laptop-write-setup.md`
apply as for `--nvme-write`: same gate, same window, nothing outside it). It
runs only behind that gate. Its figures are on the screen as it runs, and
`BENCH-NVME-<rev>.TXT` is written to the stick it was loaded from (see below).

## The report file

The kernel keeps every `bench:` and `files: timing:` line and the driver's
lines about its gate as they pass the console (`files/src/report.rs`, tested
under `cargo host-test`). When every program has ended, and the kernel's own leak and teardown checks
have passed, it puts the text in the firmware's variables, sets `BootNext` to the
boot option that started this stick (so the restart cannot start Windows; if that
cannot be done it does not restart, and says to power off and boot the stick
again) and restarts (`benchreport`, the mechanism of the NVMe report stick); at
the next boot, before the driver is looked at, the firmware's
own file system writes it as `BENCH-NVME-<rev>.TXT` (`-2`, `-3` if it exists) in
the root of the USB stick's FAT volume, reads it back, and the screen shows it
page after page. The file holds: the revision, the gate line (`nacre-gate:
serial=... nsid=... first=... count=...;`) and the partition-table verdict, `run:
complete` (or INCOMPLETE if `bench: done` was never printed), `pool opened
again: holds what the bench wrote` (or NOT CONFIRMED), then every figure line in
order, with CR LF line ends. About 3 KiB.

- **Only to the stick.** The file goes through the firmware's file system to the
  volume the kernel was loaded from, and only if that is a USB device; a kernel
  loaded from anywhere else runs the bench and writes no file. It has no part in
  the driver or its write gate, which are not touched, and the second boot does
  not start the driver at all.
- **No endless bench.** Before the run starts, an empty `BENCH-RUN.MRK` is made on
  the stick; the second boot removes it. A boot that finds it and no report
  (variables lost, or a run that never ended) says NOT RUN, removes it and stops.
  A report of another revision in the variables is written under its own
  revision's name, and then this revision's bench runs.
- **Also kept** in the file: the lines that say something went wrong (`WRONG`,
  panic, fault, status, `nvme: shut down`, `nvme: READ-ONLY`), and the number of
  console bytes dropped when two cores printed at once. "Wrote only inside the
  gate's window" is said only when a gate line was seen.
- **No partial files.** The firmware's variables can be written only while the
  kernel runs on one core, which it does only after every program has ended, so a
  run that hangs leaves no file: only the screen. The file is one write at the end.
- **If it cannot be saved** (too little variable storage, say) the report is
  shown page after page, with the words NOT SAVED, to photograph; if the stick
  cannot take the file, NOT written, likewise.
- **The screen** is the kernel's text path, not the scrolling `console` program
  (docs/terminal.md): that program runs only in the `shell` build and gets what is
  sent to its own endpoint, while the bench's programs print through the kernel.
  The paged report after the run, and the file, are what keep the figures.
- Under QEMU the matrix line `x86-nvme-bench` (with a writable variable store)
  checks that the report the kernel saves holds every figure line and the gate
  line; `python3 scripts/test-laptop-stick.py <image> --nvme-bench` runs the
  cases `normal` (restart through `BootNext`, the file, the marker, a third boot
  that runs the bench again), `write-fails` (a write-protected stick: stops,
  keeps the variable, a writable boot then writes it), `variables-lost` (no
  second bench by itself), `stale` (with `--other-image`, a stick of another
  revision) and `not-usb` (NOT SAVED, no restart), each reading the file back from
  the stick image and checking that the drive is unchanged outside the window.
  Not tested under QEMU: a variable store too small for the report (OVMF will not
  start with a store of another size) (image: the matrix's `bench` kernel under
  `target/nvme-bench`, `NACRE_STORAGE_BENCH_REV=matrix`, made a stick by
  `make_stick`).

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
