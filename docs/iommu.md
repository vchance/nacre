# IOMMU and DMA devices

Status: its open questions were decided by the owner on 2026-12-15
(docs/review-2026-12-15.md section 12e). Stage 1, Intel VT-d, is designed in
section 11 and built; section 12 says what exists, where it differs from
section 11 (section 12 then stands), and what has not been run. Follows
docs/devices.md section 5 and uses the teardown and revocation of
docs/teardown.md and docs/revocation.md.

Statements about hardware carry a source ([n], section 10). Those marked
**(unverified)** are from memory or judgement and have not been checked.

## 1. Fixed (owner)

- No program gets a DMA-capable device until the kernel controls an IOMMU.
- **Trusted DMA** (a boot option naming devices, off by default, reported) is
  only for hardware that has no IOMMU. One the kernel cannot drive yet does not
  count as none.

Behind an IOMMU a `virtio` driver is an ordinary driver. The kernel-side
`virtio` transport once proposed in ARCHITECTURE.md section 10 is withdrawn
(owner, 2026-12-15: user-space drivers only); question 4 covers machines
without an IOMMU.

## 2. The hardware

All three translate a device's addresses through tables the kernel writes,
looked up by the device's identity on the bus, and report refused accesses.

| | Intel VT-d [1][2] | AMD-Vi [3] | Arm SMMUv3 [4] |
|---|---|---|---|
| Found by | ACPI `DMAR` | ACPI `IVRS` | device tree `arm,smmu-v3` [5] (ACPI `IORT`) |
| Device named by | requester ID (bus, device, function) | device ID | StreamID |
| Device table | root and context tables | device table | stream table |
| Invalidate, then wait | queued invalidation, wait descriptor (older: registers) | command buffer, `COMPLETION_WAIT` | command queue, `CMD_SYNC` |
| Faults | fault records **(unverified)** | event log **(unverified)** | event queue |
| Interrupt remapping | in the same unit; may be absent | per-device table in the same unit | not the SMMU: the GIC ITS |

**Before the kernel turns it on**, a device that can master the bus may write
anywhere. An SMMUv3 that is off passes or aborts according to `SMMU_GBPA`,
which Linux sets to abort when it finds the unit already running [4]. Firmware
may leave devices writing into memory it reserved for them (VT-d `RMRR` [2],
AMD `IVMD` [3], Arm `RMR` [4]). A `DMAR` flag says whether firmware kept
pre-boot DMA to those regions [2].

**Also out there, not planned:** SMMUv2 (older Arm servers and phones
**(unverified)**) and `virtio-iommu` (a paravirtual one [7]).

### Interrupts

A message-signalled interrupt is a memory write, so a device that can write can
forge one.

- **x86.** A one-word write to `0xFEExxxxx` is an interrupt and does not go
  through DMA translation; only interrupt remapping checks it [1]. With
  remapping, each table entry can require a requester ID [6], and old
  "compatibility format" messages must be blocked [1].
- **Arm.** The write *is* translated by the SMMU, so the driver's DMA space
  holds a mapping of the interrupt doorbell, made by the kernel [4]. A GICv3
  ITS tells devices apart by ID, which Linux counts as isolated; its GICv2m
  driver makes no such claim [8]. On GICv2m any device that reaches the
  doorbell can raise any of its interrupts **(unverified)**.

## 3. Discovery

The kernel reads these itself; the root task cannot be trusted to say what
confines a device.

- **x86:** `DMAR` or `IVRS`, found as the MADT is today
  (`kernel/src/arch/x86_64/acpi.rs`). `MCFG` gives PCI configuration space.
- **AArch64:** the device tree: `arm,smmu-v3` nodes, and `iommus` or
  `iommu-map` saying which device goes through which, with `msi-map` for the
  ITS **(unverified)**.

A machine with no such table or node has no IOMMU as far as the kernel can
tell. That includes a PC with VT-d switched off in firmware setup.

**PCI comes first.** Every device worth confining here is a PCI function
(the `pci` crate enumerates; the kernel uses it from stage 1, section 11). The kernel keeps configuration space: a driver that
could write it could move its registers over something else or aim its
interrupts. The kernel enumerates, assigns or checks the BARs, and sets bus
mastering; a driver gets its BARs as device memory.

**Isolation groups.** Functions the hardware cannot tell apart (behind a
PCIe-to-PCI bridge) or that can reach each other without passing the IOMMU
(several functions, or switch ports, without ACS) are handed out together or
not at all [9]. ATS, which lets a device present already-translated addresses,
stays off.

## 4. Capability model

| object | means | made by |
|---|---|---|
| **Device** | one isolation group | device control |
| **DMA space** | a table of device addresses, paid for by a budget | a budget with `SPEND` |
| **Message interrupt** | one vector of a device | the device capability |

- `DMA_ATTACH (space, device)`: the device sees what the space maps, and
  nothing else. A device is in one space; several devices may share one if
  their driver asks. Until attached, and after detach, it is blocked.
- `DMA_MAP (space, memory, address, rights)`: like `MAP_INTO`. The memory must
  be a memory object the caller holds; the device may write only with `WRITE`.
  Never page tables, kernel memory or device memory (no device-to-device).
- The driver chooses the device address. It never learns a physical one. The
  interrupt range and any reserved range answer `INVALID`.
- The tables, like all kernel memory, come from the space's budget. No space
  maps them.
- **Interrupts.** `INTERRUPT_BIND` and `ACK` work as for lines. The kernel
  writes the remapping entry (IRTE, or ITS mapping), tied to the device's ID,
  and programs the message. A driver that scribbles on its own MSI-X table can
  then only raise or lose its own interrupts.
- **The mark.** A trusted-DMA device capability says so, and needs no space.
- **Faults** are counted per device and may be bound to a notification. The
  first blocks nothing else; a storm is logged at a limited rate.

## 5. Invalidation, revocation, teardown

The IOMMU caches translations, so it is a second TLB, and the same rule holds:
**a frame is not reused until the invalidation has completed.**

Unmap is: clear the entry, queue the invalidation, queue the wait, see it
done. That writes already in flight have landed by then, on each of the three,
is **(unverified)** and must be settled from the specifications. Tables the unit reads without
snooping the caches (VT-d `ECAP.C`, SMMU `IDR0.COHACC` [2][4]) are cleaned
from the cache first.

