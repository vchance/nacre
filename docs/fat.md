# FAT32: the EFI system partition, and sticks

Status: **accepted**, 2026-12-18, for the EFI system partition; reading block
by block, partition tables and the order of writes are stage U7 of the USB
design (`docs/design-usb.md` 7.2), built 2026-12-25. The program `esp` is the
crate's one client so far. It is embedded only in the kernel built with the
`block` feature.

`docs/filesystem.md` 17.1: firmware boots from a FAT partition, and so
does the Pi, so that partition stays FAT. It holds the loader, the
kernel, the root task, and the boot set. The system's own volumes are
not FAT.

## The device

`nacre-fat` works over a trait: read blocks, write blocks, flush. Blocks are
512 to 4096 bytes, and one call moves at most 64 KiB. A write may stay in a
cache, and be written in any order, until the flush returns. The volume is
never held in memory: the crate keeps 4 KiB of the FAT, and while it works
on a file, lists of cluster numbers, a sector of a directory and one
transfer's bytes.

## What is read

- **Where.** A volume on the whole disk (no table), in a primary partition of
  an MBR, or in a GPT partition (`nacre-gpt`: both headers must agree). The
  partition type is not trusted: each partition's first sector says what is
  there. Partitions that overlap or leave the disk refuse the whole table.
  Logical partitions of an extended partition are not looked at.
- **What.** FAT32 with sectors of 512 to 4096 bytes (no smaller than the
  device's block), any cluster size, one or two FATs, mirrored or with one in
  use. FAT12, FAT16, exFAT and NTFS are refused by name.
- **The backup boot sector** (sector 6) is used only when the first has lost
  its signature, and the volume is then read only: a backup left over from
  before another format must not be written through.
- **Names** are 8.3, letters and digits. Long names are not read; a file that
  has one is found by its short name.

## Writing a file

`Volume::install` writes one file, new or in place of another. The parent
directory must exist. A full directory grows by a cluster, up to the 65536
entries FAT allows. A directory is not replaced, nor is a file marked
read-only. Directories are not made.

Everything is looked up and checked before the first write. Then:

| Step | Written | Then |
|---|---|---|
| 0 | FSInfo's free count as unknown; the FAT's clean flag cleared | |
| 1 | The data, into free clusters. A directory's new cluster, or the end mark after the new entry | flush |
| 2 | The new clusters' FAT entries, every copy in use | flush |
| 3 | **The commit**: the directory sector with the entry, or the FAT entry that links the directory's new cluster | flush |
| 4 | The old clusters freed | flush |
| 5 | FSInfo's free count and hint; the clean flag set | flush |

A volume that was dirty already stays dirty, and its free count stays unknown.
The boot sector is never written.

## After a power cut

The volume shows the old file or the new one, and every other file as it was.
No cluster is in two files. What can be left over:

- clusters marked used that belong to no file: the new file's before the
  commit, the old one's after it, and a directory's new cluster;
- FAT copies that differ, in those entries or in the clean flag. The first
  copy is the one read;
- a free count that says "unknown";
- the volume marked dirty, so that the next system checks it. `fsck` frees the
  lost clusters.

A volume that says it is clean has none of these. When `install` returns
without an error, the new file is on the medium. The tests cut the power at
every write of each kind of change, losing any of the writes not yet flushed
(`fat/tests/power.rs`).

**What FAT cannot promise.** The above rests on two things about the device
that nothing on the volume can check:

- **A block is written whole or not at all.** A sector torn in half can
  destroy a directory's sector, with other files' entries, or a FAT sector,
  with other files' chains. There is no journal and no checksum to tell. A
  stick with larger blocks inside than it shows can lose more than was being
  written.
- **A flush means it.** A stick that answers before the data is on its flash
  may keep the writes in any order, and then the order above is no order.

## A volume from anywhere

It is hostile input. Every number is checked, every walk is bounded, and every
write is inside the partition. A chain that loops, leaves the volume, or does
not match its file's size is refused. A file is not replaced if its clusters
are also a directory on its path, or another entry in its directory starts in
them; nor is a path walked whose directories share clusters. **Two files in
different directories that share clusters are not found**: that takes a walk
of the whole volume. Freeing one then frees the other's clusters. Such a
volume is damaged before we touch it, and the damage stays inside it.

Files up to 64 MiB are written or replaced. Free space is looked for from
FSInfo's hint, which is only a place to start.

## `esp`

`esp` reads the boot file, installs a second copy beside it, and reads both
back. It does this only on a partition of at most 256 blocks, the test
volume. A boot that does not confirm itself uses the other copy. Choosing
which name is bootable is the caller's, not this library's.

## What this note leaves out

Long names, exFAT, making directories, and writing or repairing a partition
table. `esp` calls the storage manager, which calls the driver.
