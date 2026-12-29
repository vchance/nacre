# Measuring on an x86-64 laptop

One USB stick measures one revision of the kernel on a real PC: the cases of
`docs/measurements-2026-12-19.md` (M1 to M3 of `docs/design-shootdown.md`, and
the page-in cases of `docs/design-fault-locking.md`), and M4, `invlpg` against a
CR3 reload. Written for the Lenovo 21A9 (i9-11950H, 8 cores). Secure Boot off,
a PS/2 keyboard, no serial port. It has run there since 2026-12-20
(`docs/laptop-results.md`).

## Build (on the Mac)

    python3 scripts/laptop-stick.py <revision>

`<revision>` is the kernel to measure; the measuring code is added to a private
copy of it if it has none. For a before and after pair, run it twice:

    python3 scripts/laptop-stick.py 5721fb8      # before fault locking
    python3 scripts/laptop-stick.py <after>      # with it

Each run leaves a folder `target/laptop/<rev>/EFI`. **Copy that `EFI` folder to
the top of a FAT32 USB stick** (no other tool is needed, and nothing on the Mac
writes a raw device). Two sticks, or one stick rewritten between the two, both
work: each result file is named after its revision. There is also a whole-disk
image, `target/laptop/nacre-bench-<rev>.img`, for those who prefer to write one.

## On the laptop

1. Plug in the charger. Close the lid on nothing: leave it open, on a hard
   surface. Secure Boot off (save the BitLocker recovery key first; see
   `docs/hardware.md`).
2. Power on, F12, pick the USB stick.
3. Wait. It prints `bench: round 1 of 5` and lines of cases, for a few minutes.
   Do not touch it.
4. The report appears, page after page, 20 s each. It ends with
   `SAVED in firmware memory`. **Press Enter.** The laptop restarts.
5. **Press F12 and pick the stick again** (it would otherwise start Windows).
6. It says `written: BENCH-<rev>.TXT`. Hold the power button, take the stick
   out. That file is the result: send it.

For the next revision, do the same with its stick. Best is to alternate a few
times (before, after, before, after): a second run on a stick makes
`BENCH-<rev>-2.TXT`, up to nine.

### If it goes otherwise

- **`NOT SAVED (...)`** on the report pages: the firmware's variables could not
  be used. Photograph every page (any key stops the turning; Space goes on).
  Seen on 2026-12-25 as `too little free variable storage`: that laptop had 82 of
  245 KiB free, which a report of every round no longer fitted with the 64 KiB
  that are always left.
- **`NOT written: ...`** at the second boot: the reason is given. It measures
  again after 30 s. Check that the stick is FAT32 and not write-protected.
- Restarted into Windows after Enter: nothing is lost. Restart and pick the
  stick; it writes the file then.
- Nothing for more than 10 minutes, or a `panic` or `fault:` screen: photograph
  it and hold the power button. That run has no report.

## What it writes, and what it does not

**The laptop's internal disk is never written.** The measuring kernel contains
no disk driver: the only program it starts is `scale`, which is given no
device. The file is written by the firmware's own FAT driver, on the one volume
belonging to the device the firmware says the kernel was loaded from, and only
if that device is reached over USB (`kernel/src/arch/x86_64/laptop/store.rs`).
No other disk is looked up. Tested under OVMF: the same image booted from a
SATA disk refuses to write.

**The firmware's flash is written**: up to 12 variables of at most 1 KiB, under
a GUID of Nacre's own, deleted once the file is on the stick. It saves only if
the store would keep 64 KiB beyond twice the report free. No boot entry,
boot order or Secure Boot variable is touched.

Not verified, for want of the machine:

- that this laptop's firmware accepts `SetVariable` and `ResetSystem` from a
  kernel that never calls `SetVirtualAddressMap` and has reused boot-services
  memory (some firmware wrongly touches it);
- that its runtime regions all lie below 4 GiB (if not, it says `NOT SAVED`);
- BitLocker: a variable of another vendor's GUID is not expected to change what
  the TPM measures, but this has not been tried. Turning Secure Boot off can by
  itself make Windows ask for the recovery key: have it at hand.

If the file is never collected the variables stay, harmlessly; booting any
measuring stick again collects and deletes them.

## Reading the report

Cores are counted as physical cores: one thread of each runs, its sibling is
halted in the kernel. Figures are medians over 5 rounds with the least and most;
`x1` is each core's rate against one core's. `ns each` is the wait of one
shootdown, `wait%` that wait against exclusive hold time, `pg%` the share of
fault, region and reply holds. `MHz` is core 0's effective clock during the case
(0 where the CPU does not say). M4 gives, in cycles of the time stamp counter,
the flush and the pass over W pages after it. The `raw:` lines in the file have
every round.

