# An NVMe block service

Status: **accepted** by the owner on 2026-12-20, with the recommendations of
section 9: check the hardware before kernel work for the laptop; allow root
ports without ACS as one group, one hand-out a boot; real writes first on a
second SSD with the internal disk read-only; Nacre zeroes a new partition once,
inside the gate; the write gate is a build-time constant. Stages N1, N2 and N3
(K1, K2) are built (section 11), and so is N5 (section 14); K3 is not, and nothing has run on the
laptop with K1.

Written 2026-12-20 against `e8aa0fe`
(`files-on-disk`). The owner asked: "do the nvme
driver". Targets: QEMU's `nvme` device first, then the owner's laptop
(Lenovo 21A9, i9-11950H, Tiger Lake-H), whose internal NVMe disk holds
Windows under BitLocker and **must never be damaged**.

Claims about the code cite `file:line` at `e8aa0fe`. Claims about hardware
or specifications that were not checked against a document or a machine
are marked **(unverified)**.

## 1. Summary

- The driver is small. The kernel work around it is most of the job. Today
  the kernel **cannot hand out the laptop's NVMe function at all**, for two
  independent reasons (section 2.2). On QEMU, an `nvme` device on the root
  bus can be handed out today.
- The driver is a new user program, `nvme`, behind the **same session
  protocol** as `block` (`blk/src/call.rs`). `store`, `files` and the
  kernel range objects do not change shape.
- **Read-only by construction first.** The first driver for real hardware
  has no code that encodes a write-class command. Writes come later, only
  inside an LBA window the owner names when the stick is built, checked in
  one function the queue code cannot bypass (section 5).
- First step, before any code for the driver: a **read-only report** of the
  laptop's PCI tree, `DMAR`, reserved regions and ACS (section 7). Most of
  what decides the kernel work is unknown until then.

## 2. What exists, and what it means for NVMe

### 2.1 Built and reusable

| Piece | Where | Use for NVMe |
|---|---|---|
| ECAM, enumeration through bridges | `pci/src/scan.rs:117-188` | Already walks root ports; a function behind one gets `parent: Some(port)` (`scan.rs:155`) |
| 64-bit BARs, sizing at claim | `pci/src/bar.rs:63-89`, `124-190`; `kernel/src/arch/x86_64/iommu.rs:1015-1037`, `1099-1116` | NVMe BAR0 is 64-bit; read and sized as any other |
| BAR as device memory | `kernel/src/arch/x86_64/devices.rs:53-55`, `iommu.rs:954` | BAR0 (registers, doorbells) whole, up to 64 MiB (`abi::device::MAX_PAGES`) |
| DMA space, windows of ≤ 512 pages, ≤ 64 windows | `docs/iommu.md` 11.4, 12 | Queues, PRP lists and the client buffer each one window |
| One message interrupt per claimed function | `iommu.rs:775-836`, `pci/src/cap.rs:146-158` | MSI-X vector 0, only with interrupt remapping; else poll. NVMe can put admin and I/O completions on vector 0 |
| Session protocol | `blk/src/call.rs:18-140`, `block.rs:276-500` | `OPEN`/`INFO`/`READ`/`WRITE`/`FLUSH`/`DERIVE`/`RANGE`; kernel range objects (`abi` calls 57-59) |
| GPT, partition choice by type | `store/src/lib.rs:42-47`, `docs/storage.md` | Unchanged; the pool is chosen by the Nacre type GUID |
| Format guard | `docs/design-files-on-disk.md` 5, 11 | A partition with no Nacre label must be all zero to be formatted |
| A way to get text off the laptop | `kernel/src/arch/x86_64/laptop/{report,store}.rs`, `docs/laptop-measurements.md` | Report → firmware variable → file on the USB stick, never the internal disk |

### 2.2 What stops the laptop's NVMe today

1. **Behind a bridge.** The hand-out rule refuses any function with a
   parent (`iommu/src/rule.rs:76-78`, `Reason::BehindBridge`). On a PC an
   NVMe drive sits behind a PCIe root port, on bus ≥ 1 **(typical;
   unverified for the 21A9)**. Matching that, the IOMMU has a context
   table for bus 0 only (`iommu.rs:428-430`).
2. **Reserved regions.** A unit with any `RMRR` device under it is not
   driven at all (`iommu.rs:551-565`, `401-407`; `docs/iommu.md` 12.2). On
   Intel laptops the USB controller usually has an `RMRR` and sits under
   the catch-all (`INCLUDE_PCI_ALL`) unit that also covers the NVMe
   **(typical; unverified)**. Then every device under that unit waits
   (`Reason::NotDriven`). `docs/iommu.md` 12.7 question 1 already
   recommends the fix (stage 2).
3. **VT-d off in firmware.** Then there is no `DMAR`, the function could be
   handed out only as `TRUSTED`, and a block driver refuses `TRUSTED`
   (`docs/virtio-blk.md` 2). This design keeps that refusal for the
   owner's disk.
4. **Intel VMD / RST.** When VMD is on, the NVMe controller is not on the
   PCI bus at all: it sits in a domain the VMD device (Tiger Lake
   `8086:9a0b` **(unverified)**) exposes through its own BAR. Nacre's scan
   would see only a RAID-class function. DMA from behind VMD carries the
   VMD's requester ID **(unverified)**, so the IOMMU cannot tell its disks
   apart. Not supported by this design; see decision 3.

Not obstacles (checked in code):

- **Multi-function root ports.** The rule's "alone" applies to the
  endpoint (`rule.rs:79`), not the port. NVMe controllers are
  single-function **(typical)**.
- **64-bit BAR above 4 GiB.** `write_msix` refuses a table above 4 GiB
  (`iommu.rs:899-901`). An NVMe BAR0 is non-prefetchable, and a bridge's
  non-prefetchable window is 32-bit, so behind a root port it lies below
  4 GiB **(PCI rule; unverified on the machine)**.
- **ECAM** is used only for segment 0 below 4 GiB (`iommu.rs:476`). A
  Tiger Lake `MCFG` is normally there **(unverified)**.