| event | effect |
|---|---|
| `DELETE` or `REVOKE` of the memory capability a mapping was made through | unmapped from the DMA space; returns after the wait |
| memory object destroyed | unmapped from every space, as from every program |
| `DELETE` or `REVOKE` of a device capability | bus mastering off, device reset, detached to blocked, interrupts removed |
| driver's domain ends | first, in the same hold and before any capability goes (so before any waiting client is woken `GONE`), every space it is the last to hold, and every function it is the last to hold, is detached: bus mastering off, context cleared, invalidation waited for. Holders that are ending or doomed do not count, and a trusted function is told to stop mastering (no IOMMU, nothing drained). A space or function a live domain also holds stays attached, and windows made through the driver's own capability stay mapped until the freeing steps. Then its capabilities go, so the rows above; windows and tables follow in steps, with no device left to wait for (`docs/restart-r5.md`, "Ordering") |
| `DESTROY` of a budget | devices first, then mappings, then the space |

- Revocation keeps its rule: the device may use the memory until the walk
  reaches the mapping, never after `REVOKE` returns.
- Each step stays bounded. An unfinished wait is like a thread still running on
  another core: the step says so and the caller comes back. No lock is held
  across the wait.
- **If the wait never completes**, the frames are never returned to the budget
  and the device is marked broken. Leaking is safe; reusing is not.
- **A device that cannot be reset** stays blocked for good once its driver is
  gone, rather than going to a new driver with old work queued.

## 6. Testing in QEMU

| machine | options | notes |
|---|---|---|
| x86 `q35` | `-device intel-iommu,intremap=on` | `caching-mode`, `aw-bits`, `scalable-mode` vary it [10] |
| x86 `q35` | `-device amd-iommu,dma-remap=on` | **DMA remapping is off by default** [11] |
| AArch64 `virt` | `-machine virt,iommu=smmuv3,gic-version=3` | covers the PCIe bus only; stage 1 by default [12][13] |

- **A `virtio` device bypasses the IOMMU unless it has `iommu_platform=on`**
  (add `disable-legacy=on`) [14]. So the kernel must not take the IOMMU's word
  for it: it hands out a `virtio` function only if the device offers
  `VIRTIO_F_ACCESS_PLATFORM`.
- `virtio-mmio` devices, which `virt` also has, are not behind the SMMU [12].
  Use `-pci` devices.
- `-device edu` does DMA to any address it is told [15], which makes the
  negative tests: unmapped, read-only, revoked, and after `DESTROY`, each must
  fault and leave memory unchanged.
- A QEMU pass says the tables are right, not that hardware caches them as
  expected: missing invalidations and cache cleans can pass. `caching-mode`
  and host tests of the command sequences catch some **(unverified)**.
- Whether the emulated SMMU and ITS work under HVF on the Mac is
  **(unverified)**; TCG is the fallback, and x86 is TCG there already.

## 7. Hardware without one

| machine | IOMMU |
|---|---|
| Pi 4, 400, CM4 (BCM2711) | none in Linux's device tree [16]: trusted DMA applies |
| Pi 5 (BCM2712) | **partial**, see below |
| Pi 3, Zero 2 and older | none **(unverified)** |
| PCs | usually have VT-d or AMD-Vi; often a firmware setting **(unverified)** |
| VMs | only if the hypervisor offers a virtual one; many do not **(unverified)** |

**Pi 5** has small IOMMUs of Broadcom's own, for display, camera and similar
blocks, including some on the RP1 I/O chip. The external PCIe slot has none,
and RP1's USB and Ethernet have no `iommus` property [17]. Addresses below a
unit's window pass straight through [18]. It is not an SMMU and needs its own
driver. So it "has an IOMMU" that does not confine the devices worth handing
out (question 2).

## 8. Build order

1. **PCI:** ECAM, enumeration, bus mastering off, BARs as device memory.
2. **Discover and block.** VT-d: parse `DMAR`, turn translation on with every
   device blocked, log faults. From here the kernel refuses the trusted-DMA
   option on this machine. Test: `edu` writes and nothing changes.
3. **Interrupts:** remapping, message interrupt objects.
4. **DMA spaces:** map, unmap, invalidate, revoke, destroy. Host tests, loom
   for unmap against map and `DESTROY`, the fuzzers learn the calls.
5. **First driver:** `virtio-blk-pci` in the matrix.
6. **SMMUv3** with the ITS, then **AMD-Vi**, then a real PC.

The trusted-DMA option needs only step 1 and can be built when a Pi 4 driver
wants it. A PC with no IOMMU needs it too.

## 9. Open questions (owner)

1. **Which IOMMU first?**
   (a) VT-d: a table to parse, no new interrupt controller, real laptops.
   (b) SMMUv3: the first architecture, but needs an ITS driver too, and the Pi
   gives no real hardware to try it on.
   *Recommended: (a).*
2. **Pi 5, and any machine where some devices have no IOMMU in their path.**
   (a) The machine has an IOMMU, so no trusted DMA; those devices wait for
   good. (b) The rule is per device: one with no unit on its path may be named
   in the boot option. One behind a unit the kernel cannot drive still waits.
   *Recommended: (b). The risk is the Pi 4's, and there is nothing to wait
   for. Confirm from hardware documentation that the path has no unit first.*
3. **No interrupt isolation** (VT-d or AMD-Vi without remapping, GICv2m).
   (a) Refuse DMA devices there. (b) Give them out, marked weaker.
   *Recommended: (a). No trusted option either: the machine has an IOMMU.*
4. **A VM with no virtual IOMMU** — is that "hardware that has no IOMMU"?
   (a) Yes: trusted DMA applies, and the driver is in the trusted base. (b) No
   DMA devices in such VMs. (c) Build a kernel `virtio` transport for them.
   *Recommended: (a). (c) is a second driver model, and (b) leaves most VMs
   without disk or network.* **Decided (owner, 2026-12-15): not (c)**; named
   trusted-DMA devices are the model where there is no IOMMU (ARCHITECTURE.md
   section 10), which is (a).
5. **A device with a firmware-reserved region** (`RMRR`, `IVMD`, `RMR`).
   (a) Do not hand it out. (b) Map the region into the driver's space, which
   lets its device reach firmware memory. (c) Ignore the region and let the
   firmware's use fault.
   *Recommended: (a) until a wanted device has one.*

## 10. Sources

Read 2026-12-14. "Linux" and "QEMU" are their master branches unless noted.

1. Intel, VT-d Architecture Specification,
   <https://cdrdv2-public.intel.com/671081/vt-directed-io-spec.pdf> (seen
   through search excerpts, of an earlier revision than the current one).