A report marked `UNDER A HYPERVISOR OR EMULATOR` is not a result and must not
be recorded as one.

## Testing the stick without the laptop

    python3 scripts/test-laptop-stick.py target/laptop/nacre-bench-<rev>.img
    python3 scripts/test-laptop-stick.py target/laptop/nacre-bench-<rev>.img --not-usb

The first goes the whole way under QEMU (8 processors as 4 cores of 2 threads):
report saved, restart, file written, file checked. The second checks that
nothing is written when the image did not come from USB.

## The hardware report stick

A second kind of stick measures nothing and only looks
(`docs/design-nvme.md` section 7). On the Mac:

    python3 scripts/laptop-stick.py --hardware-report <revision>

and copy `target/laptop/hwreport-<rev>/EFI` to the top of a FAT32 stick. On the
laptop, do the Windows checks of section 7 first, then boot the stick once
(F12). It shows a summary and says `written: HWREPORT-<rev>.TXT`. Hold the
power button and take the stick out. There is no second boot.

The kernel does this at its entry point, with the firmware still running the
machine: it does not leave boot services, take over the IOMMU, start a
program or write a firmware variable. It reads the ACPI tables, configuration
space and the IOMMU's capability registers. It writes no configuration or
device register (so no BAR is sized), sends nothing to any storage device, and
writes one file, on the USB device it was loaded from
(`kernel/src/arch/x86_64/{hwreport,usbfile}.rs`). The firmware itself talks to
the disks while it boots, as it does for any stick.

If it says `NOT written`, the reason is given and the whole report is shown,
page after page, to photograph. Not verified, for want of the machine: that
this firmware maps configuration space and the IOMMU's registers for a UEFI
program. If it does not, the screen stops at `reading ...`; nothing was
written, so hold the power button.

The report cannot give a drive's serial number, which takes a command to the
drive. A later read-only boot of the `nvme` driver prints it.

Tested under QEMU only:

    python3 scripts/test-laptop-stick.py target/laptop/nacre-hwreport-<rev>.img --hardware-report

## The NVMe report stick (read-only)

The first Nacre code to touch the laptop's internal drive, which holds Windows
under BitLocker (`docs/design-nvme.md` N5). It identifies the drive, reads 34
blocks of it and writes one file on the stick. On the Mac, after the commit to
build is the one reviewed:

    python3 scripts/laptop-stick.py --nvme-report <revision>

and copy `target/laptop/nvmereport-<rev>/EFI` to the top of a FAT32 stick. Boot
it on the laptop (F12). Like the measuring stick it takes **two boots**: the
first runs the driver and, when it ended, saves the report in the firmware's
variables (a few KiB under a GUID of Nacre's own, as in "What it writes"
above), shows it page by page, and restarts by itself. Boot the stick again:
the firmware's file system writes `NVMEREPORT-<rev>.TXT`, the variables are
deleted and the screen says `written: ...`. Hold the power button and take the
stick out.

**The build that saves in one start** (`docs/design-usb.md` 10.8) needs no firmware variable, and is the one to use
where `nvme-report` ends in `NOT SAVED`:

    python3 scripts/laptop-stick.py --nvme-save <revision>

Copy `target/laptop/nvmesave-<rev>/EFI` to the top of a FAT32 stick, make an empty file `NACRE.RPT` there, and start the
laptop from it once. It reads the drive as below, with the same read-only driver, looks at the sticks, and writes
`NVMEREP.TXT` (then `NVMEREP1.TXT`, ...) to the one stick with `NACRE.RPT`. The last line, and the line under every page,
begins `nvmesave: SAVED as ...`, or says why not. Hold the power button and take the stick out.

**What it reads.** The kernel hands the one NVMe function the IOMMU rule allows
(K1, K2: behind a root port, alone in its group) to the `nvme` program in its
report mode, which is the only program in the image. The program sends
Identify (controller, namespace list, namespace), creates one I/O queue pair
and sends **Read** of LBA 0 to 33 (34 blocks, `nacre_nvme::report::BLOCK_CAP`),
and then of the ranges that the partition table found there names, and only
those (`report::plan`): the backup GPT (the last 33 blocks), 64 blocks just
before and just after each partition of the Nacre type, and each Windows
recovery partition, EFI system partition and reserved partition whole (a larger
one than 8 GiB is named and not read). It
plans them only from a primary table whose CRCs are right; otherwise it reads
the backup GPT alone. Reading is counted: every read asks the budget, which the
plan raised by exactly what it names, and the report says `blocks read: N of at
most N`. Each range has a `sha256 of ...` line, so that two reports of the
drive, before and after anything that may write to it, can be compared line by
line (`docs/laptop-write-setup.md`, section 7; `laptop-stick.py --compare`).
The line `run:`, the nanoseconds since the start, tells two runs of one build
apart. Last, the **depth probe**
(`docs/design-s4-queue-depth.md`, section 11) reads the first 128 MiB of the
Nacre partition many times over, with 1 to 16 reads in flight, to time them:
about 2 GiB of reads, counted in the same budget. Nothing else on the drive
is read.

