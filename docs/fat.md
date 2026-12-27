# FAT32: the EFI system partition, and sticks

Status: **accepted**, 2026-12-18, for the EFI system partition; reading block
by block, partition tables and the order of writes are stage U7 of the USB
design (`docs/design-usb.md` 7.2), built 2026-12-25. The program `esp` is
embedded only in the kernel built with the `block` feature; `usbfat`
(`docs/design-usb.md` 7.5), which only ever uses `create`, only in the
`usb-write` builds.

`docs/filesystem.md` 17.1: firmware boots from a FAT partition, and so
does the Pi, so that partition stays FAT. It holds the loader, the
kernel, the root task, and the boot set. The system's own volumes are
not FAT.

## The device

`nacre-fat` works over a trait: read blocks, write blocks, flush. Blocks are
512 to 4096 bytes, and one call moves at most 64 KiB. A write may stay in a
cache, and be written in any order, until the flush returns. The volume is
never held in memory. The crate keeps 4 KiB of each FAT copy (64 KiB while it
looks for free space). While it changes a file it also holds lists of cluster
numbers, at most 4 bytes for each cluster of the old file and of the new one
and 8 for each FAT entry written, one sector, and one transfer's bytes: under
3 MiB at the largest file of the smallest clusters.

`read` returns a whole file. `open_file` instead follows the file's chain once,
checks it against the size, and keeps it (at most 512 KiB, for a file of at most
64 MiB); `read_at` then reads from an offset, one run of clusters that lie
together and at most one transfer at a time, in one call to the device. `list`
gives the files and folders of any folder a piece at a time, from a place on:
the place is an entry's number, and no chain or list is kept between pieces.
One `list` reads at most 256 sectors of the folder, up to a transfer at a time
where its clusters lie together, so a piece may be short or empty and still say
where to go on; only the absence of that place says the folder has ended. A file
opened is good only until the volume is changed.

## What is read

- **Where.** A volume on the whole disk (no table), in a primary partition of
  an MBR, or in a GPT partition (`nacre-gpt`: both headers must agree). The
  partition type is not trusted: each partition's first sector says what is
  there. Partitions that overlap or leave the disk refuse the whole table.
  Logical partitions of an extended partition are not looked at.
- **A first sector that is both** a volume's boot sector and a plausible
  partition table (status bytes 0 or 0x80, an entry with a type and a length)
  is refused as ambiguous. A stick formatted whole and partitioned later can
  look so, and writing through the old volume would destroy the new one.
  So is a volume at block 0 whose next block starts `EFI PART`, a GPT's
  header.
- **Which.** `find` gives every FAT32 volume with what its table calls it, and
  marks an EFI system partition. `Volume::open` opens a disk's volume only if
  there is one and it is not an EFI system partition; otherwise the caller
  chooses, with `open_at`.
