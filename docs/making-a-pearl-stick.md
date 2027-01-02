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
  `diskpart clean`), then run the program again. Those tools erase at once and do
  not ask, so the refusal is used first to be sure which disk it is: its words
  list what the disk holds. The steps are in `laptop-write-setup.md` 10, C;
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

## The first real stick: the steps (text only; nothing of it has been done)

Nothing here is built for or written to a real stick until the owner says so, for that stick. Until then this is the list, and the boots named in it are
what has been shown on QEMU.

### 0. What is used, and why

- **The kernel** is `full-pearl` (`docs/design-pearl-sticks.md` 7.1): `full` whose `usbdisk` may also write inside a Pearl pool on a USB stick, and nothing
  else. It holds no serial number and no write gate of the NVMe drive: its NVMe driver has no write command. It is built on a hosted runner by
  `scripts/laptop-stick.py --full-pearl` and refused unless `check_pearl_image` passes (the write mark exactly once, none of the FAT stick writer, the make
  program, the table writer, the NVMe write or zeroing builds, or a test's hooks).
- **The program** is `nacre-fs`, built on a hosted macOS runner (Apple silicon). The Mac runs nothing else of ours.
- **The boot**: the stick is also the stick Nacre is started from (shown by `x86-full-pearl-boot`, below).

### 1. Get the two files from the runner

    gh workflow run pearl-stick.yml --ref master          # builds both (about 15 minutes)
    gh run list --workflow=pearl-stick.yml --limit 1      # the run's number, RUN
    gh run download RUN -n pearl-stick-kernel -D pearl/kernel
    gh run download RUN -n pearl-stick-tool-macos-arm64 -D pearl/tool
    (cd pearl/kernel && shasum -a 256 -c SHA256SUMS)      # BOOTX64.EFI: OK, REVISION: OK
    (cd pearl/tool && shasum -a 256 -c SHA256SUMS)        # nacre-fs: OK
    cat pearl/kernel/REVISION pearl/tool/REVISION         # the same commit twice
    chmod +x pearl/tool/nacre-fs
    pearl/tool/nacre-fs mkstick --help | head

The kernel's `BUILD.txt` says the image check passed. Both artifacts are kept three days.

### 2. Make the stick, and look at what is shown before anything is typed

**Prepare two things first**, in the folder `pearl/`:

- `pearl/NACRE.CFG`: the options file of the laptop's earlier boot stick. Copy it from that stick's `EFI/BOOT/NACRE.CFG` **before that stick is unplugged** and
  before the spare one is put in (`cp /Volumes/STICKNAME/EFI/BOOT/NACRE.CFG pearl/NACRE.CFG`; the name is in `diskutil list`). Copy it **unchanged**: it
  worked on the earlier stick, which is the best reason to leave every line of it alone (do not trim it; the laptop's own keyboard needs no option, and a line the
  drive or the ports need would be lost). The program puts it where the kernel reads it (`x86-full-pearl-boot` shows that an option is read only from there).
- `pearl/files`: a folder whose files are put into the Pearl pool of the new stick, to be read back. Make it with `mkdir pearl/files` and
  `echo "a file of the Pearl stick" > pearl/files/hello.txt` (step 4 reads `hello.txt`), and a few small files more if wanted.

**Unplug every other external disk and stick**: the boot sticks made before, and the large external drive. Plug in only the spare stick (nothing on it
matters: it is erased). **If the Mac says "The disk you inserted was not readable by this computer" with Initialize, Ignore or Eject: choose Ignore or Eject, never
Initialize** (Initialize erases it, and is not what this program does).

**A dry run first** (nothing is written), with a spare stick that the Mac mounts when it is put in (one with a volume on it; an empty stick has nothing to
mount, and the program then rightly asks its question). Leave it mounted and run the command below; it must refuse, saying that something of the disk is
mounted or busy, and write nothing. That shows on the real Mac that the mounted test works (`mount` names the stick as `/dev/diskN...`). If it asks the
question instead, type nothing and tell the maintainers. Then unmount it (`diskutil unmountDisk /dev/diskN`) and run it for real.

    diskutil list external physical                       # the stick, as the system names it: /dev/diskN, its size, its partitions
    diskutil unmountDisk /dev/diskN                        # if anything of it is mounted
    sudo pearl/tool/nacre-fs mkstick /dev/diskN --device --boot-file pearl/kernel/BOOTX64.EFI --config-file pearl/NACRE.CFG --pearl-dir pearl/files

`pearl/NACRE.CFG` is the options file the laptop's earlier sticks use (it is put at `EFI/BOOT/NACRE.CFG`, where the kernel reads it: an earlier revision of
this program put it at the top of the boot volume, where nothing reads it). `pearl/files` is a folder of a few small files to read back.