- **Kept functions.** The kernel keeps 64 functions and 32 bridges
  (`iommu.rs:55`, `460`); extras are logged, not kept. A laptop may have
  40 to 60 functions **(unverified)**: the report says.
- **x2APIC.** Remapping in x2APIC mode needs `ECAP.EIM` (`iommu.rs:604-607`).
  Tiger Lake units have it **(unverified)**.
- **Draining.** A unit without `CAP.DRD` and `CAP.DWD` is refused
  (`docs/iommu.md` 11.1, 11.3). Whether Tiger Lake's units report both is
  **unverified**; if not, nothing on the laptop is ever confined.

## 3. Kernel changes

| # | Change | Where | Lines (code + tests) |
|---|---|---|---|
| K1 | **Endpoint behind a root port.** Hand out a header-0 endpoint whose parent is a root port on a root bus, which is alone on its secondary bus, and not a bridge. Its *group* is the port's whole device (every function of it) and everything below: at most one endpoint of a group is handed out a boot, and the ports are never handed out. If the port has an ACS capability, the kernel turns on Source Validation, Request and Completion Redirect and Upstream Forwarding in it before the claim; without ACS the group rule alone holds (decision 2). The kernel checks the port forwards memory and bus-master requests (command bits) and sets them if not. Deeper trees (switches) keep waiting | `iommu/src/rule.rs`, `pci` (ACS, extended cap 0x0d), `iommu.rs` | 150 + 250 |
| K2 | **Context tables for the buses K1 allows**: one frame per such bus at boot, charged to nobody, as bus 0's | `iommu.rs:420-450`, `iommu/src/vtd.rs` attach/detach | 80 + 120 |
| K3 | **`RMRR` stage 2** (`docs/iommu.md` 12.7 q1): drive a unit with reserved-memory devices; each such device gets its own domain with its regions identity-mapped, is never handed out, and is never blocked. A unit that holds the device the kernel draws on (the integrated graphics) is still left as firmware set it | `iommu.rs:549-600`, `vtd.rs` | 200 + 250 |
| K4 | **The read-only report** (section 7) in the laptop build | `kernel/src/arch/x86_64/laptop/`, `scripts/laptop-stick.py` | 200 + 60 |

K1 and K2 are enough for QEMU behind a `pcie-root-port`. The laptop needs
K3 too unless the report shows no `RMRR` under the NVMe's unit. No ABI
change: `PCI_INFO`'s ids already carry the class code
(`iommu.rs:1044-1052`), which is how the driver finds `01 08 02` (NVM
Express) before it claims. `abi` minor version goes up for K1, since
`PCI_INFO` then answers "may be handed out" for functions it refused
before.

Not changed: one message vector, the once-a-boot rule, 2 MiB windows,
`TRUSTED` refused by block drivers.

## 4. The driver

### 4.1 Pieces

- **`nacre-nvme`**, a new `no_std`, `forbid(unsafe_code)` crate, host-tested
  like `nacre-blk`: register layout (`CAP`, `VS`, `CC`, `CSTS`, `AQA`,
  `ASQ`, `ACQ`, doorbells at `0x1000 + (2y + k)·4<<CAP.DSTRD`); the 64-byte
  submission and 16-byte completion entries with the phase bit; Identify
  Controller and Namespace parsing (serial, model, `MDTS`, `VWC`, `NSZE`,
  `FLBAS`, `LBADS`, metadata size); PRP construction; **the command gate**
  (section 5.2); the bring-up sequence generic over a register trait; a
  fake controller for host tests. NVMe Base 2.0 and NVM Command Set 1.0
  are read when it is written; bit positions are not copied here.
- **`user/src/bin/nvme.rs`**, the program: scan, claim, bring up, serve.
- **The session loop** now in `block.rs` (range roots, presented ranges,
  `DERIVE`, `RANGE`, admit; `block.rs:276-500`) moves into `nacre-blk`
  behind a small `Device` trait (`info`, `read`, `write`, `flush`), so both
  drivers serve one protocol from one copy. `blk::sector_of` stays
  virtio's; NVMe addresses logical blocks directly.

### 4.2 Bring-up, in order

1. Scan `PCI_INFO` for class `01 08 02`. Refuse without claiming: mark
   `TRUSTED` or not handed out.
2. `PCI_CLAIM`; `DEVICE_MEMORY` for BAR0; map it.
3. **Disable the controller before any DMA is possible**: `CC.EN = 0`, wait
   for `CSTS.RDY = 0` within `CAP.TO`. Firmware left it enabled, with
   queues at physical addresses that could coincide with the IOVAs the
   driver is about to map. Bus mastering is still off here (it goes on at
   `DMA_ATTACH`, `docs/iommu.md` 12.2), so nothing stale reaches memory.
4. Allocate one memory object for admin SQ/CQ, one I/O SQ/CQ pair and the
   PRP-list pages; `DMA_CREATE`, `DMA_ATTACH`, `DMA_MAP` it.
5. Program `AQA`, `ASQ`, `ACQ`, `CC` (page size 4 KiB, which `CAP.MPSMIN`
   must allow, else refuse), `CC.EN = 1`, wait for `RDY` within `CAP.TO`.
   `CSTS.CFS` at any point retires the device.
6. Identify Controller, then the active namespace list; serve the **first
   active namespace** only. Refuse a namespace whose LBA size is not 512 or
   4096, or whose format has metadata (end-to-end protection would need
   buffers the protocol does not carry).
7. Set Features *Number of Queues* (ask for 1), Create I/O CQ (vector 0,
   interrupts on), Create I/O SQ. Bind the message (`user::message`) if the
   kernel gives one; otherwise poll, as `block` does.

### 4.3 Requests

| Protocol | NVMe |
|---|---|
| `READ` | Read, LBA = block, NLB = count − 1, PRPs into the client window |
| `WRITE` | Write, only through the gate (5.2); `FUA` not advertised at first |
| `FLUSH` | Flush (namespace) — completes at once when `VWC` is absent |
| `INFO` | logical = 2^LBADS; capacity = `NSZE`; largest transfer = min(2^MDTS · 4 KiB, 2 MiB); `VOLATILE` = `VWC` present; `FLUSH` set; identity = serial (20 bytes, `blk::ID_BYTES`) |