**What it will never do.**

- Write to the drive in any way. The image holds the driver of the default
  build, in which no Write opcode, or any other opcode but Read and Flush,
  exists to be admitted (`gate::permit`, unchanged; the host test
  `the_read_only_build_admits_only_read_and_flush` tries every opcode). The
  report mode sends no Flush either. `scripts/laptop-stick.py --nvme-report`
  refuses to build with `nvme-write` or with the gate's `NACRE_NVME_*`
  variables, and refuses a kernel image that does not contain the read-only
  driver's build line exactly once or contains the write build's. The kernel
  gives `compile_error!` for `nvme-report` with `nvme-write`.
- Run a storage manager, a file system or the other programs: the root task
  starts the driver alone (`nvme_report` in `user/src/bin/root.rs`).
- Write anywhere but one new file in the root of the volume it was loaded from,
  and only if that device's path has a USB node (`usbfile`). **A kernel that
  was not loaded from USB stops at its entry point**, before PCI is looked at,
  and says `NOT RUN` on the screen again and again.
- Write a report of a run in which the drive was not handed out or would not
  be confined: that is shown on the screen (`NOT WRITTEN`), page after page,
  and nothing is saved, so nothing is written.

**If something goes wrong** (the controller does not become ready, a timeout,
a command fails, the cap is reached early) the driver stops, says why in a
`status: STOPPED` line, disables the controller again (`CC.EN` cleared, wait
for `CSTS.RDY` to drop; the driver's other register writes are its bring-up
and doorbells, and nothing it sends is a write to the drive's blocks), and
what was gathered is written. After the first register access the report always says whether the
reset finished (`controller reset: done` or `FAILED`).

**Reading the file.** One section of the kernel's own lines about PCI
functions and the IOMMU (the verdict: `behind a bridge: may be handed out`,
`handed out, confined`), then the drive's:

| line | what it is |
|---|---|
| `driver build: read-only` | the build; if this says `write`, stop |
| `controller version`, `CAP` | `VS` and the capability register, decoded |
| `model`, `serial number`, `firmware` | Identify Controller |
| `controller:` and `namespace 1:` | namespace count, cache, largest transfer, size |
| `mbr:` | the protective MBR (type `0xee`) |
| `gpt:` | the header (both checksums are checked: `ok` or `WRONG`) and each partition: type GUID and its name, id, first and last LBA, attributes, name |
| `sha256 of LBA 0 to 33` | the hash of the 34 blocks as read; it fixes what the disk held, and two runs on an unchanged disk give the same |
| `blocks read: 34 of at most 34` | the cap, and what was used |
| `depth probe:` | MiB/s and reads/s at 1, 2, 4, 8, 16 and again 1 reads in flight (after a pass that is not timed), for 64 KiB and 4 KiB reads, in order and scattered; and how many of a pass's reads were all zero (a drive may answer for blocks never written without reading its flash) |
| `controller reset:` | the driver's last act |
| `status: complete` | or `STOPPED: <why>`, or `nothing written: <why>` |

The serial number is the drive's own and the file is not anonymous.

**Not verified, for want of the machine**: that this firmware's `SetVariable`
and `ResetSystem` behave as under OVMF (the measuring stick's caveats above
apply as they are); that the drive becomes ready and answers Identify when
reached through the IOMMU unit 2 as K1/K2 set it up (QEMU's VT-d is not
Intel's); that disabling the controller leaves it as Windows expects (it
re-initializes it at boot; a power cut without a shutdown notification may
add one to the drive's unsafe-shutdown count, which is not data); that a
drive with 4 KiB blocks, metadata, or a GPT entry array past LBA 33 reports
anything but what is printed here (tested on the host and under QEMU with 512
bytes only); and BitLocker's reaction to a changed boot chain (the stick
changes nothing on the disk, but Secure Boot off may make Windows ask for the
recovery key).

Tested under QEMU (OVMF, intel-iommu, a Windows-like GPT disk behind a
`pcie-root-port`), each also run by CI:

    python3 scripts/test-laptop-stick.py target/laptop/nacre-nvmereport-<rev>.img --nvme-report
    ... --nvme-report --not-usb      # nothing written, drive not looked at
    ... --nvme-report --no-iommu     # not handed out: shown, nothing saved or written

The first checks the file's fields against the disk image (the hash included)
and that the disk image is byte for byte what it was.