2. Linux `drivers/iommu/intel/iommu.h`, `dmar.c`.
3. Linux `drivers/iommu/amd/init.c`, `amd_iommu_types.h`.
4. Linux `drivers/iommu/arm/arm-smmu-v3/arm-smmu-v3.c`. The SMMUv3
   specification (Arm IHI 0070) was not read.
5. Linux `Documentation/devicetree/bindings/iommu/arm,smmu-v3.yaml`.
6. Linux `drivers/iommu/intel/irq_remapping.c` (`set_irte_sid`).
7. QEMU `hw/arm/virt.c` (`virtio-iommu-pci`).
8. Linux `drivers/irqchip/irq-gic-v3-its.c`, `irq-gic-v2m.c`
   (`IRQ_DOMAIN_FLAG_ISOLATED_MSI`).
9. Linux `drivers/iommu/iommu.c` (`REQ_ACS_FLAGS`, group formation).
10. QEMU `hw/i386/intel_iommu.c`, `x86-iommu.c` (properties).
11. QEMU `hw/i386/amd_iommu.c`.
12. <https://www.qemu.org/docs/master/system/arm/virt.html>, `hw/arm/virt.c`,
    `docs/bypass-iommu.txt`.
13. QEMU `hw/arm/smmuv3.c`.
14. QEMU `hw/virtio/virtio-bus.c`.
15. QEMU `docs/specs/edu.rst`. It limits addresses to 28 bits unless
    `dma_mask` says otherwise.
16. Linux `arch/arm/boot/dts/broadcom/bcm2711.dtsi`, `bcm2711-rpi-4-b.dts`.
17. `raspberrypi/linux`, branch `rpi-6.12.y`: `bcm2712.dtsi`,
    `bcm2712-ds.dtsi`, `bcm2712-rpi-5-b.dts`.
18. `raspberrypi/linux`, `drivers/iommu/bcm2712-iommu.c`.
19. Intel, *Virtualization Technology for Directed I/O Architecture
    Specification*, revision 4.0, June 2022, order number D51397-015 (the
    document [1] links to), read as text 2026-12-15: sections 3.4, 3.15,
    5.1, 6.1, 6.2.2.1, 6.5, 6.8, 6.9, 7.2, 7.3, 8.1 to 8.5, 9.1, 9.3, 9.8,
    9.9, 11.4. Revision 5.x was not read.
20. Linux v6.6 `drivers/iommu/intel/iommu.c`, `iommu.h`, `dmar.c`,
    `irq_remapping.c`; `include/acpi/actbl1.h`.
21. QEMU v9.2.0 `hw/i386/intel_iommu.c`, `intel_iommu_internal.h`,
    `x86-iommu.c`, `acpi-build.c` (`build_dmar_q35`), `hw/misc/edu.c`,
    `docs/specs/edu.rst`.

## 11. Stage 1: Intel VT-d (design, 2026-12-15; written before the code)

What stage 1 builds, what it chose where sections 3 to 5 left a choice, and
why. Specification sections are of [19], revision 4.0; Linux is v6.6 [20],
QEMU v9.2.0 [21].

### 11.1 Settled from the specification