PRPs: the client buffer is one contiguous window, so a transfer of n pages
is PRP1 = its first page and, past two pages, PRP2 = a list page of the
rest. 2 MiB is 512 pages, so one list page always suffices.

**Retire waits for the controller to stop.** Every retire (timeout, `CSTS.CFS`,
a completion that was not asked for, an unusable controller, a failed
shutdown) clears `CC.EN` and then waits for `CSTS.RDY` = 0 within `CAP.TO`
(at most `NVME_RETIRE_PATIENCE_NS` = 3 s) before the call is answered, because the session's DMA window
is still mapped and a command the controller still runs could write into
memory the client then reuses. If `RDY` does not drop (or the registers read
all ones) the error is `Stuck`, not the cause: the driver prints, **ends
itself** (it deletes its DMA space, then `exit`: `docs/restart-r5.md`, "A driver that ends itself"), and answers nothing. The kernel destroys its budget and
turns bus mastering off (`docs/restart-r5.md` 2); root sees a driver end, so
`files` is rewired or the cascade runs as for any other end. `block` does the
same after a request that did not finish: a device reset, waiting for status
0 (1 s), and the program ends if it does not read 0 (before, it wrote
`FAILED` and answered `TIMEOUT` with the chain possibly live). The wait is part of every
worst case of the driver: a Flush 30 s + 3 s, a transfer budget 30 s + 3 s, a
shutdown 30 s + 10 s + 3 s, each under `DRIVER_CALL_WAIT_NS` (45 s), so the
client hears the answer before it gives up and reuses its buffer
(`docs/storage-waits.md`; asserts in `nacre-blk` and `nacre-nvme`). The
`Stuck` error is never turned into a reason: a partition-table read, a label
read or a zeroing step that gets it ends the program as well (it is not
"the table could not be read", which withdraws the gate and goes on to
serve). Bring-up errors that
do not retire (no active namespace, metadata, a block size the driver does
not take, `RDY` never rising) leave `CC.EN` = 1 and the admin queue as it was:
no command is outstanding (the last Identify completed) and no client exists
yet, because the bring-up fails before the driver serves anyone; the program
ends with the error and the kernel destroys its budget. There is no DMA risk
there. Those that retire (the serial or window checks) wait as above. Host tests: the
fake keeps `RDY` = 1 for N reads then drops, or never drops; no answer is
produced before `RDY` = 0. Not shown: a controller that is slow to reset
under QEMU (its NVMe resets at once, and there is no option to slow it), and
real hardware.

One request in flight (one `CALL` per request, as `block`). Deadline 5 s
**(chosen, not measured)**; a timeout retires the device for the boot, as
`block` does. NVMe could reset itself (`CC.EN` 1 → 0) without the kernel;
that recovery is later work.

Not done: multiple queues, `HMB` (a DRAM-less drive works slower without
it **(typical)**), APST and power states, Dataset Management, Write
Zeroes, namespaces beyond the first, shutdown notification (`CC.SHN`;
without it the drive counts an "unsafe shutdown" each time Nacre is
powered off, which is harmless **(typical)**).

## 5. Safety for the owner's disk

### 5.1 What could damage it