The boot partition of the stick it makes is labelled **PEARLBOOT** (the label of a FAT volume is 11 characters at the most, upper case), so that it is not
taken on the Mac for the everyday `NACRE` stick; the Pearl partition is named `PEARL`, and the volume in it `pearl` (its label when Nacre lists it).

What the program refuses, before it shows a question: a disk that is not known to be removable, external and attached by USB (every internal disk, and any
disk the system does not say so of); one of more than 256 GiB (`DEVICE_MOST`: a large drive is somebody's drive); one with anything of it mounted or in
use; one that already holds an EFI system partition, an `EFI` folder or `NACRE.CFG` (every earlier Nacre stick); one whose table it cannot read; and
anything but a terminal (a piped line). **Then it shows**, and asks for one typed line:

    disk4: 29.8 GiB (32000000000 bytes), a removable disk attached by USB, called "SanDisk Cruzer" by the system.
    It holds:
      GPT partition 1: ...
    Everything on it will be erased. It will become: a boot partition of 64 MiB and a Pearl partition of 29.7 GiB.
    To go on, type exactly:  disk4 29.8 GiB ERASE

**Compare** the name, the size and the model with the stick in the hand (and with `diskutil list`), and with what was unplugged: if any of them is not
the spare stick, type nothing. The line has to be typed whole; anything else writes nothing. If the stick already holds a Pearl partition the program says so
(it may be somebody's files). At its end the program reads the stick back and says "written and read back", and then ejects exactly this disk. **Do not pull the stick out before it says
"Ejected: finished, you can pull it out."** (until then what the stick holds in its own cache may not be on it). If it says "NOT ejected", run the
`diskutil eject /dev/diskN` it names, and pull the stick only after that.

### 3. Copy the stick before anything boots from it

This and step 5 each copy the whole stick: the Mac needs room for two copies of its size (the stick's size is in the question of step 2) beside what it has.
Plug the large external drive in again only after step 2. If the Mac puts up the "not readable" dialog again, choose Ignore or Eject, never Initialize.

    diskutil unmountDisk /dev/diskN                        # the system mounts the boot volume when the stick is put in again
    sudo dd if=/dev/rdiskN of=pearl/before.img bs=1m       # reads only

### 4. On the laptop

The laptop's Nacre pool lies on its NVMe drive, and `full-pearl` reads it and cannot write it (shown by `x86-full-pearl-nvme`: on a drive laid out as the
laptop's, with old files in the Nacre area, the drive is sent reads and no write and no flush, and is byte for byte as it was). **A file goes to a Pearl
stick only from the pool** (a copy from one stick to another is refused, and this build cannot put a new file into the pool), so the files to copy are
files the pool already has. `files` lists them with their sizes; pick one of about 2 MiB or more, and two others of different contents for the replace.

Boot from the stick. At the shell:

    volumes                              # the pool (read only) and the stick: "PEARL-XXXX  Pearl, USB stick  read and write"; a stick that says "read-only: ..." is not to be written to, and the reason follows
    files PEARL-XXXX:                    # what mkstick put in: hello.txt and the others
    show PEARL-XXXX:hello.txt            # read
    files                                # the pool's files, and their sizes: pick BIG, and A and B
    copy BIG PEARL-XXXX:t1.bin           # said "was last written by another start": it is written to now
    folder PEARL-XXXX:made               # a folder
    copy A PEARL-XXXX:t2.bin             # then the replace:
    copy B PEARL-XXXX:t2.bin             # a file of another content over it
    copy A PEARL-XXXX:t3.bin
    remove PEARL-XXXX:t3.bin             # a file removed
    files PEARL-XXXX:                    # everything that was copied is there
    eject PEARL-XXXX                     # wait for: "safe to remove PEARL-XXXX"

Then pull the stick out. **It is the stick Nacre started from**: the shell goes on (shown by `x86-full-pearl-boot`, below): `volumes` lists the pool only,
`files` answers, `show` and `write` in the pool work (on the laptop the pool takes no writes: the answer is "takes no writes"). Wait a few seconds, plug it in
again, and `volumes` lists it (again as a Pearl stick, with what it holds): `files PEARL-XXXX:`, `show` of what was written, the sizes
in it. Then `off` (the stick is put away first, then "safe to power off") and
pull the stick. Once, in a second run, pull it **without** `eject`, between two commands, with nothing being copied.

### 5. On the Mac afterwards

Nothing of the stick is mounted or written by these commands. Unmount the boot volume the system mounts, then read the whole stick:

    diskutil unmountDisk /dev/diskN
    sudo dd if=/dev/rdiskN of=pearl/after.img bs=1m
    pearl/tool/nacre-fs check pearl/after.img            # the Pearl partition of a whole-disk copy is read: clean, no errors
    pearl/tool/nacre-fs ls pearl/after.img
    pearl/tool/nacre-fs cat pearl/after.img t1.bin | wc -c           # the size `files` showed for BIG on the laptop
    cmp <(head -c 68157440 pearl/before.img) <(head -c 68157440 pearl/after.img)    # the table and the boot partition (1 MiB and 64 MiB: 65 MiB)
    cmp <(tail -c 1048576 pearl/before.img) <(tail -c 1048576 pearl/after.img)    # and the last mebibyte (the second table)

If the two copies differ in the first 65 MiB, that is not yet a fault of Nacre: the Mac may have written the boot volume between the stick being put
in and the unmount, so that a difference is looked at with the files of the boot volume (`EFI/BOOT/BOOTX64.EFI` must be the kernel of step 1, by `shasum`), not taken as
the program's. Every file that was said "copied" and the ones `eject` called safe are there, **whole**, with the content they were copied with; `t2.bin` is A's or B's
whole (B's, if its copy said "copied"). If the Mac mounts the stick between 4 and 5 the boot volume may be written by the Mac (`.fseventsd`, `.Spotlight`):
compare the copies taken with nothing mounted, as above.

### 6. What is still unproven on real hardware

The boots show all of this on QEMU only. Not shown on any real stick, and what would show it:
- **The cache flush of cheap sticks.** The file service is told a write is durable only after `SYNCHRONIZE CACHE` passed; a stick or a USB-to-SATA bridge
  that says it did and did not is not caught by any test here (design 6, the table of what is assumed of a stick). A pull right after "safe to remove" (step 4,
  and the second run) is the best that can be done, and it can only find a fault: a clean result does not show that the flush is honest.
- **A USB3 stick coming back on the other side of the port after an eject.** After `eject` the port stays off until a new connection after it has been
  empty; QEMU's stick comes back when it is added again, and a real one may re-enumerate at once, on another speed or port, or not at all until it is
  unplugged.
- **The program's own probe on a real stick.** The hosted macOS runner has only a virtual disk, which is not USB: the program refuses it (the workflow checks
  that), and the rest of it runs there with the system's answer put in by the test. `diskutil info` on a real USB stick (`Device Location: External`,
  `Protocol: USB`, `Removable Media: Removable`) is what the refusal reads, and a stick that says `Fixed` is refused (safe, and a reason to use another).
- **Timings.** QEMU throttles the stick to a fixed rate, and a copy of 2 MiB takes about ten seconds there.
- **What a stick does on losing power in the middle of a write** (internal remapping, a write that is half done in a block): the checkpoint's order (flush,
  root, flush) is meant for that, and is shown on the images only by pulls.
- **The firmware of the laptop**: that it starts from this stick (UEFI, the boot partition's `EFI/BOOT/BOOTX64.EFI`, Secure Boot off) is the laptop's own
  earlier sticks' way; this stick is made the same way.
