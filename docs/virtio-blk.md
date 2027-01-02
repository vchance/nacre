# virtio-blk-pci, the first block service

Status: **accepted**, 2026-12-18. The owner withdrew the hostile-read
requirement the same day (`docs/review-2026-12-15.md` 12x). No separate
reader. The proposal was committed in `c59e649`. The program `block`
claims one function, brings up queue 0, and serves one session: `INFO`,
`READ`, `WRITE` and `FLUSH`, one call each. The test kernel's image
table stays full at 17, so this program is embedded only in the kernel
built with the `block` feature, which carries it alone. Its one
kernel change is that `PCI_INFO` reports where a virtio capability sits
in a BAR. It does not change the PCI crate's parser, the IOMMU, or
`boot::MAX_IMAGES`.

This is the first slice of stage F4 in `docs/filesystem.md`: the block
service for one `virtio-blk-pci` function, speaking the contract in that
note's sections 4.2 and 4.3. The GPT library and the storage manager are
the next note. Encryption, mirrors, quotas and salvage stay behind the
cryptography review, as they do for the rest of F2.

## 1. What is already built

The driver is a user program. Aside from the region report below, it
gets nothing from the kernel that ABI 3.3 and 3.6 do not already give.

| Piece | Where |
|---|---|
| ECAM, enumeration, bus mastering off until `DMA_ATTACH`, BARs as device memory | `docs/iommu.md` section 8, steps 1 to 4, built as section 11 and 12 |
| A function handed out once, and only from a root bus, function 0 of a single-function device, under one unit the kernel drives, with no firmware-reserved region | `docs/iommu.md` 11.4. Anything behind a bridge waits. AArch64 has the calls and no functions |
| One DMA space, one device, a window a whole memory object of at most 512 pages, at most 64 windows | `DMA_CREATE`, `DMA_ATTACH`, `DMA_MAP`, `DMA_UNMAP`. The invalidation is waited for inside the world lock (`docs/realtime.md` section 7) |
| The mark `CONFINED`, `WEAKER` or `TRUSTED` | `PCI_INFO` before the claim, `DMA_INFO` after |
| A virtio vendor capability, parsed and not driven | `pci` `virtio`: common, notify, ISR, device, PCI config, shared memory, vendor. Unknown kinds are ignored, as the specification says |
| The library calls a program uses | `user` `PCI_CLAIM`, `DMA_CREATE` |

`PCI_INFO` is `(control, index, bar, which)`. Every caller passes
`which` as zero, and that answer is unchanged: the function's identity,
its mark, and, once it is claimed, the base and pages of memory BAR
`bar`.

`which` names one virtio structure the kernel already parsed: 1 common,
2 notify, 3 ISR, 4 device. The call does not require the claim, so a
program can refuse a device before spending it (section 3).
Configuration space stays with the kernel. The eight result words keep
their first four: status, address, ids, and the mark. Then the
structure's BAR number, its offset, its length, and, for notify, the
multiplier `queue_notify_off` is multiplied by. The other three kinds
leave that last word zero. A multiplier of zero is a real multiplier.
An absent structure is a length of zero, not a multiplier of zero.

A function index past the last function is `INVALID`, as now. A `which`
outside 0 to 4 is `INVALID`. A function with no structure of that kind,
or whose region does not fit the BAR the capability names, answers
`OK` with length zero. Of several capabilities of one kind, the kernel
reports the first. PCI-config, shared-memory and vendor capabilities
are not reported.

Reporting them is a feature bit, `feature::VIRTIO`, and the minor version
is 3.7 where the report exists. Callers that pass zero do not change,
and the major version does not. The
program asks for the common, notify and device regions before it claims.
A missing region, or one that is not 4-byte aligned, is refused without
spending the function. A notify region shorter than two bytes, or not
2-byte aligned, is refused the same way. The claim then maps the BARs,
brings up queue 0, posts one read of sector 0, and kicks it. The spike
waits two seconds and then writes `FAILED`. It does not bind an interrupt.

`docs/iommu.md` section 6 says the kernel hands out a virtio function
only if the device offers `VIRTIO_F_ACCESS_PLATFORM`. That check is not
in the kernel. This note does not add it. The driver refuses the device
itself (section 3), which is the backstop, not a substitute for the
kernel rule.