Reading cannot. Damage needs a command that changes media or the drive's
state: I/O Write, Write Zeroes, Write Uncorrectable, Dataset Management,
Copy, zone send or append, reservations; admin Format NVM, Sanitize,
Namespace Management or Attachment, Firmware Download or Commit, Security
Send (it can lock a self-encrypting drive), Set Features with Save,
Directive Send, Lockdown. Also any write the file service, `store` or `esp`
might send through the driver. A wrong LBA translation (the virtio
note's open question 4) is the same risk: a right command at the wrong
place.

### 5.2 The command gate: one function

Every submission entry, admin and I/O, is written by one function in
`nacre-nvme`, `submit(queue, entry)`, which first calls
`gate::permit(queue_kind, &entry, &window) -> bool`. That is the only
place that decides, and it is a pure, host-tested function. Admin and I/O
entries are different types (admin opcode `01h` is Create I/O SQ, I/O
opcode `01h` is Write), so a mix-up is a compile error, not a test.

- **Admin allowlist**: Identify, Get Log Page, Get Features, Create/Delete
  I/O SQ and CQ, Abort, Set Features only for *Number of Queues* with Save
  clear. Nothing else, in any build.
- **I/O, read-only build (default)**: Read and Flush. There is no
  constructor for a write entry in this build (`cfg`), so the binary
  contains no code that emits one.
- **I/O, write build**: Write additionally, only if the namespace's serial
  and NSID equal the compiled-in gate, and `[lba, lba+nlb]` lies inside its
  window. The gate is three numbers and a string the owner copies from the
  report: serial, first LBA, count. An empty gate is the read-only build.
  Flush stays allowed in the write build (the file service's commit
  protocol needs it, and a run ends with one). What the write build never
  sends, because the gate has no rule for it: Write Zeroes, Write
  Uncorrectable, Dataset Management, Verify, Copy, Compare, Format NVM,
  Sanitize, Security Send or Receive, Firmware Download or Commit,
  Namespace Management or Attachment, Directive, Lockdown, any vendor
  opcode.

Defence in depth behind the gate, none of which the gate relies on:

- The driver's kernel root range is created **read-only** whenever the
  gate is empty (`block.rs:276` creates it from `writes_refused`), so no
  writable range can be derived (`RANGE_DERIVE` refuses widening).
- `store` hands out only the Nacre-pool partition as data
  (`store/src/lib.rs:42-47`), and on an NVMe disk hands the ESP out
  **read-only**: today `esp` installs `BOOTB.EFI` into the first writable
  ESP (`user/src/bin/esp.rs:22-23`), which on the laptop would be
  Windows'. The root task does not start `esp` on the NVMe path.
- `files` formats only an all-zero partition of the pool type
  (`docs/design-files-on-disk.md` 11).
- Nacre never writes a partition table (`docs/storage.md`, "leaves out").

### 5.3 A Nacre partition on the internal disk

Requires shrinking the Windows (BitLocker) volume and creating a partition
of type `48b6bc8e-8ee2-4916-8b74-dcfd944aabca`. Only Windows should do it:
Disk Management "Shrink Volume" on C:, then `diskpart` `create partition
primary size=<MiB>` and `set id=48b6bc8e-8ee2-4916-8b74-dcfd944aabca`.
Risks:

- Shrinking a BitLocker volume online is supported by Windows **(unverified
  here)**; it moves Windows' own data. A backup and the recovery key first.
- A Windows recovery partition after C: blocks shrinking into contiguous
  space on some layouts; the new partition then sits between them, which
  is fine **(typical)**.
- The new partition is not zeroed: it holds whatever C: had there, so
  `files` will refuse to format it (correct). Zeroing it needs either a
  Windows tool writing a raw partition (easy to aim at the wrong one) or a
  one-time zeroing by Nacre inside the gate window (decision 5).
- Secure Boot off can make Windows ask for the recovery key at its next
  boot (`docs/hardware.md`). That is already the case for every Nacre boot.
- Firmware updates or Windows feature updates do not touch an unknown
  partition type **(typical; unverified)**.

### 5.4 Testing on another disk instead

Nacre has no USB storage or Thunderbolt support, so "external" means a
**second internal M.2 SSD** (if the 21A9 has a second slot,
**unverified**) or another PC. A second SSD with only Nacre on it lets
writes be tested on real hardware with the BitLocker disk read-only: the
gate names the second drive's serial and the first can never match. This
is the recommended route to any write on real hardware.

## 6. Testing in QEMU

QEMU's `nvme` is a PCIe endpoint that does its DMA through the emulated
VT-d **(unverified for QEMU 11; true of the device model's `pci_dma_*`
use)**. Lines for `scripts/test-matrix.py`, all on `q35` with
`intel-iommu,intremap=on`, a kernel built with the `block` feature and
`nvme` (6 images of 17):

| Line | Device | Checks |
|---|---|---|
| `x86-nvme-q35` | `-device nvme,serial=…,drive=…` on the root bus | bring-up, read and write a pattern, `INFO` fields, message interrupt |
| `x86-nvme-rootport` | the same behind `-device pcie-root-port` | K1 and K2: handed out `CONFINED`; a second endpoint in the same group refused |
| `x86-nvme-readonly` | read-only build, a GPT laid out like Windows' (ESP, MSR, a "basic data" partition of random bytes, recovery, a Nacre pool) | every byte of the disk image identical after the boot (host hash); `esp` not run; the GPT read and listed |
| `x86-nvme-persist`, `x86-nvme-crash` | write build, gate = the pool partition | the existing persist and kill tests; bytes outside the gate unchanged |

Host tests: the gate's allowlist (every opcode 0 to 255, admin and I/O,
both builds), window edges, the PRP builder at 1, 2, 3 and 512 pages, the
bring-up sequence against a fake register file including `CFS` and a
`CAP.TO` timeout, Identify parsing of hostile buffers (fuzz target).

What QEMU cannot show: `RMRR` (its `DMAR` has none, `docs/iommu.md`
12.5), real ACS behaviour, VMD, real timing, a drive with a volatile cache
that loses writes.

## 7. What is unknown about the laptop, and how to find out cheaply

| Unknown | From Windows (no tools, nothing written) | From the read-only report |
|---|---|---|
| VT-d on in firmware | `msinfo32`: "Kernel DMA Protection" On, or "Virtualization Enabled in Firmware" | `DMAR` present, units, `CAP`/`ECAP` (DRD, DWD, IR, EIM, QI) |
| VMD/RST hides the disk | Device Manager → Storage controllers: "Standard NVM Express Controller" (good) or "Intel RST VMD Controller" | a function `8086:9a0b`, class `0104`, and no `010802` |
| Where the NVMe sits | Device Manager → the controller → Details → "Location paths", e.g. `PCIROOT(0)#PCI(0600)#PCI(0000)` = behind root port 00:06.0 | full tree, each function's verdict and `Reason` |
| `RMRR` under the NVMe's unit | not visible | each `RMRR`, its devices and unit |
| ACS on the root port | not visible | ACS capability and control of each bridge |
| Partition layout, free space | `diskpart` → `list disk`, `select disk 0`, `list partition`; or Disk Management | GPT read by `store` (later stage) |
| BitLocker state, encryption kind | `manage-bde -status` (admin) — "Encryption Method: XTS-AES" is software, "Hardware Encryption" is the drive's own | — |
| A second M.2 slot | the 21A9's maintenance manual | — |

The report is K4: the existing laptop stick (`docs/laptop-measurements.md`)
with a mode that skips the measurements and instead writes the kernel's
PCI and `DMAR` view (already computed at boot, `iommu.rs:463-725`), plus
ACS and MSI-X capabilities read from configuration space. It reads
configuration space only: **no BAR is sized, no register written, no
function claimed**, and it carries no disk driver, as today
(`laptop/mod.rs:6-10`). The file goes to the USB stick by the existing
path. The Windows checks cost the owner five minutes and should come
first.

## 8. Stages

Line counts are estimates, code + tests.

