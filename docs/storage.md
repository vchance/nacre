# The storage manager

Status: **accepted**, 2026-12-18. `nacre-store` is the library and
`store` is the program, embedded only in the kernel built with the
`block` feature.

`docs/virtio-blk.md` gives the first client the whole device. This note
is the program that will run the GPT reader and hand out one range per
partition. The driver stays free of parsers. The library `nacre-store`
is that decision with no system calls: it reads the table through a
function it is given, and nothing else of the disk.

## A range

A range is a first logical block, a count, and whether writes are
admitted. `derive` may move the first block forward, shorten the count,
or clear write. It may not leave the parent, and it may not turn a
read-only range into a writable one. `admit` refuses a transfer that
leaves the range, a write on a read-only range, and a count of zero.

## What the table contributes

`nacre-gpt` has already checked both headers. A partition whose
attribute bit 1 is set is not a block device, and it is left out. Bit
60 asks the platform not to write, so that range is handed out
read-only. Every other partition is writable. The program serves two,
chosen by type and never by position (`nacre_store::choose`): the first
writable EFI system partition (badge 1), and a partition of the
Nacre pool type, `48b6bc8e-8ee2-4916-8b74-dcfd944aabca` (badge 2). The
name is not interpreted. With no partition of the pool type, badge 2 is
given nothing.

With two or more of the pool type, `store` reads the labels and root rings
of each (520 KiB, `nacre_files::open::holds`) and takes the one that holds a
volume: a label and a root record of it. If several do, or none, it takes
the first of those that hold most; the log names each partition, what it
holds and which is taken. With one, nothing of it is read here.

`INFO` carries the driver's cache, flush and read-only flags, and
`INFO_NACRE` for a partition of the pool type **that is the only one of the
disk** (one that the table hides from block access is not counted). Only
such a partition may be formatted, and only if it is blank or holds our own
format cut before its first checkpoint (`docs/design-files-on-disk.md` 5).

Root gives `store` a signal capability in slot 2. After the disk scan,
GPT checks and reply setup, `store` signals once and drops it. Root waits
up to 90 seconds (twice `DRIVER_CALL_WAIT_NS`, `docs/storage-waits.md`) for that signal before starting the EFI and data clients.
Their request deadlines therefore exclude partition discovery.

The program `store` is the driver's one client. The kernel built with
the `block` feature also carries `esp`, `files` and `bound`. The test
kernel's 17 images are unchanged. `store` keeps the driver session on
the whole device. A client's endpoint is badged with its partition.
`READ` and `WRITE` name blocks from the start of that partition. A
transfer that [`nacre_store::place`] refuses is not sent to the driver.
`HANDOFF` asks the driver for a kernel range of that partition
(`call::RANGE_DERIVE` of the driver's root) and moves the capability to
the client. The driver then refuses a transfer that presents the range
and leaves it, and a range whose origin is not that root, after `store`
is gone. The file service's second start is one such client: it opens
the pool through the driver and reads it back with `store` ended.

## What this note leaves out

Writing or repairing a partition table. The FAT library for the EFI
system partition is `docs/fat.md`.