A device that was claimed is spent. Nothing here resets a function.
`docs/iommu.md` 11.4: a function-level reset needs a wait that is not
built, so a block service that ends cannot be given its device again
before the next boot (`docs/filesystem.md` 4.2).

## 2. The program

One program, one `virtio-blk-pci` function, one thread. It holds the
claimed function, `DEVICE_MEMORY` for the BAR regions the virtio
capabilities name, the function's interrupt, and one DMA space. It does
not hold a second function. PCI configuration space stays with the
kernel. The virtio common, notify, ISR and device structures live in
BARs, which is device memory, not configuration space.

The first machine is QEMU `q35` with `intel-iommu` and one
`virtio-blk-pci` device opened with `iommu_platform=on` and
`disable-legacy=on`. That is the confined path. `virtio-mmio` is not a
device this program opens: it is not behind the SMMU
(`docs/iommu.md` section 6).

A `TRUSTED` device is refused. `docs/filesystem.md` 4.2 gives the pool
of a trusted device to the storage manager, from a budget that outlives
both services, because the kernel pins nothing for `DMA_PHYSICAL`. That
manager is not in this note. A driver that allocated the pool from its
own budget and called itself the trusted path would be a second design.

A `WEAKER` device (no interrupt remapping) is reported as `WEAKER` in
`INFO` and is otherwise served. The file service decides whether it
will use a weaker device. The driver does not hide the mark.

## 3. What the driver requires of the device

Read from virtio 1.2, section 5.2, when the driver is written. The bit
numbers are the specification's. This note names the features so a
reader can check them, and it does not copy the specification's tables.

The driver refuses the device, claims nothing, and leaves it unspent
when it has not called `PCI_CLAIM`, in these cases:

- The device is not a modern virtio device (`VIRTIO_F_VERSION_1`
  absent), or it is not a block device.
- The kernel's mark is `CONFINED` or `WEAKER` and the device does not
  offer `VIRTIO_F_ACCESS_PLATFORM`. Negotiating that bit is what makes
  the device use the addresses `DMA_MAP` installed. Without it the
  device DMA is not the space the kernel built.
- The kernel's mark is `TRUSTED` (section 2).
- The logical block size is neither 512 nor 4096 bytes. A larger size
  is the file service's refusal (`docs/filesystem.md` 4.2); the driver
  refuses it too, so a later client cannot be the first to notice.
- The common, notify and device capabilities are missing, or a region
  does not fit the BAR the capability names. ISR may be absent when the
  device uses MSI-X only; the driver then uses the interrupt capability
  and does not require the ISR capability. A device that offers neither
  an interrupt the kernel can bind nor an ISR status byte is refused.

One queue. `VIRTIO_BLK_F_MQ`, packed rings, discard, write zeroes,
secure erase and zoned operation are not negotiated. A device that
offers them still works through the one queue and the requests below.

## 4. The contract it serves

Sections 4.2 and 4.3 of `docs/filesystem.md` are the contract. This
driver implements this subset, and answers `UNSUPPORTED` for the rest.
The words are the same words a ring descriptor will carry, so moving to
rings does not rename a request.

| Request | What the driver does |
|---|---|
| `INFO` | Logical and physical block size, capacity, the largest transfer the device and the DMA window both allow (at most 2 MiB), queue depth of the one queue, whether a volatile write cache is present, whether `FLUSH` is supported, whether `FUA` is supported, read-only, the identity the device reports, and the kernel's DMA mark. Discard, zones and a power-fail atomic size are reported as absent |
| `READ (block, count, buffer)` | `block` is in the device's logical blocks. `count` stays inside one memory object |
| `WRITE (block, count, buffer, FUA?)` | With `FUA`, the completion is the durability point, when the device offers it |
| `FLUSH` | Completes only when every write that completed before this request was submitted is durable, which is virtio's rule and section 4.2's rule. After another client's failed flush or write it fails once (`docs/filesystem.md` 4.3, rule 7); that is the session loop's doing, so `nvme` and `usbdisk` do the same |

`DISCARD`, `WRITE_ZEROES`, the zone requests, `EVENTS` and `SANITIZE`
are `UNSUPPORTED`. `SANITIZE` stays a separate capability in the
filesystem note and is not minted here.

The four rules of section 4.3 hold: no ordering between requests in
flight; durability only by a completed `FLUSH` or by `FUA`; overlapping
writes in flight are undefined and the file service does not issue
them; a completion is success, a medium error with the failing block, a
timeout, or the device gone.

