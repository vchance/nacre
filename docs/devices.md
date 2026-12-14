# Device and interrupt capabilities

Status: accepted by the owner, 2026-12-14. Not built. Needed by every user-space driver:
serial (docs/terminal.md), `virtio`, network, disk, screen and keyboard.

## 1. Principle

The kernel drives only what it cannot do without: the timer, the interrupt
controller, the CPUs and its boot console. Every other device belongs to a
user program that holds capabilities for it, and can reach nothing else.

## 2. Objects

- **Device memory**: a physical range of device registers. `MAP_INTO` maps it
  uncached (device memory on AArch64), never executable. It is not RAM: it is
  never zeroed, allocated or charged as frames.
- **Interrupt**: one interrupt line or message vector.
- **I/O ports** (x86 only): a range of port numbers.

Each is held by at most one program at a time unless it is derived, and can be
revoked: revoking device memory unmaps it everywhere (with a shootdown), and
revoking an interrupt masks it.

## 3. Interrupts

- `INTERRUPT_BIND (interrupt, notification, bits)`: the interrupt signals the
  notification.
- When it fires, the kernel masks the line, acknowledges the controller,
  signals, and returns. The driver handles the device and calls
  `INTERRUPT_ACK (interrupt)`, which unmasks it. So a slow or dead driver
  cannot cause an interrupt storm.
- If the driver ends or the capability is revoked, the line stays masked.
- The kernel routes each line to one core (the binder's), through the GIC on
  AArch64 and the I/O APIC on x86. Lines shared between devices (legacy PCI)
  are not supported at first; message-signalled interrupts come with PCI.
- The driver thread's priority decides how soon it runs (docs/realtime.md).

## 4. Where capabilities come from

The root task finds the devices (owner). The kernel gives it the device tree
(AArch64) or ACPI tables (x86) as read-only memory; the root task parses them
and asks for device memory, interrupt and port capabilities. The kernel reads
those tables only for what it needs itself, and refuses any request that
touches its own devices (interrupt controller, timer, boot console while in
use) or RAM.

## 5. Devices that write memory (DMA)

**No program gets a DMA-capable device until the kernel controls an IOMMU**
(owner). A device doing DMA can write any physical address it is told to, so
without one its driver could reach all of memory. Serial ports do not do DMA.
`virtio`, network and disk devices do, so they wait for IOMMU support on both
architectures (SMMU on AArch64, VT-d or AMD-Vi on x86), which needs its own
design note. This includes `virtio-console`.

### Trusted DMA (owner, 2026-12-14)

The one exception, only for hardware that has no IOMMU, such as the
Raspberry Pi 4. A machine that has one the kernel cannot drive yet does not
qualify: its DMA devices wait for IOMMU support.

- **A boot option, off by default.** It names the devices that may be handed
  out; nothing running can turn it on or add to the list.
- A driver given such a device **can reach all of memory** and is part of the
  trusted base. Its capability is marked so.
- **Reported:** the kernel prints it at boot, and `VERSION` or domain
  inspection can show that isolation is weakened.
- Where the hardware has an IOMMU, the kernel refuses the option. The device
  waits until the kernel drives the IOMMU, and is then confined by it.

Without the option the rule above holds. The root task finds the devices, so
the kernel cannot take its word for which do DMA: it hands out only devices it
knows cannot, and those the boot option names.

## x86 I/O ports

The CPU's I/O permission bitmap, not a system call (owner). Each domain has a
bitmap built from its port capabilities; a core loads it when it switches to a
domain that has one. Revoking a port capability changes the bitmap and then
interrupts every core running the domain, and returns only when each has
reloaded, as a TLB shootdown does.

## 6. Metrics

Per interrupt: count, time from interrupt to driver running (histogram).
Per program: device mappings held.

## 7. Steps

1. Device memory capability and uncached mappings.
2. Interrupt capability, GIC and I/O APIC routing, `ACK`.
3. I/O ports.
4. Root task hands out devices; serial driver in the matrix.

An interrupt that no program has bound stays masked.