- **Frame reuse (section 5, review 8.4).** An IOTLB invalidation that asks
  for *Drain Reads* and *Drain Writes* completes only when requests the unit
  had already translated are committed: "A write request to system memory is
  considered drained when the effects of the write are visible to processor
  accesses"; for the register interface "draining must be completed before
  hardware clears the IVT field", for the queue "before the next Invalidation
  Wait Descriptor (inv_wait_dsc) is completed" ([19] 6.5.4). A page-selective
  request drains only "requests with untranslated address overlapping the
  address range specified ... and to the specified domain", which is the range
  just unmapped. Draining is optional hardware (`CAP.DWD`, `CAP.DRD`, [19]
  11.4.2). **Rule: the kernel drives only a unit that reports both**, asks
  for both on every invalidation that follows an unmap or a detach, and
  releases a frame only after the completion. Linux asks only for write
  draining on the register path ("`if (cap_write_drain(iommu->cap)) val |=
  DMA_TLB_WRITE_DRAIN;`", `__iommu_flush_iotlb` [20]); a read still in
  flight would hand the device the next owner's data, so here both.
  Draining says nothing of requests to peers ([19] 6.5.4), which is why no
  device memory is ever mapped for a device (11.4).
- **A not-present entry made present** needs no invalidation unless the unit
  caches such entries (`CAP.CM`, which only emulations report, [19] 6.1) or
  buffers writes (`CAP.RWBF`, [19] 6.8). The kernel invalidates after a map
  when `CM` is set, flushes the write buffer when `RWBF` is, and domain
  number 0 is never used ("Software must not use domain-id value of zero when
  CM is Set", [19] 9.3).
- **A context entry changes** only between not-present and present, never
  present to present, so the 16-byte atomic write of [19] 6.2.2.1 is not
  needed: the high half is written first, the low half (with `P`) last, and
  on the way out `P` is cleared first. After either: context-cache
  invalidation for the device, then IOTLB invalidation for the domain, in
  that order ("software must serially invalidate the context-cache ... and
  the IOTLB", [19] 6.2.2.1).
- **Interrupts** ([19] 3.15, 5.1): a one-DWORD write to `FEEx_xxxx` is an
  interrupt whatever the DMA tables say, so the range is refused as a device
  address and only interrupt remapping confines it. With remapping on and
  `GCMD.CFI` clear, compatibility-format requests are blocked ([19]
  5.1.2.1). The unit's own fault interrupt is not remapped ([19] 5.1.6).
- **Fault recording can be turned off per device**, present or not: "FPD ...
  is evaluated by hardware irrespective of the setting of the present (P)
  field" ([19] 9.3). That is the storm brake (11.6).

Not verified: nothing of this was run on hardware; the behaviour of real
units with `RWBF` set; and whether any shipping unit lacks `DWD`/`DRD`
(Linux's handling of their absence suggests some old ones do).

### 11.2 Discovery (ACPI `DMAR`)

The kernel finds `DMAR` through the XSDT or RSDT as it finds the MADT, and
`MCFG` the same way. A new crate, `iommu` (no `unsafe`, host-tested and
fuzzed like `pci`), parses the table from a byte slice ([19] 8.1 to 8.5):
the host address width and flags, each `DRHD` (segment, register base,
`INCLUDE_PCI_ALL`, device scopes), each `RMRR` (range and scopes) and each
`ATSR` (kept only to be counted: ATS stays off). Other structure types are
skipped by their length. Every length is checked against what encloses it,
a zero or short length ends the walk, and there are fixed upper counts (8
units, 16 reserved regions, 64 scope entries each with paths of at most 8
steps): a table that exceeds one is not believed at all, since a kernel that
missed a unit or a reserved region would hand out what it must not.

- **Which unit a function is under**: a scope entry of type *PCI Endpoint*
  or *PCI Sub-hierarchy* whose path, walked from its start bus through the
  bridges' secondary bus numbers as firmware left them, ends at the function
  or at a bridge above it; else the segment's `INCLUDE_PCI_ALL` unit. QEMU
  lists every function of the root bus explicitly and sets no
  `INCLUDE_PCI_ALL` (`build_dmar_q35` [21]).
- **No `DMAR`**: the machine has no IOMMU as far as the kernel can tell
  (section 3). A `DMAR` that does not parse: it has one the kernel cannot
  drive, and nothing is handed out or trusted.

### 11.3 What the kernel does with a unit

In `kernel/src/arch/x86_64/iommu.rs`, through the `iommu` crate's register
logic (generic over register access, so the host tests run the same
sequences against a model of the hardware):

1. Reads `VER`, `CAP`, `ECAP`. Refuses the unit ("cannot be driven yet") if
   it lacks a 39- or 48-bit second-stage width (`SAGAW`), draining, fewer
   domains than the kernel's spaces, or registers above 4 GiB. A refused
   unit is left as firmware left it and every device under it waits.
2. Root table: one frame; a context table for each bus that has a function,
   at boot, from the kernel pool, charged to nobody (at most 257 frames).
   Every context entry not present: **every device blocked**. (As built:
   bus 0 only, and a unit with an `RMRR` device is not taken; section 12.)
3. Invalidation: the queue ([19] 6.5.2) when `ECAP.QI`, else the registers
   ([19] 6.5.1; not on a unit of major version 6 or more, which refuses
   them, [19] 11.4.6.1). The queue is one frame of 256 descriptors; each
   request is followed by a wait descriptor with a status write, and the
   kernel polls the status word, a bounded number of times (11.7).
4. `SRTP`, global context and IOTLB invalidation, then `TE`; each command
   waits for its status bit ([19] 6.9, 11.4.4).
5. Faults: `FECTL`, `FEDATA`, `FEADDR` aimed at a vector of core 0's.
6. Interrupt remapping, if every unit has `ECAP.IR` and the queue, and every
   I/O APIC the kernel uses is in a unit's scope: one table of 256 entries
   shared by the units ([19] 6.10), `SIRTP`, global interrupt-entry-cache
   invalidation, `IRE`, with `CFI` clear. The I/O APIC entries the kernel
   programs become remappable-format entries ([19] 5.1.5.1) whose table
   entry requires the I/O APIC's own source ID (`SVT` = 01, [19] 9.9), so a
   device cannot raise the keyboard's or the serial port's interrupt. No
   `MESSAGE` gives a claimed function one entry that accepts only its
   requester ID. Without that call a device can raise no interrupt; without
   remapping it can forge any, which is the mark `WEAKER`.

Second-stage tables are four levels when the unit has the 48-bit width and
three otherwise; the kernel uses 39 bits of device address either way, so the
fourth level is one table with one entry.

### 11.4 The capability model as built

The model of section 4, with these choices:

| object | kind | made by | paid by |
|---|---|---|---|
| **PCI function** | device object, in a device slot like device memory | `PCI_CLAIM (control, address)` | nobody (a device slot) |
| **DMA space** | new | `DMA_CREATE (budget)` | the budget: its tables and its window list |

- **Isolation groups, the rule** (section 3, conservatively): a function is
  handed out only if it is an endpoint (header type 0) found at boot **on a
  root bus** (no bridge above it), **function 0 of a device with no other
  function**, and not a host bridge. Then its group is itself: its requester
  ID is its own, and nothing reaches it or is reached by it except through
  the root complex, which remaps. Anything behind a bridge, and any
  multi-function device, waits for ACS support. (Since ABI 4.1 an endpoint
  alone behind a root port alone in its device is handed out too:
  `docs/design-nvme.md` section 12. How "no other function" is found out:
  section 12.2.) The root ports of Intel's 100 and 200
  series chipsets have their ACS control at another offset, and are written
  there (`docs/design-shared-ports.md` 3.4). Handing out behind root ports
  that share a device is in `iommu::ports`, which the kernel does not use yet
  (the same document, 6.5). ATS stays off (context
  entries have translation type 00, which blocks translated requests, [19]
  9.3).
- **The IOMMU path, the rule**: the function is under exactly one unit the
  kernel drives, and no `RMRR` names it or a bridge above it (owner, 12e.4).
  Then it is handed out **confined**; **weaker** too if interrupt remapping
  is off (owner, 12e.3). If there is no `DMAR`, or there is one and no unit
  covers the function (owner, 12e.2), it is handed out only if the boot
  option names it, **trusted**. Under a unit the kernel cannot drive it
  waits, named or not, and the kernel says so at boot.
- **The mark** is a word, `abi::dma::quality`: `CONFINED`, `WEAKER`,
  `TRUSTED`. `PCI_INFO` gives it before a claim and `DMA_INFO (device)`
  after, with the device's fault count; the kernel prints it at boot and when
  a device is claimed, and counts claims by mark in the metrics.
- **Registers**: `DEVICE_MEMORY` gives out a memory BAR of a function while
  that function is claimed, and nothing else of PCI. The kernel keeps
  configuration space; it reads BARs as firmware left them and does not
  size or move them.
  **A BAR is a device's word.** At the claim, from the values measured then,
  `pci::judge` decides once which BARs are given out, and nothing reads a BAR
  from the device later and trusts it. A BAR is refused if its size is not
  known, its address plus size wraps, it overlaps memory the firmware's map
  calls RAM of any kind (loader, boot and runtime services, conventional,
  unusable, ACPI, PAL code, persistent; a *reserved* range counts only if the
  map says it can be cached write-back (the attributes say what a range can
  do, not what it is: a further check, not proof; kinds not known count the
  same way); memory-mapped I/O is not RAM), it overlaps the interrupt window,
  an I/O APIC, a remapping unit, the configuration window or the HPET, or it
  overlaps a BAR of another function (then neither is given out; a function
  already claimed whose BAR it lies on is also not attached). A refused BAR is
  absent, the function is switched off (memory decoding and bus mastering; not
  the screen's function, whose BAR size is not known, which is refused but
  keeps decoding) and is not attached that boot, and one line names function and reason. The same test, without
  the cached-reserved rule, is applied to the addresses firmware's tables give
  for a remapping unit, an I/O APIC and the configuration window: one that
  fails is not used, and what depends on it is refused as on a machine
  without it. Left open: the screen's function is chosen at boot from the BAR values devices report, so a device that puts a BAR closer below the frame buffer than the real graphics function is taken for it and keeps decoding when refused (and the real one could be switched off if refused): a nuisance, as it gets no registers and no DMA. Left open: a function that already holds a BAR when an
  unmeasured function's larger BAR is found to contain it keeps what it was
  given (the kernel cannot size a function without writing its BARs): it
  keeps its mapping, and its DMA if it is attached; `barred` stops new maps
  and a later attach. The framebuffer, and addresses past what the processor
  addresses, are refused too.
- **`DMA_ATTACH (space, device)`**: one device a space in stage 1 (sharing
  waits). The kernel writes the context entry (domain number: the space's
  slot plus one), invalidates, and only then turns bus mastering on. A
  trusted device has no space; bus mastering is on from its claim.
- **`DMA_MAP (space, memory, address, access)`**: the memory object the
  caller holds, whole, at a device address the caller chooses: page aligned,
  below 2^39, outside `FEE0_0000` to `FEF0_0000`. `READ` on the capability
  lets the device read; `WRITE` too lets it write. Device memory is refused.
  **A window is at most 512 pages** (2 MiB), so that mapping and unmapping
  one is a single hold within docs/realtime.md section 7's bound of 512
  pages; a driver that needs more maps more objects. A space has at most 64
  windows, listed in one frame. Each window holds a reference to its memory
  object: that reference, not a rule about callers, is what keeps the frames
  from reuse until the unit has confirmed the invalidation.
- **`DMA_UNMAP (space, address)`**: clears the entries, invalidates the
  pages for the domain with both drains, sees it done, then drops the
  reference.
- **`DMA_PHYSICAL (device, memory, page)`**, trusted devices only: the
  physical address of a page, since such a device has no translation. The
  kernel pins nothing for it: the driver is in the trusted base
  (docs/devices.md 5) and must keep the memory while its device may use it.
- **Revocation**: a window goes with the memory capability it was made
  through, as an interrupt binding goes with its capability (`via`): `DELETE`
  of that capability, a `REVOKE` that reaches it, or its domain's end unmaps
  the window first (invalidate, wait) and returns after. A `MOVE` takes the
  window along with the capability. Why not the mapping records of
  docs/limits.md 4.2: those are tied to a domain's page tables and pool;
  a window list a space owns is found by a bounded sweep (8 spaces of 64
  windows, and only when any window exists) and needs no change to them.
- **Teardown**:

| event | effect, in this order |
|---|---|
| last capability to a device goes (`DELETE`, `REVOKE`, domain's end, `DESTROY`) | bus mastering off; context entry cleared; context and IOTLB invalidation with drains, waited for; the device is **spent** |
| last capability to a space goes | its device detached as above (the device object stays, blocked); windows unmapped, 512 pages a hold; tables freed in steps as a domain's are; the two frames and the object |
| `DESTROY` of the space's budget | the same steps, by the `DESTROY` |
| memory object destroyed with its budget | its windows unmapped first, like its mappings |

  **Spent**: stage 1 resets no device (a function-level reset needs a 100 ms
  wait that is not built), so by section 5's rule a device that was claimed
  is not handed out again until the next boot.

> **Authority (N6).** With the `net` service the root task keeps the claimed
> function (`CONTROL`) and its BAR for the life of the network, so that a
> `vnet` that dies leaves the device claimed and blocked, not spent; the next
> `vnet` resets it and attaches a new space. See `docs/restart-n6.md`.
- **If the unit does not confirm** (11.7): the window's reference is never
  dropped and its pages stay charged; the space is **broken** (every later
  call on it answers `REFUSED`, its tables and windows are never freed) and
  the count is in the metrics. Leaking is safe; reusing is not.

### 11.5 The boot option

There was no boot option mechanism. The smallest that works on a USB stick
and in the matrix: a text file **`\EFI\BOOT\NACRE.CFG`** beside the kernel
on the EFI system partition, read through the firmware's file protocol before
boot services end (at most 4 KiB; absent is the default). AArch64 will read
the same text from `/chosen/bootargs`; it has no PCI in the kernel yet, so
nothing there uses it. One option is defined:

    trusted-dma=0000:00:03.0,0000:01:00.0

A list of at most 8 functions as segment:bus:device.function in hexadecimal
(the segment may be left out). Unknown words are reported and ignored; a
malformed list names nothing. Nothing running can change it. The parser is in
the `iommu` crate and fuzzed. The owner confirms from the hardware's
documentation that the path has no unit before naming a device (12e.2); the
kernel can only check its own tables, and refuses a name its tables put
under a unit.

A second option, `hot-plug-ports=00:1d.0`, a list of the same form, names
root ports with a hot-plug slot behind which an endpoint found at boot may
still be handed out (`docs/design-nvme.md` section 12, decision 7).

A third, `shared-groups=off`, turns off the sharing of isolation groups
(11.10). It is read so that a mistake narrows: any word not understood that has
`share` or `group` in it, in any case, or any byte that is not ASCII (a UTF-8
byte order mark at the start is skipped), counts as `off`, and once off no
later word turns it on. So does a file that is cut short, or is there and cannot be opened or read, and
`off` compiled into the image stands whatever the file says.

### 11.6 Faults

The unit records non-recoverable faults in `FRCD` registers and raises one
interrupt ([19] 7.2, 7.3). The handler only notes it; the core then reads the
records with no kernel lock but the unit's own, counts each against the
function with that source ID (or as "unknown source"), clears it, and clears
the overflow flag, counting an overflow as faults lost. `DMA_INFO` and
`PCI_INFO` read the records first, so a count never depends on the interrupt
having been delivered. Nothing blocks on a fault and nothing is retried: the
device's request was refused by the unit. **Storm**: after 1 024 faults from
one function the kernel sets `FPD` in its context entry and says so once; the
count stops there (`quality::FAULTS_OFF`).

### 11.7 Bounds

| path | lock | bound of one hold |
|---|---|---|
| `DMA_MAP` | global | one window of at most 512 pages; at most 3 new tables (4 the first time); a sweep of 64 windows; if `CM` or `RWBF`, one invalidation or flush |
| `DMA_UNMAP` | global | 64 windows swept; 512 entries cleared; one invalidation and its wait |
| `DMA_ATTACH`, a device going | global | one context entry; two invalidations and their waits; one configuration write |
| a memory capability going | global | 8 spaces of 64 windows swept if any window exists; then as `DMA_UNMAP`, within the hold's 512 pages |
| a space going | global | per hold: windows while the 512 pages last, then 2 048 entries read and 128 tables freed |
| one invalidation's wait | the unit's | at most 65 536 reads of one register or status word; past that the unit is counted failed |
| reading faults | the unit's | the unit's fault records, at most 256 |

The wait is a poll inside the hold, not the "step that comes back" of
section 5: QEMU completes at once, and no time has been measured on hardware.
That is to be built before a real unit is trusted with a real-time load.

### 11.8 Not in stage 1

Message interrupts for drivers (so the test driver polls); sharing a space;
windows above 2 MiB or more than 64; resetting a device; ACS and anything
behind a bridge; hot-plug; `RMRR` devices (never handed out; their context
entries are not present, so a firmware that still uses one faults and is
counted); scalable mode, first-stage tables, PASID, ATS, large pages;
protected memory regions (`PMEN`: turned off once translation is on, since
they would refuse what the tables allow; [19] 11.4.8.1); AMD-Vi, SMMUv3,
PCI on AArch64; the asynchronous wait.

### 11.9 Tests

- `iommu` crate: the parser against built tables and hostile ones (property
  tests; fuzz target `dmar`); the option parser; the register sequences
  against a model unit that walks root, context and second-stage tables as
  [19] 3.4.2 says and keeps a cache that only an invalidation empties, so a
  missing or misordered invalidation shows as a stale translation.
- `nacre-core`: a fake IOMMU in the test machine that logs every table
  write, invalidation and frame release in order: window mapping, rights,
  refusals, unmap-then-invalidate-then-release, budget accounting, revocation
  through the memory capability, teardown in steps, the broken path, and a
  property test against a model. No new concurrent structure: everything
  changes under the world lock held exclusively, so no loom model is added.
- QEMU matrix, x86 `q35` with `-device edu`: `intel-iommu,intremap=on`;
  `intremap=off` (weaker); `caching-mode=on`; no IOMMU with and without the
  boot option. The driver test program reads and writes through its window,
  then aims the device outside it, and at it again after the unmap, and
  checks that its memory is unchanged and the fault count rose each time.
  (As built: section 12.5.)

### 11.10 A shared group (built 2026-12-25, ABI 4.3)

`docs/design-shared-groups.md` has the reasons and the table of what may be
shared. As built:

- **Read at boot** (`share::read`): each group of more than one function, on a
  root bus or behind a root port; at most 32 are kept. The function whose BAR
  holds the screen counts as the kernel's own. One line of the log says for each
  group whether one function of it may be claimed, or why not.
- **Claim.** A function marked `dma::quality::SHARED` is given only to a
  `PCI_CLAIM` whose fourth argument has `accept::SHARED`. Its claim switches the
  others off and reads that back (`share::claim`), before the function is
  measured or switched on. From then on the others answer `HELD_OFF` until the
  next boot, also after the claim is released: a released function is spent, and
  `root` keeps a claim over its driver's restarts.
- **Read again** at each claim of a member and at each attach. A group that
  changed, a sibling on again among it, is marked `GROUP_CHANGED` for the boot,
  and a claimed function is detached (its DMA refused) and its driver's attach
  answers `NOT_PERMITTED`. Nothing watches between two such calls.
- **A USB xHCI is written only if the firmware has let it go**
  (`share::usb_check`): the one claimed, alone in its device or not, and each
  one that its claim would hold off. Before anything is written, its Legacy
  Support registers, `USBCMD` and `USBSTS` are read through its BAR as the
  firmware left it, and logged in lines that begin `pci usb-switches `. A
  refusal is two lines that begin `pci usb-switches REFUSED `: what is set (the
  owner and the armed interrupts), or which cause left nothing read, and then
  the command register and the BAR. The firmware must not own it and no interrupt to the firmware
  may be enabled, since a write of its command register (bit 14) or of a BAR
  (bit 15) would raise one. Registers that cannot be read, that read all ones
  or all zeros, or whose capability list is empty, refuse; so does a controller
  the firmware left not decoding memory, which cannot be asked without writing
  it. The kernel writes nothing to `USBLEGCTLSTS`. An owner that is the
  operating system does not count, so our own driver having had it refuses
  nothing. Of class `0c03` only an xHCI may be held off at all.
  What is read is judged first (`pci::judge`), from the base to the end of the
  page read and no further: the size of the BAR is not known by then, and the
  next controller's may begin 16 KiB on.
- **Nothing measures a USB controller before its claim**: `PCI_INFO` with a
  `which` other than zero gives nothing for class `0c03`, since measuring
  writes it. Before a claim it measures only a virtio endpoint that may be
  handed out: measuring turns decoding off and writes the BARs, which must not
  happen to a port with drivers running behind it.
- **A driver restart claims nothing again** (`root` keeps the capability, and a
  released function is spent), so the registers are asked once, at the one
  claim. A claim that failed after the kernel's part (`NO_MEMORY`) may be made
  again: the controller claimed is untouched and is asked again, and those
  already held off, which decode nothing by then, are not.
- **Each stage says so first**: the registers read, the others switched off,
  the registers measured.
- **No window on registers.** `DMA_MAP` and `DMA_ATTACH` refuse (`INVALID`) a
  window over a memory BAR of the claimed function. **Known gap:** a BAR that
  the kernel cannot size (its mask is not one power of two) and the expansion
  ROM are not in that list, so a window may lie on them.
- **Never measured, never attached** while held off: no BAR of another member
  is sized, and none has an entry at the IOMMU.
- **`PCI_INFO` with `which` 5** gives the group: its number, how many functions,
  and by function number those held off and those claimed.
- **`root`** takes such a function for `xhci` (`usbdisk` behind it: it reads and
  writes reports, and is never a pool) and for `igb`. Its storage drivers ask
  without `accept::SHARED` and are refused. No image claims both a USB
  controller and a network function; where one does, USB is to be claimed first.

`usbdisk` needs no exception in the kernel: a kernel with USB carries `xhci` and
`usbdisk` alone, `usbdisk` holds no device and no DMA space, and the only write
it can be built with is to the volume holding the report
(`docs/design-usb.md` 10.2).

### 11.11 Root ports that share a device (built 2026-12-25)

`docs/design-shared-ports.md` has the rule and the reasons. As built: a
function behind a root port that is one of several functions of a device is
handed out, `CONFINED`, if its port redirects (ACS) and every other port of
the device redirects or can have bus mastering turned off. The claim sets the
ports and reads them back under one hold of the lock, and each attach reads
them again; a port that changed after a claim cuts off every function claimed
behind the device (`GROUP_CHANGED`). `shared-groups=off` gives the old answer
and writes no port. A card of several functions behind such a port stays
`SHARED_PORT`.

## 12. Stage 1 as built (2026-12-15)

### 12.1 Where it is

| part | where | unsafe |
|---|---|---|
| `DMAR` parser, boot options, the hand-out rule, a unit's register sequences | `iommu/` (a crate of its own) | none |
| PCI function and DMA space objects, windows, the calls, teardown | `core/src/dma.rs`, `core/src/scheduler/dma.rs` | none |
| A unit's registers, table frames, configuration space, the fault interrupt, the I/O APICs' remapped entries | `kernel/src/arch/x86_64/iommu.rs`, `ioapic.rs`, `acpi.rs` | register and frame accesses |
| The boot options file | `kernel/src/arch/x86_64/options.rs` | the firmware calls |
| The interface | ABI 3.3: calls 48 to 55, feature `DMA` (`abi/CHANGELOG.md`); `user::{pci_info, pci_claim, dma_*}` | |

### 12.2 What differs from section 11

- **A unit with a device that firmware reserved memory for (`RMRR`) is not
  taken.** Section 11 blocked such devices. On the laptop the kernel is for,
  integrated graphics and the USB controller are the usual `RMRR` devices:
  blocking them can stop the screen the kernel prints to. So the unit is
  left exactly as firmware set it, the kernel says so at boot, and every
  device under it waits (`reason::NOT_DRIVEN`), as owner decision 4 has it.
  An `RMRR` whose device cannot be told (a path through a bridge the kernel
  did not find) holds back every unit of its segment. Driving such a unit
  with the reserved regions mapped for their devices is stage 2 (owner
  question, section 12.7).
- **Only bus 0 has a context table**, and since ABI 4.1 also each bus behind
  a root port whose endpoint the rule may hand out (`docs/design-nvme.md`
  section 12, K2). The other buses have no root entry: their requests are
  refused. Three frames a unit (root, context, interrupt
  table) and two for its queue, taken at boot and never freed, charged to
  nobody.
- **One interrupt table a unit**, not one shared: 256 entries, the index the
  line's number. Remapping is turned on only if the `DMAR` table allows it,
  every I/O APIC of the machine is in the scope of a driven unit that has it
  and a queue, and, with the processors in x2APIC mode, that unit has
  `ECAP.EIM`. Otherwise it stays off everywhere and devices are `WEAKER`.
- **BARs are measured when the function is handed out**, not at boot: sizing
  writes the BAR, which must not happen to a device firmware or the kernel
  still uses. `PCI_INFO` gives a function's memory BARs only while a program
  holds it; a function whose BAR holds the kernel's screen is not measured.
  `DEVICE_MEMORY` accepts exactly a whole measured BAR of a held function.
- **Bus mastering** is off from the hand-out until `DMA_ATTACH` (a trusted
  function: on at the hand-out), and off again before the detach's
  invalidations and when the capability goes.
- **"No other function" is asked of the other functions** (since 2026-12-25;
  before, only of those behind a root port and of the port). The scan looks for
  functions 1 to 7 only if function 0's header says there are some, so a device
  that does not say so looked alone. Now the ID register of each of the other
  seven is read (`rule::siblings`), and any answer but all ones counts as a
  function, "not ready yet" and an invalid vendor too. The function itself is
  read last: if it is silent as well, nothing is shown and it is refused. The
  reason is `MULTI_FUNCTION` on a root bus, with the boot option `trusted-dma=`
  too; behind a root port it is `SHARED_GROUP`, or `SHARED_PORT` for the port's
  own device. It is asked at boot and at the claim (`rule::prepare`), and the
  kernel prints why a claim is refused there. On a root bus, a sibling found at
  the claim keeps the function refused for the boot; a function that is only
  silent itself is refused that claim, and the next one asks again (silent at
  boot, right after the scan read it, it stays refused). Behind a root port it
  is asked at the attach too, and whatever differs, silence too, refuses the
  port for the boot (`PORT_REFUSED`). On a root bus it is not asked there:
  nothing is plugged in. What an attach finds is asked before it
  (`DmaHost::pci_unchanged`) and answers `NOT_PERMITTED`: a driver can make its
  own device reset or change. Only a unit that does not confirm an attachment
  stops the kernel.
  The scan still does not list such a sibling: the boot log and the hardware
  report say of the one it lists that "another function of its device answers
  and is not listed". The cost, each time, is eight reads of configuration
  space for a function, and for a root port 7 more on the bus behind it, or 255
  if it forwards ARI requests.
  **Newly refused though alone**: a device of conventional PCI that answers
  alike at all eight numbers, which its standard allows; and any function where
  the chipset answers 0, or all ones in one half only, for an empty place.
  **Newly handed out, all the same**: the rule is stricter for each function,
  not for the machine. A unit has 8 context tables (`vtd::CONTEXTS`), one for
  bus 0 and the others for the first buses `rule::context_buses` names. If the
  endpoint of one of those is now refused, its table is free, and a later bus
  that had none gets it: its endpoint, which passes the whole rule and was held
  back only by the lack of a table (`NOT_DRIVEN`), is then handed out.
  **Not found by this:**
  - a function that does not answer, because firmware or the vendor hid it, or
    because it is off. Its silence is that of an empty place;
  - an SR-IOV virtual function, whose ID register reads as all ones by the
    standard. The kernel turns none on and no program can write the register
    that does; what firmware left on is not looked at;
  - a function that appears after the claim, or behind a root port after the
    attach: nothing asks again;
  - function numbers above 7 (ARI) on a root bus. Behind a root port they are
    asked for when the port forwards them (`rule::hidden`).
- **A function is handed out once a boot** (`quality::SPENT` afterwards):
  nothing resets a device, so what its last holder left in it would reach
  the next.
- **A second brake on faults**: after 8 192 refused requests in all, the
  fault interrupt is masked for good (`FECTL.IM`) and records are read only
  when `PCI_INFO`, `DMA_INFO` or the end-of-run report asks. The first brake
  (`FPD` after 1 024 from one function) is as designed, for bus 0.
- **Counts are not in `KernelCounters`** (its layout is unchanged): they are
  kept beside what they count and printed by the kernel when the last
  program has ended, as entropy's are (docs/metrics.md).
- **The fault interrupt** is a message in the compatibility format to core
  0, vector 0xef: the "line" 191, which no I/O APIC may have (QEMU's has 24
  pins; a machine with 192 I/O APIC lines would lose its last). The handler
  notes it like a device's interrupt; core 0's run loop reads the records
  with only the IOMMU's own lock.

### 12.3 The boot options

`\EFI\BOOT\NACRE.CFG` on the volume the kernel was started from, read
through the firmware's file protocol before boot services end; at most 1 024
bytes; `#` starts a comment. The kernel had no boot option mechanism: it is
started as the removable-media default, which gets no load options, and an
UEFI variable can be written by anything that runs before it with less
effort than the boot volume. The file is not signed. So, since 2026-12-24, it is
opened only while the firmware checks no signatures: with Secure Boot on, or its
state unreadable, the options are those compiled into the image from
`NACRE_BOOT_OPTIONS` (docs/design-signed-boot.md 2.4). With it off, whoever can
write the file can write the kernel.

    trusted-dma=0000:00:10.0,01:00.0

A named function is handed out, marked `TRUSTED`, only if the machine has no
`DMAR` table at all. The kernel prints each at boot.

### 12.4 Not built

Everything in 11.8, and: units with `RMRR` devices (above); the wait as a
step that comes back (11.7); no driver uses any of this yet (virtio is
next, section 8); AArch64 has the calls and no functions. The read-only
window is built and host-tested. The QEMU `edu` test reads through one onto
a second page and counts a write to the first. QEMU 11 does not record a
fault when that write hits an IOTLB entry the read filled, so the test maps
the window again before the write.

### 12.5 Tests, and what has not been run

Run locally: the `iommu` crate's tests (parser, options, rule, sequences
against the model unit) and its fuzz target `dmar`; `nacre-core`'s (15, one
a property test against a model; the system-call fuzzer makes the new calls
against the fake IOMMU, which panics if a frame is released while the model
unit could still translate to it); builds, clippy and the unsafe count.