A device with a volatile write cache and no flush is reported that way.
The file service opens it read-only. The driver still serves `READ`.
It refuses `WRITE` and `FLUSH` on that device with `READ_ONLY`, so a
client that ignores `INFO` cannot acknowledge a write the device may
keep in a cache the driver cannot flush.

Addresses the device puts on the bus are addresses `DMA_MAP` installed,
except that this driver never takes the trusted path. The virtqueue and
the request headers are the driver's own memory objects, mapped once
when the queue is set up, each object at most 512 pages. A client's
buffer is a whole memory object the client (later the file service)
hands over, mapped once for the session and not per request. The driver
copies no payload. The caches of the file service are not these
windows: section 4.2 already says the device sees only buffers the file
service has finished with.

Windows are made at setup. `DMA_MAP` and `DMA_UNMAP` stay off the
request path, because each is a world-lock hold with an IOMMU wait
inside it.

A block capability names a range of the whole device and a right.
`derive` narrows the range or drops write. The driver checks the range.
The first client is given the whole device. Partition ranges are the
storage manager (`docs/storage.md`, a proposal): one range per
partition, derived from the whole device. This driver does not parse a
partition table.

## 5. Sessions

`docs/filesystem.md` 4.2 describes a session as a ring pair. The `ring`
crate is on `user::guarded` (`docs/ipc.md` decision 52). This note's
first slice still uses one `CALL` per request, copied in and out through
`user::guarded`, the same shape as the file service
(`docs/filesystem-service.md` section 2). The operation is the label.
The buffer is a memory object of at most 2 MiB, allocated by the client
and mapped for the device as section 4 says. The driver copies a
request's header out once and does not interpret the payload.

The words of that call are the words a ring descriptor would carry, so a
later session that is a ring is not a second protocol. This note does
not switch the first program onto the ring.

| Label | Words | What comes with the call |
|---|---|---|
| `OPEN` 1 | the buffer's page count | the memory capability. At most 512 pages |
| `INFO` 2 | none | the answer's four words always. The 58-byte record is written at the start of the buffer once a session is open |
| `READ` 3 | block, count | the device writes `count` logical blocks at the start of the buffer |
| `WRITE` 4 | block, count, 1 to ask for `FUA` | the device reads them from there |
| `FLUSH` 5 | none | none |
| `DISCARD` 6 | none | `UNSUPPORTED` |
| `DERIVE` 7 | start, count, 1 to keep write | narrows the session's range. A transfer outside it is `INVALID` |

An answer's label is `OK` 0, `INVALID` 1, `UNSUPPORTED` 2, `FULL` 3,
`READ_ONLY` 4, `MEDIUM` 5 (word 0 is the logical block), `GONE` 6 or
`TIMEOUT` 7 or `NOT_PERMITTED` 8 (`RANGE` on any badge but the
supervisor's `SHUTDOWN_BADGE` and the storage manager's `RANGE_BADGE`; and any
call but `RANGE` on `RANGE_BADGE`, which cannot `SHUTDOWN`, `RELEASE` or open a
session), and `FAILED` 11: a read was not done, and the medium is not said to
be why (fewer bytes came; on a stick also a transport fault or a command not
answered in time), so the next may pass. `INFO`'s words are the logical and physical sizes, the
capacity in logical blocks, the largest transfer, then the queue depth
in the low 16 bits and the flags above them. The record adds the
identity. Discard, zones and a power-fail atomic size are zero in it.

The kernel does not report a memory object's size, so `OPEN`'s first
word is the page count the client allocated. The driver admits a
transfer that fits in that many pages. A count larger than the object
walks off the DMA window.

A driver with no DMA space (`serve_copying`, `docs/design-usb.md` 4.1)
takes the same calls. At `OPEN` it writes the last claimed byte of the
buffer back as it read it, so that a capability without the right to write
is refused there, as the DMA space refuses it.

One session is enough for the first program. More than one is the
storage manager's problem: two file services on one controller, or a
file service and a GPT reader. This driver may refuse a second session
with `FULL`. `SHUTDOWN`, the supervisor's alone, flushes a disk that has a flush and
answers `UNSUPPORTED`: there is no more to do (`off`, `docs/terminal.md`). A flush that
failed for whatever reason is answered `TIMEOUT` (`GONE` if the disk has left),
and so is every `SHUTDOWN` after a write or a flush that the disk was given and did
not report as done. A timeout answers `TIMEOUT` and retires the device: later
calls answer `GONE`.

