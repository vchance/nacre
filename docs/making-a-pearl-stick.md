# Making a Pearl stick

Status: step 1 of `design-pearl-sticks.md` (stage PS1). The program is
`nacre-fs mkstick`. It runs on another computer (Linux or macOS; on Windows it
makes an image file only), never on Nacre.

    nacre-fs mkstick /dev/sdb --device --boot-file BOOTX64.EFI [--config-file NACRE.CFG]
    nacre-fs mkstick stick.img --size-mib 2048 --boot-file BOOTX64.EFI

A stick it makes is a GPT with a boot partition (FAT32, `EFI/BOOT/BOOTX64.EFI`,
64 MiB; at least 258 MiB on a stick with 4096-byte blocks, which FAT32 needs) and
a Pearl partition named `PEARL` (what is left, up to 16 GiB) that holds a
formatted pool with its first checkpoint. `--pearl-dir DIR` puts the files of
`DIR` into the pool in one transaction (the wasm runner and translator, design
4.1). `--no-history` makes a pool that keeps none.

## What it asks, what it refuses

For a device it prints the device, its size, and what it holds (each partition,
each FAT volume's label and how many names are at its top), says that everything
on it will be erased, and asks for one typed line: the device's name, its size as
shown, and the word `ERASE`, for example `sdb 59.6 GiB ERASE`. Anything else ends
it with nothing written. A device is opened once, exclusively; after the line is
typed it is looked at again through that handle, and if it is not what was shown
the program stops with nothing written.

It refuses, each of them tested on image files:

- a device that is not known to be removable and external, or that has anything
  mounted or in use. A system disk or an internal disk is never written;
- a stick with an EFI system partition, or with an `EFI` folder or `NACRE.CFG` at
  the top of a FAT volume. There is no override. Such a stick is one a computer
  boots from, and that includes a Pearl stick this program made: to remake one,
  erase it first with the system's own disk tool (Disk Utility on macOS, Disk
  Management or `diskpart clean` on Windows, `wipefs -a` or GParted on Linux),
  then run the program again;
- a stick whose table or FAT volume cannot be read, or that has an extended
  partition, whose contents it could not show;
- a boot partition too small for FAT32, a Pearl partition of less than a
  mebibyte, a disk too small, a block size other than 512 or 4096;
- an image file that exists, unless `--overwrite` (which lifts nothing for a
  device), and a line that is not the one asked for.

## The order of writing

A stick pulled out half way must not look finished. The first and last mebibyte
(old tables, boot sectors, pool labels) are zeroed; then the boot volume and the
pool are written and flushed; then the GPT's arrays, the backup header, the
primary header, and the protective MBR last, and flushed. Then everything is read
back: the table, the boot volume byte for byte, the boot file, and the pool
(`check`). "Finished" is said only after that. Until the MBR is written a
computer sees no partition table.

## What is not done here

Nothing is written by Nacre. No stick is made by this program without a person at
a keyboard typing the line. Probes of the system (`/sys/block`, `/proc/mounts`,
`diskutil`, `mount`) only take a stick to be removable when they say so; one that
cannot be told counts as not removable.
