# Making a Pearl stick

Status: step 1 of `design-pearl-sticks.md` (stage PS1). The program is
`nacre-fs mkstick`. It runs on another computer (Linux or macOS for a device; an
image file anywhere), never on Nacre.

    nacre-fs mkstick /dev/sdb --device --boot-file BOOTX64.EFI [--config-file NACRE.CFG]
    nacre-fs mkstick /dev/disk4 --device --boot-file BOOTX64.EFI     (macOS: the raw disk /dev/rdisk4 is opened)
    nacre-fs mkstick stick.img --size-mib 2048 --boot-file BOOTX64.EFI

A stick it makes is a GPT with a boot partition (FAT32, `EFI/BOOT/BOOTX64.EFI`,
64 MiB; at least 258 MiB on a stick with 4096-byte blocks, which FAT32 needs; at
most 512 MiB) and a Pearl partition named `PEARL` (what is left, up to 16 GiB)
that holds a formatted pool with its first checkpoint. `--pearl-dir DIR` puts the
files of `DIR` into the pool in one transaction (the wasm runner and translator,
design 4.1). `--no-history` makes a pool that keeps none.

## What it asks, what it refuses

For a device it prints the device, its size, and what it holds (each partition,
each FAT volume's label and how many names are at its top), says that everything
on it will be erased, and asks for one typed line: the device's name, its size as
shown, and the word `ERASE`, for example `sdb 59.6 GiB ERASE`. The line must be
typed at a terminal: a piped line is refused. Anything else ends it with nothing
written. A device is opened once, exclusively (`O_EXCL` on Linux, `O_EXLOCK` on
macOS); after the line is typed the system is asked again and the disk is looked
at again through that handle, and if it is not what was shown the program stops
with nothing written. The path is resolved once, and the probe, the name shown and
the open are all of that one path.

What a path **is** decides, never the option. Without `--device` only an ordinary
file is taken: a device (or a link to one) is refused, so is a folder or a pipe.
With `--device` only a disk device is taken. It refuses, each of them tested:

- a device that is not removable **and** attached by USB, or that has anything
  mounted or in use. A system disk or an internal disk is never written. What the
  system does not say clearly counts as no: a file that cannot be read, a program
  that fails, a disk with an APFS container (its volumes are mounted from another
  disk, so "not mounted" cannot be told). Linux looks at
  `/sys/block/<disk>/removable`, whether `/sys/block/<disk>/device` leads through a
  `usbN` folder, and `/proc/mounts`. macOS looks at `diskutil info` (a whole disk,
  external, USB, removable media), `diskutil list` and `mount`. An external SSD in
  a USB case is refused (it is not removable media);
- a stick with an EFI system partition, or with an `EFI` folder or `NACRE.CFG` at
  the top of a FAT volume. There is no override. Such a stick is one a computer
  boots from, and that includes a Pearl stick this program made: to remake one,
  erase it first with the system's own disk tool (on Linux `wipefs -a` or GParted,
  on macOS `diskutil eraseDisk MS-DOS X MBR diskN`, on Windows Disk Management or
  `diskpart clean`), then run the program again;
- a stick whose table or FAT volume cannot be read (including a FAT root folder
  that does not read), that has an extended partition, or whose FAT-type partition
  has no FAT boot sector, whose contents it could not show;
- a boot partition too small or too large for FAT32 of this tool, a Pearl
  partition of less than a mebibyte, a disk too small, a block size other than 512
  or 4096, a folder for the pool that cannot be put in (found before anything is
  written);
- an image file that exists, unless `--overwrite` (which lifts nothing for a
  device), and a line that is not the one asked for.

Names and labels from the stick are shown with control characters replaced.

## The order of writing

A stick pulled out half way must not look finished. The first and last mebibyte
(old tables, boot sectors, pool labels) are zeroed; then the boot volume and the
pool are written and flushed; then the GPT's arrays and headers **without** the
protective MBR, flushed, and everything read back and compared: the table, the
boot volume byte for byte, the pool (`check` and its identifier). Only then the
protective MBR, flushed, read back, and the table, the boot partition and the boot
file read once more. "Finished" is said only after that. A computer sees no GPT
disk until the MBR is there, and a failed read-back leaves none.

The read-back is from the disk and not the system's cache: on Linux the device's
cached pages are dropped first (`blockdev --flushbufs`, and a failure of it is a
failure), on macOS the raw disk has no cache of the system. What it does not prove: that a stick
that lies about its size or remaps blocks keeps them; the files put in with
`--pearl-dir` are not compared with the host's.

### What is not assured on macOS

On macOS the program cannot ask the stick to empty its own write cache: that call
(`DKIOCSYNCHRONIZE`) needs `unsafe`, which this crate does not have, and the raw disk does not
take the flush of a file (only that one answer, "not supported", passes; any other error
fails the make). So "flushed" above holds on Linux as far as the stick obeys a flush, and **not
on macOS**. There, when the make is done the program looks at the disk again (it must be the
one confirmed: size, block size, removable, USB) and has the system eject exactly that disk
(`diskutil eject /dev/diskN`), which empties the cache and keeps macOS from mounting the new
boot volume and writing files of its own to it. It says "Ejected: finished, you can pull it
out" only if that worked; otherwise it says "written and read back" and "NOT ejected", and the
stick is to be ejected before it is pulled out. **A stick pulled before that word may hold the
protective MBR and have lost earlier blocks**, even after the read-back. The same goes for a
stick that macOS mounted before the program ended: it may have written its own files on the boot
volume, so "read back" is true of the moment before only.