Run under QEMU on the hosted runners: GitHub Actions run 50227983895, on
`62d272c`, 67 of 67 as expected. Five machines failed a timing retry and
did not gate (`--ci`). The kernel's x86 part has not been run on hardware.
The machines in `scripts/test-matrix.py`:

| machine | checks |
|---|---|
| `x86-usb-q35-4-iommu`, `x86-usb-q35-1-iommu` (`intel-iommu,intremap=on`, `edu`) | unit driven, remapping on, the device confined; a transfer out and back through the window; a read through a read-only window onto a second page, and a write to that window refused with the page unchanged; one outside it and one after the unmap refused, the page unchanged, at least 3 faults counted for the device; every other check of the matrix, with all interrupts through the interrupt table. The write is issued after the window is mapped again, because QEMU does not record a fault for a write that hits an IOTLB entry a read filled |
| `...-iommu-weaker` (`intremap=off`) | the same, marked `WEAKER` |
| `...-iommu-caching` (`caching-mode=on`) | the same, with an invalidation after every map |
| `x86-usb-q35-4-edu` | no IOMMU, no option: the device is not handed out |
| `x86-usb-q35-4-edu-trusted` | no IOMMU, the options file names it: `TRUSTED`, a transfer by physical address |
| `x86-usb-q35-4-iommu-shell` | the shell's keyboard and serial interrupts through the interrupt table |

