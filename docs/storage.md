# The storage manager

Status: **proposal**, not accepted. The hostile-read requirement is
withdrawn (12x, 2026-12-18). Nothing here is a program yet.

`docs/virtio-blk.md` gives the first client the whole device. This note
is the program that will run the GPT reader and hand out one range per
partition. The driver stays free of parsers. The library `nacre-store`
is that decision with no system calls: it reads the bytes it is given.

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
read-only. Every other partition is writable. The type and the name are
carried through and not interpreted. The EFI system partition is a
range like any other.

The program `store` is that client. The kernel built with the `block`
feature carries it beside the driver. The test kernel's 17 images are
unchanged. `store` reads the disk through the driver, narrows the
session with `DERIVE`, checks a write inside the partition, and checks
that a transfer outside it is refused. There is still no kernel object
for a range: the driver keeps the range for its one session.

## What this note leaves out

A second client holding a different range at the same time, the FAT
library for the EFI system partition, and writing or repairing a table.