- **What.** FAT32 with sectors of 512 to 4096 bytes (no smaller than the
  device's block), any cluster size, one or two FATs, mirrored or with one in
  use. FAT12, FAT16, exFAT, NTFS and BitLocker (BitLocker To Go calls itself
  FAT32) are refused by name.
- **The backup boot sector** (sector 6) is used only when the first has lost
  its signature, and the volume is then read only: a backup left over from
  before another format must not be written through.
- **Long names** (VFAT) are read, never written. `list` gives one beside the
  short name, and `size`, `open_file`, `read` and a folder's path take either.
  One is taken only if its parts come in order, all of them, with the short
  name's checksum, and it is at most 255 units of UTF-16 with paired
  surrogates, no control character, none of `"*/:<>?\|`, and no dot or space at
  its end. A name that is itself an 8.3 name without a space must be the short
  name's own, in other case. Any other long name is ignored, and the file has
  its short name. The short name is looked for first, then the long one.
  Case is ignored for **ASCII letters only**: the volume's own upper-case table
  is not there in FAT, and Unicode's is not applied. Two entries can have one
  name (two equal short names, which macOS writes; a long name with a space
  equal to another's short one): the first that the rule above finds is taken,
  and `stick` says how to ask for the other, or that its short name does not.
- **Short names.** To **find** a file or folder (`read`, `size`, `open_file`,
  `list`) a name may hold any printable ASCII that FAT allows in a short name,
  so `MEETIN~1.TXT` and `MY_FILE.TXT` are found; bytes outside ASCII are listed
  as they are and cannot be asked for, since their meaning depends on a code
  page. A **new** file, and every folder on the way to it, is letters and digits
  only. `list` says of each entry whether its name finds it: it does not for a
  dot or a slash inside the base, lower case or bytes outside ASCII in the
  entry, or an empty base. Of two entries with the same 11 bytes, which a sound
  volume never has, the first is the one opened.

## Writing a file

`Volume::create` writes a new file and refuses a name that is taken, by a
short name or by another file's long one (`REPORT.TXT` beside somebody's
`report.txt`). Names Windows keeps for devices (`CON`, `PRN`, `AUX`, `NUL`,
`COM0` to `COM9`, `LPT0` to `LPT9`, with any extension) are not given to new
files. The parent directory must exist: **no directories are made**, so a
stick's reports go in its root. A full directory grows by a cluster, up to the
65536 entries FAT allows.

**Replacing is for the system's own partition.** `Volume::install` also
replaces a file, and marks it with the archive bit; there is no clock, so **the
file keeps its old dates**. One marked read-only, hidden or system is not
replaced.

**Neither `create` nor `install` writes a volume that is not clean** (the FAT's
flags, or the boot sector's mark): it stays refused until another computer has
checked it, after our own power cut too. `install_on_dirty` does write one, for
the partition no other computer will check.

`install` and `install_on_dirty` are behind the cargo feature `own-volume`.
The user programs are one crate, so cargo gives it to all of them once `esp`
asks for it; `kernel/build.rs` fails the build if the source of any other
program calls either.

Everything is looked up and checked before the first write: among that, that
the FAT copies in use agree in every sector the change will write (but for the
clean flag), since the sector written over them is made from the first. A
cluster is free only if every copy in use says so. Then:

| Step | Written | Then |
|---|---|---|
| 0 | The clean flag cleared | |
| 1 | FSInfo's free count as unknown. The data, into free clusters. A directory's new cluster, or the end mark after the new entry | flush |
| 2 | The new clusters' FAT entries | |
| 3 | **The commit**: the directory sector with the entry, and a flush; or the FAT entry that links the directory's new cluster | |
| 4 | The old clusters freed | |
| 5 | FSInfo's free count and hint, and a flush. The clean flag set | |

Each change of the FAT, the flag's too, is written to one copy, flushed, then
to the next and flushed. So one cut tears at most one copy, and the second is
never ahead of the first. The boot sector is never written.

## After a power cut

The volume shows the old file or the new one, and every other file as it was.
No cluster is in two files. What can be left over, on a volume then marked
dirty:

- clusters marked used that belong to no file: the new file's before the
  commit, the old one's after it, and a directory's new cluster;
- FAT copies that differ in the entries being written. The first copy is the
  one read;
- a free count that says "unknown".

A volume whose first FAT says it is clean has no lost clusters, the copies
agree, and its free count is right (unless it was unknown or wrong before).
One thing may still differ: after a cut at the very end, the second copy's
flag can still say dirty. When `create` or `install` returns without an error,
the change is on the medium. After an error from the device, the new file may
or may not be in place, and the volume takes no more writes until it is opened
again. The tests cut the power at every write of each kind of change, losing
any of the writes not yet flushed (`fat/tests/power.rs`).

**What FAT cannot promise.** The above rests on two things about the device
that nothing on the volume can check:

- **A block is written whole or not at all.** A sector torn in half can
  destroy a directory's sector, with other files' entries, or a FAT sector,
  with other files' chains. There is no journal and no checksum to tell. A
  stick with larger blocks inside than it shows can lose more than was being
  written.
- **A flush means it.** A stick that answers before the data is on its flash
  may keep the writes in any order, and then the order above is no order.

**What cannot be seen.** A stick that a hibernated Windows still has mounted
looks clean. Windows holds its own picture of the volume, and writes it back
when it wakes, over anything written here in between. Do not move such a stick.

## A volume from anywhere

It is hostile input. Every number is checked, every walk is bounded, and every
write is inside the partition. A chain that loops, leaves the volume, or does
not match its file's size is refused. A file is not replaced if its chain runs
into a directory on its path, or into a cluster where another entry of its
directory **starts**; nor is a path walked whose directories share clusters.
**Other shared clusters are not found**: two files that share a tail, in one
directory or two, or a chain that runs into the middle of a file elsewhere.
Finding those takes a walk of the whole volume. Replacing one such file frees
clusters the other still uses. Such a volume is damaged before we touch it,
and the damage stays inside it.

Bounded is not quick. `open_file`, and the walk of any path, may take many reads
of the device on a hostile volume: a folder is up to 65 536 entries at each
level of a path, and a fragmented chain can want another part of the FAT for
every cluster. The crate has no clock. A caller's `Device` ends such a call by
answering a fault once its deadline has passed, and must remember that it did:
the `Device` error that comes back does not say whether the stick or the
deadline made it.

Files up to 64 MiB are written or replaced. Free space is looked for from
FSInfo's hint, which is only a place to start, 64 KiB of the FAT at a time and
through at most 4 Mi entries (16 MiB of each copy). That is the whole FAT of a
stick up to 128 GiB with 32 KiB clusters. On a larger one that is very full
from the hint on, a change is refused (`Searched`) though there is room further
on.

## `esp`

`esp` reads the boot file, installs a second copy beside it, and reads both
back. It does this only on a partition of at most 256 blocks, the test
volume. It uses `install_on_dirty`: a power cut during one boot's update
leaves that volume dirty with nothing to clean it, and the next update must
still go in. If the cut fell between the two FAT copies, it is refused as
`FatsDiffer` until the volume is repaired; the boot file is untouched. A boot that does not confirm itself uses the other copy. Choosing
which name is bootable is the caller's, not this library's.

## What this note leaves out

Writing long names, exFAT, making directories, repairing a volume, and writing or
repairing a partition table. `esp` calls the storage manager, which calls the driver.
