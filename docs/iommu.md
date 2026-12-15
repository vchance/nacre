# IOMMU and DMA devices

Status: proposal, not accepted. Nothing here is built. Follows docs/devices.md
section 5 and uses the teardown and revocation of docs/teardown.md and
docs/revocation.md.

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

**PCI comes first.** Every device worth confining here is a PCI function, and
Nacre has no PCI support. The kernel keeps configuration space: a driver that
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
| driver's domain ends | its capabilities go, so the row above |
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
