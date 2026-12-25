# FAT for the EFI system partition

Status: **accepted**, 2026-12-18. The program `esp` is the client of the
EFI range. It is embedded only in the kernel built with the `block`
feature.

`docs/filesystem.md` 17.1: firmware boots from a FAT partition, and so
does the Pi, so that partition stays FAT. It holds the loader, the
kernel, the root task, and the boot set. The system's own volumes are
not FAT. A stick from another system is a different translator and is
not this library.

The boot stick (`scripts/test-matrix.py`) is the layout this library
reads: FAT32, 512-byte sectors, two FAT copies, short names. A path is
`EFI`, `BOOT`, `BOOTX64.EFI`.

## Two copies

FAT is not crash-safe. An update does not modify the file that is
already bootable. `install` writes the new bytes into free clusters,
writes both FAT copies, and only then updates that path's directory
entry. The previous chain of that same name is freed after the entry
points at the new one. A file this call was not asked to write keeps
its clusters.

That order holds in the copy of the volume in memory, which is what
`install` works on. It does not yet hold on the disk: `esp` then writes
the whole partition from its first block to its last, so the FATs come
before the data and the directory. If power fails during that, the file
that was being replaced can be lost, and other files' sectors are
written again with the bytes they had.

A path that names a directory is refused, and the volume label is not a
file. A full directory is refused before anything is written: directories
do not grow yet. The free-cluster count in FSInfo is not updated.

A boot that does not confirm itself uses the other copy. Choosing which
name is bootable is the caller's, not this library's.

## What this note leaves out

Long names, exFAT, and writing or repairing a partition table. `esp`
calls the storage manager, which calls the driver.