## 6. Failure

| Event | What the client sees |
|---|---|
| The device completes a request with an I/O error | A medium error, and the block the request named. The driver does not retry it |
| The device completes nothing within the driver's deadline, or its used ring names what it was not given | A timeout. The driver resets the device and waits until it has stopped before it answers, and does not use it again: later requests answer gone |
| The function's capability is revoked, or the DMA space breaks because an invalidation was not confirmed | The device is gone. Later requests answer gone. The kernel has already spent the function |
| The client's buffer capability is deleted or the client ends | The kernel unmaps the window and waits for the IOMMU before the frames are reused (`docs/iommu.md` 11.4). The driver treats an in-flight request on that window as gone |
| The driver ends | Callers are told `GONE`. The function is spent until the next boot. A pool that was using it stops as `docs/filesystem.md` describes a device that disappears |

The driver does not interpret bytes it reads from the device. Integrity
is the file service's hash. On an encrypted volume the driver sees
ciphertext, and this note does not add encryption.

## 7. Tests, when a program exists

The program is embedded in the kernel built with the `block` feature.
`boot::MAX_IMAGES` stays 17, and the test kernel's image table is unchanged.

- Host tests against a fake device in memory: a read and a write of
  512 and of 4096; a flush that is ordered after the writes it covers; a
  refusal when `VIRTIO_F_ACCESS_PLATFORM` is missing on a confined
  device; a refusal of a legacy-only device; a refusal of logical block
  size 8192; `UNSUPPORTED` for discard; a second session `FULL`.
- The fake device is not QEMU. It accepts the request layout of virtio
  1.2 section 5.2 and completes it. It does not emulate the register
  programming. A separate host test programs the common-config registers
  against a fake BAR and checks the queue becomes ready, or the device
  is refused, without a machine.
- One matrix line: `q35`, `intel-iommu,intremap=on`, `virtio-blk-pci`
  with `iommu_platform=on,disable-legacy=on`, the kernel built with the
  `block` feature, the driver started by the root task, a read and a
  write of a pattern the test checks. The test kernel's image table
  stays at 17, which is `boot::MAX_IMAGES`. This line does not raise it.
- The `edu` DMA tests stay the negative tests for the IOMMU. This driver
  is not a substitute for them.

## 8. What is left out

The GPT library, the storage manager, a file service on a real pool, a
pool that outlives the block service, NVMe, `virtio-mmio`, multi-queue,
discard, write zeroes, zones, sanitize, events, function-level reset,
the kernel's missing `VIRTIO_F_ACCESS_PLATFORM` check. The ring crate
is on guarded access; this slice still does not use it as its session.
Also encryption, mirrors, quotas and salvage.

## 9. Open questions

These are not an acceptance gate. The hostile read was withdrawn (12x).

1. Section 5 keeps a session as one call after the ring crate has moved
   onto guarded access. Decision 52 put that move before the first disk
   driver so the driver could use the ring. This note still starts with
   calls, so the device path can be tested without also being the first
   program whose session is a guarded ring. A reader who holds decision
   52 to mean the driver itself uses the ring should say so.
2. Section 3's refusal of `WEAKER` only for a missing
   `ACCESS_PLATFORM`, and not for the missing interrupt remapping. The
   mark is passed up. A reader should check that a file service which
   ignores the mark still cannot be confused about confinement: weaker
   is an interrupt-remapping gap, not a DMA gap, on a device that
   negotiated `ACCESS_PLATFORM`.
3. Section 6's timeout. With no reset, one timed-out request retires
   the device for the boot. That is harsh and it matches the spent
   rule. A reader should see whether a request that is merely slow, on
   the deadline the driver chose, is distinguishable from one the device
   has lost.
4. The 512-byte sector field inside a virtio request against a device
   whose logical block is 4096. The driver has to translate the file
   service's block number into the sector field the specification
   defines. Getting that wrong writes the wrong place and the hash
   catches it only after the fact. The host test in section 7 is where
   that translation is checked, on both sizes.
5. The fourth word of `PCI_INFO`. A reader should check that the first
   region of each kind, reported before the claim, with length zero when
   it is missing or does not fit, is enough to refuse a device without
   spending it, and that a notify multiplier of zero is not the way an
   absent notify is reported.
