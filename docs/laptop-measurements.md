# Measuring on an x86-64 laptop

One USB stick measures one revision of the kernel on a real PC: the cases of
`docs/measurements-2026-12-19.md` (M1 to M3 of `docs/design-shootdown.md`, and
the page-in cases of `docs/design-fault-locking.md`), and M4, `invlpg` against a
CR3 reload. Written for the Lenovo 21A9 (i9-11950H, 8 cores). Secure Boot off,
a PS/2 keyboard, no serial port. **Not yet run on real hardware**: everything
below has been tried only under QEMU with OVMF.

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