A disk that the system says is busy is refused before anything is written, with words that say
so (eject it the way Finder or Disk Utility does, or unmount it, and start again).

## What is tested, and where

Everything above is tested on image files and on pure decisions (`fs/tests/stick.rs`),
including an interrupted run cut after many different numbers of writes. The
program is also run on a virtual disk of a hosted runner, a loop device on Linux
and an attached raw disk image on macOS (`fs/tests/stick_device.rs`, the daily job
`stick-device`): there the released program refuses the disk as it is (it is not
USB), and with the system's answer about USB and removability put in by the test
it makes it, reads it back, and refuses to make it again. Its table and boot
partition are also read by `sfdisk --verify` and `fsck.fat -n`. The answer about
USB is a separate function (`refuse`), and the program has no option that skips it.
No run on a real stick is made without the owner.

## Which systems, and what has not run

The daily job `stick-device` runs on GitHub's `ubuntu-latest` and `macos-latest`
images as they are on the day of the run (neither is pinned; the job prints
nothing of the version, and what they were is in the run's own log). The program
uses `/sys/block`, `/proc/mounts`, `blockdev`, `diskutil` and `mount` as the
systems have had them for years, and it has been run on no other version. It has
not run on any real stick or real disk, by anyone: every run so far is an image
file, a loop device or an attached disk image on a runner.

## The first real stick: a list (text only; nothing of it has been done)

Nothing here is built for or written to a real stick until the owner says so, for that stick. The list is what the run would be.

**Which build.** `full-pearl` (`cargo build -p kernel --release --target x86_64-unknown-uefi --features full-pearl`), and no other: not `full`, not a test
kernel (`full-pearl-crash` and the rest are refused by the image checks: `check_pearl_image` in `scripts/laptop-stick.py` asks for the write mark exactly
once and for none of the test hooks). Its `usbdisk` may write inside an existing Pearl pool and nothing else: no FAT stick writer, no make program, no table
writer. The image check is not yet behind a command of `laptop-stick.py`, so wiring it is a step of its own.

**What the computer needs.** In `full-pearl` a file goes to a Pearl stick **only from the computer's own Nacre pool** (`copy` from one stick to another is
refused: "a file goes to a Pearl stick from the pool: copy it to the pool first"), and `full` cannot write that pool. So the computer must have a Nacre pool
that this build reads, with the files to copy already in it, put there on the host or by a build that writes the pool: one of about 2 MiB, and two different
contents of one name for the replace. A computer with no such pool cannot run this list; which commands could be tried without one has not been read out
and is not part of it.

**What is written where.** A spare stick with nothing on it that matters (the program erases it). `nacre-fs mkstick DEVICE --device --boot-file <the
full-pearl kernel.efi> --pearl-dir DIR`: the boot partition (FAT32, `EFI/BOOT/BOOTX64.EFI`) and the Pearl partition with a formatted pool that holds `DIR`
(files to read back, and the ones to be replaced by the copies). Only the stick is written; the computer's own drives are not opened. The program shows the
device and asks for the typed line. Take a copy of the stick (`dd`, both partitions unmounted) before the first boot, and one straight after it is made.

**On Nacre, in this order.** Boot from the stick. `volumes` shows the Pearl partition as writable (or says why it is read only). Copy a small file and a
folder from the pool; copy a file over one of the same name (the replace); remove one; `eject NAME` and wait for "safe to remove"; then pull. Plug it in
again and read it. Repeat the eject and the pull a few times, and once pull it without `eject`, between two commands. The boot stick is also the stick under
test here: that Nacre goes on after its boot stick is pulled is not shown (design 4 marks it a guess), so the first run may use a second stick for the test.

**On the host afterwards.** Unmount everything, copy the stick again (`dd`) and compare with the copy taken before the first boot: outside the Pearl
partition nothing is as it was but what the computer that looks at it wrote (a FAT volume may be mounted and written by the system that reads it: compare
those two copies, not the stick with what `mkstick` wrote). `nacre-fs check` of the Pearl partition is clean; `nacre-fs ls` and `nacre-fs cat` show every
file whole, the old content or the new, and every file that was said "copied" or that `eject` called safe is there, whole, the new one.

**What is still unproven on real hardware.** The boots show all of this on QEMU only. Not shown on any real stick:
- **The cache flush of cheap sticks.** The file service is told a write is durable only after `SYNCHRONIZE CACHE` passed; a stick or a USB-to-SATA bridge that
  says it did and did not is not caught by any test here (design 6, the table of what is assumed of a stick). A pull right after "safe to remove" is the best
  that can be done, and it can only find a fault: a clean result does not show that the flush is honest.
- **A USB3 stick coming back on the other side of the port after an eject.** After `eject` the port stays off until a new connection after it has been empty;
  QEMU's stick comes back when it is added again, and a real one may re-enumerate at once, on another speed or port, or not at all until it is unplugged.
- **Going on after the boot stick is pulled** (design 4): no boot in the matrix does it.
- Timings: QEMU throttles the stick to a fixed rate and takes a copy of 2 MiB about ten seconds; a real stick is faster or slower, and the moments of a pull
  against a checkpoint are not those of the boots.
- What a stick does on losing power in the middle of a write (internal remapping, a write that is half done in a block): the checkpoint's order (flush, root,
  flush) is meant for that, and is shown on the images only by pulls.