The test is part of the driver test program (`user/src/bin/serial.rs`,
`mod dma`), which already holds the device control; the kernel's image table
is full (17). `edu` raises no interrupt in it: the program polls.

What QEMU cannot show: a function that function 0 does not announce, since it
refuses to build such a device, and one with functions but no function 0 is
not listed at all. The rule's answer to it is tested on a configuration space
made up in `iommu/tests/rule.rs`, from the scan to the verdict and the claim
(`rule::prepare`, on a root bus and behind a root port). That a refusal there
ends the claim and is logged is tested in `nacre-core` against the fake IOMMU.
Not in a test: the kernel's one call between the two (`pci_prepare`). Also:
its unit passes compatibility-format interrupts even with remapping on, so a
forged interrupt being *blocked* is not tested; it does not check an I/O
APIC's source ID; it completes an invalidation at once, so the wait and its
limit are tested only against the model; its `DMAR` has no `RMRR`. None of
this has run on hardware.

### 12.6 Specification

Intel Virtualization Technology for Directed I/O, Architecture
Specification, revision 4.0, June 2022 (order number D51397-015) [19].
Read and used: 3.4.2 (the walk), 3.15, 5.1.5.1 and 5.1.6 (interrupt
formats), 6.1, 6.2.2.1, 6.5.1, 6.5.2 (.3, .8, .11), 6.5.4 (draining), 6.8,
6.9, 7.2 and 7.3 (faults), 8.1 to 8.5 (`DMAR`), 9.1, 9.3, 9.9 (entries),
11.4 (registers). Linux 6.6 `drivers/iommu/intel/` (`dmar.c`, `iommu.c`,
`irq_remapping.c`) and QEMU 9.2 `hw/i386/intel_iommu.c`, `hw/misc/edu.c`
and `hw/i386/acpi-build.c` were read for the order of the sequences and for
what the test machine does. **Not verified**: timing of any wait on real
hardware; behaviour of a unit firmware left with translation or interrupt
remapping already on (the sequences do not turn translation off on the way,
by reading [19] 6.9 and Linux, and this has run only against the model).

### 12.7 Open (owner)

1. Units with `RMRR` devices: keep them untaken (today), or take them with
   each reserved region mapped for its device alone, never handed out.
   Recommended: the second, as stage 2, before any real machine is expected
   to confine a device: without it the laptop's units are likely all left.
2. A function is handed out once a boot. Recommended: keep, until a reset
   (function-level reset or a secondary bus reset) is built with the first
   real driver.
3. The options file is as trustworthy as the kernel image beside it.
   Recommended: keep, and sign both together when boot is signed.