| Stage | What | Lines | Proven by |
|---|---|---|---|
| N0 | Windows checks (section 7) | 0 | the owner's answers |
| N1 | K4, the read-only report | 200 + 60 | a file from the laptop |
| N2 | `nacre-nvme` crate with the gate; session loop moved into `nacre-blk`; `nvme` program, root bus only | 700 + 600 | host tests; `x86-nvme-q35` |
| N3 | K1 + K2: behind a root port | 230 + 370 | `x86-nvme-rootport` |
| N4 | K3: `RMRR` stage 2 (only if N1 shows an `RMRR` under the NVMe's unit) | 200 + 250 | host model; the laptop report shows the unit driven |
| N5 | Read-only on the laptop: stick builds the `block` kernel with read-only `nvme` and `store`; prints identity, GPT and a hash of LBA 0–33 | 80 + 60 | `x86-nvme-readonly`; a file from the laptop |
| N6 | Write build with the gate; `store`/root NVMe path (ESP read-only, no `esp`) | 120 + 150 | `x86-nvme-persist`, `x86-nvme-crash` |
| N7 | Writes on real hardware, on a disk the owner chooses (decision 4) | 20 | two boots, the counter |

N2 can start at once and does not depend on the laptop. N3 to N5 depend on
what N0/N1 find; N4 may be unnecessary. If N0 finds VMD on, stop after N2
and decide (decision 3).

## 9. Decisions for the owner

1. **Start with the report.** Run the Windows checks, then the read-only
   report stick, before kernel work for the laptop. *Recommend:* yes; N2
   proceeds in parallel on QEMU.
2. **Root ports without ACS.** Hand out an endpoint behind such a port
   with the whole port device and its subtrees as one group (one hand-out
   a boot), or require ACS. *Recommend:* allow without ACS under the group
   rule, as Linux's grouping does **(unverified reading of Linux)**; the
   disk's own DMA is still confined by the IOMMU, and nothing else in the
   group is ever handed out.
3. **If VMD is on.** Supporting VMD is its own design and weakens
   confinement (one requester ID for all its disks). Turning VMD off in
   firmware can make Windows fail to boot unless its driver is switched
   first **(typical)**. *Recommend:* if VMD is on, keep the laptop
   read-only-out-of-reach: no NVMe on it for now, QEMU only.
4. **Where writes on real hardware happen.** (a) Never on the laptop's
   internal disk; (b) a second SSD in the laptop or another PC; (c) a
   Windows-made Nacre partition on the internal disk. *Recommend:* (b);
   the internal disk stays read-only, enforced by the gate. (c) only
   after (b) has run, and after a full backup.
   **Owner's decision, 2026-12-21: (c).** There may be no spare SSD, so the
   first writes on real hardware go to a Windows-made Nacre partition in space
   freed by shrinking C:. Nacre never writes the partition table (no utility
   of its own: it would have to write LBA 0 to 33 and the backup table, the
   blocks no gate window may cover). The steps are `docs/laptop-write-setup.md`.
   The order stands: the read-only report stick first, a full backup, then the
   partition, then the report stick again to read its range, then a write
   stick locked to that serial number and range.
5. **Zeroing a new partition** for the first format (only for 4c or a
   reused SSD). Nacre zeroes the gate window once, under a separate
   one-time build flag, or the owner does it with a Windows tool.
   *Recommend:* Nacre, inside the gate, since the gate already bounds it
   and a Windows raw write is easy to misaim.
6. **Write gate as a build-time constant** (serial, first LBA, count),
   not a file on the stick. *Recommend:* build-time: user programs cannot
   read `NACRE.CFG` today, and a gate in the binary cannot be widened by
   anything on the disk the driver reads.
7. **Endpoints behind a hot-plug slot** (added with the review of K1/K2).
   The boot option `hot-plug-ports=00:1d.0` lets the rule hand out an
   endpoint found at boot behind a root port whose slot is Hot-Plug
   Capable; without it such an endpoint is refused (`HOT_PLUG`). The kernel
   reads the port and the endpoint again at the claim and the attach, so a
   device swapped before then is refused, but a swap after the attach is not
   watched for. *Recommend:* name no port unless the laptop's next report
   shows the drive's port as hot-plug capable; then name only 00:1d.0.

## 10. What is unverified

Everything about the 21A9's hardware: where its NVMe sits, VMD, VT-d
state, its units' capabilities, `RMRR`s, ACS, function count, whether it
has a second M.2 slot. That QEMU's `nvme` model goes through the emulated
IOMMU, and whether QEMU's `pcie-root-port` reports ACS and how its `DMAR`
scopes a root port's subtree. Windows' handling of an online shrink of a
BitLocker volume. Every line count.

## 11. As built (N1, N2)

**N1.** `scripts/laptop-stick.py --hardware-report`, kernel feature
`hw-report`, the text in `iommu/src/report.rs`
(`docs/laptop-measurements.md`, "The hardware report stick"). Unlike section 7
it does not go through the kernel's own start and the firmware-variable path:
it runs while boot services do and writes the file at once, so the machine is
never taken over and the firmware's flash is not written. The verdicts are the
kernel's rule applied to the units it would drive, not read from a running
kernel. It does not report the drive's serial number, which would take a
command to the drive.

**N2.** `nacre-nvme` (crate `nvme/`), the program `user/src/bin/nvme.rs`, the
session loop in `user/src/blockserve.rs`. Run by `scripts/test-matrix.py`
(`x86-nvme-*`). Differences from the text above:

- The session loop is in the `user` library, not `nacre-blk`: it is nearly all
  system calls, and one copy serves both drivers either way.
- The gate is stricter than 5.2: Get Log Page, Get Features, Abort and Delete
  I/O queue are refused, because nothing sends them; every field the driver
  does not set must be zero; and the gate also names the logical block size,
  so a reformatted drive does not match. A window may not cover LBA 0 to 33.
- The write build is the kernel feature `nvme-write`, with
  `NACRE_NVME_SERIAL`, `_NSID`, `_BLOCK`, `_FIRST` and `_COUNT` in the
  environment of the build. With none of them it is read-only; with some, the
  build fails.
- A transfer longer than `MDTS` is split into several commands. A timeout or a
  fatal status disables the controller.
- `store` clears write on its ranges when the disk takes none, so that a
  partition of a read-only disk can still be handed over.
- On QEMU's root bus OVMF puts the BAR above 4 GiB, where the kernel programs
  no message: the matrix asks OVMF for none above 4 GiB
  (`X-PciMmio64Mb=0`), and the crash line runs without that, polling.
- `x86-nvme-rootport` came with K1 (section 12). No fuzz target yet: Identify parsing has a
  pseudo-random host test.

What section 10 left unverified about QEMU: its `pcie-root-port` reports ACS
(SV TB RR CR UF DT, all off), and its `DMAR` scopes the port as a bridge.

What section 6 left unverified: QEMU 11.2's `nvme` does go through the
emulated VT-d (its queues are at device addresses above the machine's RAM).

## 12. As built (N3: K1, K2)

Written 2026-12-20 after the hardware report `HWREPORT-b17d50e.TXT`. It found
the drive at 05:00.0 behind root port 00:1d.0 (ACS SV TB RR CR UF, all off),
the port alone in its device and nothing else on bus 05, under unit 2
(`INCLUDE_PCI_ALL`), which has no `RMRR` device and which the kernel would
drive. So K3 is not needed for the drive; unit 0 (graphics, `RMRR`) stays as
firmware set it.

**K1, the rule** (`iommu/src/rule.rs`). An endpoint behind a bridge is handed
out only if: the bridge is a PCI Express root port (its own capability says
so) on a root bus, which the walk followed; its secondary bus is its only bus
(subordinate = secondary); it is function 0 of a device with no other
function, functions 1 to 7 of its device being asked whatever function 0's
header says (`rule::siblings`), since the walk asks them only when it says
so; the endpoint is function 0 and the only function found on that bus;
no function answers there that the walk does not list (`rule::hidden`:
functions 1 to 7 of device 0, and with ARI forwarding on, every other routing
ID); the kernel kept every function it found; and the `DMAR` table puts the
port under the endpoint's unit. Its group is then the port and itself, so the
once-a-boot rule (`SPENT`) is once a group. At the claim, once
its own checks have passed (destination free, function not held, a device
slot free: `DmaHost::pci_prepare`, after `pci_quality`, which writes
nothing), the kernel runs `rule::isolate` on the port: the ACS
control set to exactly Source Validation, Translation Blocking, Request and
Completion Redirect and Upstream Forwarding, those the capability has, every
other bit (P2P Egress Control and Direct Translated P2P among them) cleared,
then memory and bus-master forwarding, each read back; a port that does not take them refuses the claim and is marked
(`PORT_REFUSED`) for the boot. ABI 4.1: reasons `SHARED_PORT` (9),
`SHARED_GROUP` (10), `PORT_REFUSED` (11), `HOT_PLUG` (12).

The rule judges what the boot walk read. So at every claim, before anything
is written to the port, and again at `DMA_ATTACH`, the kernel reads the port
and the endpoint again (`rule::unchanged`): the vendor, device, class and
header type of each, the port's primary, secondary and subordinate bus, the
probes of `rule::hidden` and `rule::siblings`, the slot, and the ACS
capability and control (as boot left it, or as `isolate` set it); after
`isolate`, that the port still forwards. If anything differs the port is
marked `PORT_REFUSED` for the boot. Nothing is cached across claims: each
claim checks and isolates again.

A root port whose slot is Hot-Plug Capable (PCI Express capability: Slot
Implemented, and Slot Capabilities bit 6, or those reading as all ones) is
refused (`HOT_PLUG`) unless the boot option `hot-plug-ports=` names it
(decision 7); the endpoint must be there at boot to be judged at all, and
the checks above find it replaced. The boot log names each endpoint
behind a bridge and its verdict.

**K2** (`iommu/src/vtd.rs` `Contexts`, `kernel/src/arch/x86_64/iommu.rs`).
At boot, before a unit starts, `rule::context_buses` names the buses whose
endpoint the rule would hand out under it were every unit driven; each gets a
zeroed context table (bus 0 always), at most `vtd::CONTEXTS` (8) a unit,
charged to nobody. A bus without one has no root entry, and an endpoint on it
is refused (`NOT_DRIVEN`). Attach, detach and the fault brake use the table of
the function's bus.

**N3**: `scripts/test-matrix.py` `x86-nvme-rootport` (the drive behind a
`pcie-root-port` with the write build: the whole file-service test; beside it
a two-function endpoint behind a port, refused `SHARED_GROUP`, and an
endpoint behind a port that is one of two functions, refused `SHARED_PORT`)
and `x86-usb-q35-4-iommu-rootport` (`edu` behind a root port: the DMA test of
`docs/iommu.md` 12.5, a transfer inside its window, a write to a read-only
window and transfers outside the window and after the unmap refused and
counted). The block kernel runs no `edu` test, so the refused DMA is shown on
the second machine, with the same context-table path.

Differences from section 3:

- **Stricter than decision 2 as written.** A root port that is one of several
  functions of its device is refused (`SHARED_PORT`), with or without ACS,
  instead of making the whole port device one group. On the laptop that keeps
  the card reader (0a:00.0, behind 00:1c.7, whose sibling 00:1c.0 has no ACS)
  out. A port without ACS, alone in its device, is allowed (decision 2).
- A port with buses below its secondary (a switch, or buses firmware reserved
  for hot plug, as 00:07.0's 20 to 49) is refused (`BEHIND_BRIDGE`). A port
  with a hot-plug slot is refused (`HOT_PLUG`) even with one bus: 00:07.0
  (Thunderbolt) is no longer refused only because of its range. The report
  of b17d50e does not show the slot capabilities; reports from now on print
  "port slot Hot-Plug Capable" for the drive's port. If 00:1d.0's slot says
  so, the drive is refused until the owner names the port (decision 7).
- The laptop's discrete GPU (01:00.0, behind 00:01.0) has the drive's shape
  and is "may be handed out, confined by unit 2", as the rule is designed.
  Nothing drives it.

Host tests: `iommu/tests/rule.rs` (the laptop's tree from its report, and the
negative cases: a switch, a port with other functions with and without ACS, a
second endpoint in the group, a hidden function and ARI, an incomplete list,
a PCI bridge, a port with reserved buses, a port the walk did not follow,
`RMRR` on the endpoint, on the port and under the unit, an undriven unit, a
`DMAR` that contradicts itself about the path, a port that does not take ACS
or bus mastering), `iommu/tests/vtd.rs` (a function on bus 5 attached in its
bus's table against the model unit; the same number on bus 0 and bus 6
blocked).

Not shown by any test here, only by the laptop: that its root port takes the
ACS settings and forwards; that its unit 2 confines the drive's requests on
bus 05 (and refuses a request outside the window); that the drive's MSI-X
message arrives through unit 2's interrupt table; that 00:1d.0's ACS Source
Validation stops a forged requester ID; the unit's real invalidation timing.

## 13. Open items from the review of K1/K2

An independent review of K1/K2 (2026-12-20) found no escape on the laptop's
topology. Its findings 1, 2, 3, 4, 6 and 7 are fixed (section 12: the checks at
the claim and the attach, the hot-plug slot, `rule::siblings`, the ACS
control written whole, the port set up after the claim's own checks). One
stays open:

- **Finding 1: which drive the driver claims. Fixed.** The driver still
  claims the first function of class 01:08:02 it is shown (the root cannot
  tell the drives apart before Identify, which needs the claim), but it now
  stops before it serves anything. `Controller::start_pinned` reads Identify
  Controller first; when the build has a gate and the serial is not the
  gate's, or the build names `NACRE_NVME_EXPECT_SERIAL` (optional, off by
  default, read-only builds too) and the serial is not that, the controller
  is switched off with no further command: no Identify Namespace, no queue.
  After Identify Namespace, a write build also needs the NSID and block size
  to be the gate's and the window to lie inside the drive; otherwise it is
  switched off before the queue count is set. The driver then exits
  (`nvme: its serial number is not the one this build names`), and a
  drive that is not the named one is no longer served read-only. Tests: the
  `nacre-nvme` controller tests with a fake of another serial, NSID, block
  size or too small a drive (only Identify, nothing on the I/O queue, the
  controller disabled), and `x86-nvme-other-drive` in the matrix. The report
  stick is unchanged. With a second SSD the function claimed is still the
  first, so the claim of the other drive is spent for the boot.
- **Finding 5: a lone root port with no ACS capability** is allowed
  (decision 2): the group rule alone holds, with nothing that stops a forged
  requester ID at the port. It stays allowed unless the owner decides
  otherwise; the laptop's drive port has ACS.

## 14. As built (N5)

The read-only report stick (`docs/laptop-measurements.md`, "The NVMe report
stick"): `scripts/laptop-stick.py --nvme-report`, kernel feature `nvme-report`
(`kernel/src/arch/x86_64/nvmereport.rs`), the `nvme` program with argument 2,
the text and the hash in `nvme/src/report.rs`. Differences from the table in
section 8:

- It is not the `block` kernel with `store`: the image holds `nvme` and a
  marker, and the root task starts the driver alone. `store`, `bound`, `files`
  and `esp` each try writes (refused ones too) and read more than LBA 0 to 33.
- The driver is not a server in this mode: it reads 34 blocks itself, hashes
  them, prints `nvr:` lines, and disables the controller. The kernel keeps
  those lines (and its own `pci`/`iommu` lines) as they pass the console, saves
  them in the firmware's variables (`varstore.rs`, taken out of the measuring
  stick's `store.rs`) and writes them at the next boot, as the measuring stick
  does.
- The write build is excluded three ways: the stick script's features and
  environment, a `compile_error!`, and a check of the built image for the
  driver's `driver build:` line (`check_read_only`).
- Tests: host tests in `nvme/src/report.rs` and `gate.rs`; the three QEMU runs
  of `scripts/test-laptop-stick.py --nvme-report`; the CI job `nvme-report`.
  Unproven: a failure in the middle of a run (nothing injects one), a 4 KiB
  drive under QEMU, and everything on the laptop.

## 15. The first-write path: review findings (B1, B2, S1 to S6)

An independent review of the path to the laptop's first write (2026-12-21)
found the following, all fixed. The window the stick is built with is a number
the owner copies out of a report; these make the drive itself say it is right.

**B1, the partition table guard** (`nvme/src/guard.rs`, `table_check` in
`user/src/bin/nvme.rs`). In the `nvme-write` build, after Identify and before
the driver lets itself write, it reads the primary GPT (LBA 1 and the entry
array; 33 blocks of 512 bytes, 5 of 4096) and the backup (the entry array and
the header in the last LBA), through the read path, and requires: both headers
a GPT's (signature, revision, size, CRC, their own and their twin's LBA, the
entries where the tables put them, 128 entries of 128 bytes), both entry
arrays' CRCs right and the arrays and headers agreeing, every entry inside the
usable blocks, **exactly one** entry of the Nacre type whose first and last
block are the gate's `first` and `first + count - 1`, no other entry
overlapping the window, and `first + count` no later than the backup array's
first block (`blocks - 33` on 512-byte blocks, `blocks - 5` on 4096). When any
check fails the controller's gate is withdrawn (`Controller::withdraw_gate`),
the console says why (`nvme: WRITE GATE WITHDRAWN: ...`), and the driver serves
read-only: the disk range is read-only, no Write is admitted. Tests: the
`guard` unit tests (every damaged byte of both tables, off-by-one windows on
both sides, several Nacre entries, overlap, 4096-byte blocks, hostile bytes);
the matrix's `x86-nvme-offbyone`.

**B2, the zeroing stick** (kernel feature `nvme-zero`, driver feature
`nvme-zero`, `nvme/src/zero.rs`, `zero_run` in the driver, `nvme_zero` in the
root task). A kernel of its own that runs the driver with argument 3 and
nothing else: no store, files or bound. The driver passes B1 or stops; stops
if either end of the window holds a Pearl label (`nacre_fs::format::LABEL_MAGIC`,
the label `files::open` looks for), so a formatted pool is never wiped (one from
before format version 3 has another label, and is); writes
zeros in commands of at most the controller's largest transfer through
`Controller::write` (every command is the gate's to judge); sends Flush; reads
the whole window back and checks every byte is zero; prints `nvz: complete`;
and shuts the drive down (S3). Nothing is kept of a run that was cut, so the next
start does all of it again, over a zero window too; after one that ended it finds
the new volume (below) and stops. The two builds never share an
image: `laptop-stick.py` refuses either's kernel if it holds the other's driver
line (`driver build: write ...` against `driver build: zero (...)`), and the
kernel does not compile with both features. Tests: the `zero` unit tests
against the fake controller (chunking covers the window exactly, order of
write, flush and read-back, a nonzero read-back, a window the gate does not
name, no gate); the matrix's `x86-nvme-zero` (an empty volume and zeros
afterwards, every byte outside the window unchanged, started again, a label at
either end, tables one block off).

**B2 since 2027-01-02: it asks, and makes the volume.** Until then the stick
zeroed the window as soon as it was started, and a second stick made the volume.
Now the kernel carries the `console` program too, which the driver is lent, with
the generator to read, and nothing else is added. Before the first write the
driver says the drive, the window and what it holds (`clear::look`) and waits for
one line, the window's size and `ERASE` (`nacre_nvme::zero::Consent`; three
tries, ten minutes each); without it nothing is written. What stops it is
wider than the label's first bytes: any label or root record of the present
format, or of a later one, and a label that cannot be read. The one exception is
a label with both root rings all zero, which is a volume whose making was cut and
which holds no file (`files::open::may_format`). After the read-back it makes an
empty volume with `Fs::format`, through the same `Controller::write` and gate, and
opens it. **Why one stick and not two**: it saves a start of the laptop, adds no
writer and no program that serves, and the format follows a read-back that has
just seen every block zero; the serving kernel goes on formatting nothing.
`laptop-stick.py` refuses a revision whose zeroing stick does not ask. Tests:
`x86-nvme-zero` (the line typed on the PC's keyboard), `x86-clear-stick` (other
lines, Ctrl-C, another serial number, two Nacre partitions, power cuts while it
zeroes and while it makes the volume), `x86-everyday-laptop` (20 GiB with a volume
of the first format).

**S1, Flush.** Flush stays allowed in the write build; the documents that said
"no Flush" for it now say what is true: the write build sends no Write Zeroes,
Dataset Management, Format, Sanitize, Security, Firmware or Namespace
Management command (`gate.rs`; section 5.2). The read-only report build still
sends no Flush.

**S2, ranges.** The driver's root range over the disk is read-only; a second
root covers the window alone and is writable; `RANGE` derives a writable range
from the second only (`user/src/blockserve.rs`, `Roots`). A request for a
writable range outside the window is refused by the kernel, as widening is.
A client that presents no range has the whole disk to read, and the
storage manager is one (it proxies the pool's writes). So the driver also
checks every Write, ranged or not, against the window root's blocks
(`nacre_blk::inside`, in `serve`): a write that leaves the window is answered
`READ_ONLY` before any command is built. (Until the review's finding 2 this
rested on the command gate alone.) The driver's own gate (`Controller::write`) judges every Write regardless.

**S3, a clean end.** A write or zero run ends with Flush, `CC.SHN` = 01b, a
wait for `CSTS.SHST` = 10b (`Controller::shutdown`; at most 10 s), and the
console line `safe to power off`. In the serving stick the root task sends the
driver `SHUTDOWN` (`nacre_blk::op::SHUTDOWN`, accepted only on the capability
badged `SHUTDOWN_BADGE`, which only the root task makes: the kernel lets a
holder add a badge once, so every client (store, bound, the restarted file
service) holds the driver's endpoint already badged `CLIENT_BADGE` and cannot
derive the shutdown badge from it; only the root task keeps the unbadged one.
`bound`'s test requires both that the derive fails and that a `SHUTDOWN`
sent with the client's badge is refused) after the second
reader, and also when a step fails on the way. The read-only build answers
`UNSUPPORTED` and is ended as before. A drive that does not report shutdown
within 10 s is said not to have.

**S4, the stick script** (`scripts/laptop-stick.py --nvme-write REPORT.TXT REV`,
`--nvme-zero REPORT.TXT REV`). The window is parsed out of the read-only
report (`parse_report`), never typed: it refuses a report that is not the whole
read-only report with good CRCs, one without exactly one Nacre-type partition,
a window under LBA 34 or reaching the backup GPT, or any other partition
overlapping it. It builds with the report's serial, namespace, block size, first
block and count and no other `NACRE_NVME_*` variable, then requires the built
image to hold the build's line and the gate's own text
(`nacre-gate: serial=... nsid=... block=... first=... count=...;`,
`nacre_nvme::gate::GateText`) exactly once and equal to the report's.
`scripts/test-write-stick.py` tests all of it.

**S5, the matrix.** `x86-nvme-laptop`: a sparse disk of 2000409264 blocks with
the laptop's partition layout, the gate of a Nacre partition at the laptop's first block and cut to 1 GiB
(the laptop's is 20 GiB; a 20 GiB pool took a guest over seven minutes a boot
under TCG, which a CI job cannot hold), the file-service test and kills among durable commits, and a digest of
every nonzero block outside the window compared after each boot.
`x86-nvme-zero`: the zeroing stick on the same layout with a 32 MiB window of
random old data. `x86-nvme-offbyone`: the gate off by a block (and by a pool
block) from the table, which must come up read-only.

**S6, the before and after report** (`docs/laptop-measurements.md`): the report
stick also hashes the backup GPT, the whole recovery, EFI system and reserved
partitions, and 64 blocks on each side of a Nacre partition.

**Smaller items.** `Controller::hw` exists only for tests; `Machine` in the
driver is no longer `Copy` (the report keeps its own and lends it); a Flush may
take 30 s (other commands 5 s); `gate::permit` has a property test over random
entries, drives and gates (permitted means Read, Flush, or a Write the gate
names the drive for and whose every block is in the window and on the drive);
the driver's log says whether the DMA mark is confined or WEAKER.

**Not done.** The guard reads the tables once, at start: a table changed while
the stick runs is not noticed (the gate's numbers are constants, so the window
cannot move; the table can). Fuzzing `gate::permit` with `cargo fuzz` was not
done because entries are `pub(crate)`; the property test above takes its place.

## 16. In `full`

`docs/design-one-kernel.md` 11. The driver, its gate (5.2) and its checks are
unchanged: `full` carries the build with no Write command, and
`full-nvme-write` the one `nvme-write` carries, with the same five variables.
The one addition to the program is a test hook, in `full-nvme-crash` alone: it
ends before a write of a marked block.
