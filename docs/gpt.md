# The GUID partition table

Status: **proposal**, not accepted. The hostile-read requirement is
withdrawn (12x, 2026-12-18). Nothing is built into a program until the
owner accepts this note.

`docs/filesystem.md` 4.3: the block service exposes a whole device. A
GPT reader is a library with no system calls. The storage manager, which
is not in this note, is what will derive one range per partition. The
driver stays free of parsers.

## What a disk must have

Logical blocks are 512 or 4096. The library reads the bytes it is given.
It does not ask a device.

Both headers are required, and they must agree: each names the other,
the disk GUID, the usable range, and the entry array. The CRC of a
header is over its own size with that field zero. The CRC of an entry
array is over every entry, unused ones included. A header or an array
whose CRC does not match is refused. A backup that does not carry the
same entries is refused.

The first block is a protective MBR: the `0x55 0xaa` signature and one
partition of type `0xee`. The size field of that entry is not checked.
A disk larger than a 32-bit count stores `0xffffffff` there, which is
what the boot stick does (`scripts/test-matrix.py`).

An entry with an all-zero type GUID is unused. A used entry names a
range inside the usable blocks, and two ranges do not overlap. `end` is
inclusive. A name that is not UTF-16 is refused. The EFI system
partition type is `ESP`, in on-disk GUID order.

The attribute word is returned and not acted on. Bit 0 is required for
the platform. Bit 1 means the firmware does not expose the partition as
a block device. The storage manager decides what to do with either.

## What this note leaves out

The FAT library for the ESP is `docs/fat.md`. Writing or repairing a
partition table stays out. Deriving a range from a partition is
`docs/storage.md`. A disk with only one good header is
refused: firmware may boot from the survivor, and this library will not
hand out ranges from a table whose copy is already wrong.
