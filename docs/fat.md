# FAT for the EFI system partition

Status: **proposal**, not accepted. The hostile-read requirement is
withdrawn (12x, 2026-12-18). The program `esp` is the client of the EFI
range. It is embedded only in the kernel built with the `block` feature.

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

A boot that does not confirm itself uses the other copy. Choosing which
name is bootable is the caller's, not this library's.

## What this note leaves out

Long names, exFAT, and writing or repairing a partition table. `esp`
calls the storage manager, which calls the driver.
