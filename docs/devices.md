# Device and interrupt capabilities

Status: accepted by the owner, 2026-12-14. Steps 1 to 3 built ("As built",
section 8), and the serial driver of step 4 only as a test program. Needed by every user-space driver:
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
architectures (SMMU on AArch64, VT-d or AMD-Vi on x86). This includes
`virtio-console`.

Built for Intel VT-d on x86-64 (docs/iommu.md sections 11 and 12): a program
with the device control takes a PCI function with `PCI_CLAIM`, which the
kernel grants only if its rule says the function is confined by a unit it
drives (or named trusted, below), and no other function of its device
answers. Each of the other seven is asked, whatever the device's header says,
at boot and at the claim; one that is hidden and does not answer cannot be
found (docs/iommu.md 12.2). The capability's quality word says
`CONFINED`, `WEAKER` (no interrupt remapping) or `TRUSTED`. The device then
reaches exactly the memory objects its holder maps as windows of a DMA space
(`DMA_CREATE`, `DMA_ATTACH`, `DMA_MAP`), and a window's memory is not reused
before the unit has confirmed it forgot the translation.

### Trusted DMA (owner, 2026-12-14)

The one exception, only for hardware that has no IOMMU, such as the
Raspberry Pi 4. A machine that has one the kernel cannot drive yet does not
qualify: its DMA devices wait for IOMMU support.

- **A boot option, off by default.** It names the devices that may be handed
  out; nothing running can turn it on or add to the list. On x86-64 it is
  the line `trusted-dma=` of `\EFI\BOOT\NACRE.CFG`, or of the options in the
  image where Secure Boot is on (docs/iommu.md 12.3).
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

## 8. As built (ABI 1.3, `feature::DEVICES`)

**Authority.** One kernel object, the device control, made at boot and given to
the root task in slot `abi::boot::CONTROL_SLOT` (1; the images moved to slots 2
upwards) with the `CONTROL` right. Every request for a device needs it.

| call | arguments | result |
|---|---|---|
| 29 `DEVICE_MEMORY` | control, physical base, pages, destination | capability (`READ`, `WRITE`) in slot `destination` |
| 30 `INTERRUPT_CREATE` | control, line, destination | capability (`CONTROL`) in slot `destination` |
| 31 `PORTS_CREATE` | control, first port, count, destination | capability (`READ`, `WRITE`) in slot `destination` |
| 32 `INTERRUPT_BIND` | interrupt, notification, bits | |
| 33 `INTERRUPT_ACK` | interrupt | |

Refusals: not the device control, `NO_CAPABILITY`; without its right, or a
device the machine does not give out, `NOT_PERMITTED`; bad arguments, or ports
where there are none, `INVALID`; a claim overlapping one still held, `FULL`;
all 32 device objects in use, `NO_MEMORY`. The destination slot (ABI 2.0) is
the caller's to name: a taken one is `OCCUPIED`, one past the table `INVALID`.

**What is given out.** An allowlist, because of section 5:

- AArch64: the registers and shared interrupts of device-tree nodes compatible
  with `arm,pl011`, `arm,pl031` or `arm,pl061`. No ports.
- x86-64: the ports of COM1 to COM4, the two ports of the i8042 keyboard
  controller (0x60, 0x64), and the lines of ISA interrupts 4, 3 and 1 as the
  MADT routes them. As device memory only the console's part of the screen,
  whole (docs/terminal.md): a framebuffer cannot write memory, and the kernel's
  strip is on later pages. The HPET can write memory through message
  interrupts, and no other device is known to the kernel.
  The i8042's command port can also reset the machine, so its holder is trusted
  not to; it cannot reach memory.

A driver for anything else needs its device added to the list
(`kernel/src/arch/*/devices.rs`).

The kernel reads two of these itself, once each, at boot, and never again: the
PL031's time and the CMOS clock's (`docs/entropy-and-time.md` section 7). The
PL031 can still be given out; the CMOS clock's ports are not on the list.

**Capabilities.** A mapping of device memory is uncached (`Device-nGnRnE`;
`PCD | PWT`; the screen on x86 is write-combining, through PAT entry 1), one
object holds up to 64 MiB,, never executable, not zeroed and not charged; `WRITE` will not
read through one. Deleting the last capability to the memory unmaps it
everywhere, `MAP_INTO` mappings included. A program may use ports while its
table holds a capability to them with both rights. A binding belongs to the
interrupt capability it was made through: it moves with it, and deleting or
revoking that capability masks the line. The binding holds a reference to the
notification.

**Delivery.** The handler only masks the line, acknowledges the controller and
notes the line in a bitmap of its core; the run loop delivers it holding no
lock. A driver must look at its device again after `INTERRUPT_ACK`: an I/O APIC
does not remember an edge that arrived while the line was masked. A program
waiting on a notification is not "stuck" while a bound line is unmasked.

**Locks and why signalling cannot deadlock.** A line's lock has rank
`INTERRUPT`, above every capability table and below every object. Delivery
takes line, notification, thread, run queue, each above the one before. The
kernel runs with interrupts masked and takes them only in a program or asleep,
and the handler itself takes no ranked lock (x86's I/O APIC register lock is a
leaf, held only with interrupts masked), so an interrupt never waits for a lock
its own core holds. A delivery and a revocation on two cores are ordered by the
line's lock: either the signal happens first, or the delivery finds no binding.
Model-checked with loom, as is `INTERRUPT_ACK` against `REVOKE`.

**Routing.**

| machine | controller | line numbers | sent to |
|---|---|---|---|
| QEMU `virt`, GICv2 (also HVF and raspi4b) | GIC distributor | interrupt ID, 32 up | binder's core, `GICD_ITARGETSR` |
| QEMU `virt`, GICv3 | GIC distributor | interrupt ID, 32 up | binder's core, `GICD_IROUTER` |
| x86-64 (q35, pc) | I/O APIC, vector 0x30 + line | global system interrupt | binder's APIC ID; core 0 if it is 255 or more |

**Ports** are the I/O permission bitmap in each core's TSS. A change records the
domain's ranges and does a shootdown of the domain, so it returns only when no
core can use what was taken away.

**The serial port (owner).** The kernel and the serial driver share its output
(docs/terminal.md). The driver owns input and the port's interrupts, and also
writes; the kernel keeps printing its messages and `WRITE` there, and
interleaving is accepted. So COM1 and the console's PL011 may be given out,
permanently. After boot the kernel only polls the transmit side (PL011: reads
`FR`, writes `DR`; 16550: reads the line status, writes the holding register)
and changes no setting or interrupt enable. A driver that left a 16550 with
`DLAB` set would divert the kernel's bytes; it is trusted not to.

**Test.** `user/src/bin/serial.rs`, which root runs to its end before the other
programs (so `MAX_DOMAINS` is unchanged), lending it the device control: it is
refused what is the kernel's, takes the port, is woken twice by the transmit
interrupt, gives the port up and is ended for touching it. It finds the port by
trying the addresses of the test machines.

**The screen (2026-12-14).** The root task learns its address and size from the
boot information. Making the capability is the handover: the kernel is told
(`Host::device_memory_given`) and keeps to its strip.

**Discovery.** A kernel built with the shell gives the root task the device
tree as one more read-only image, `devicetree`; the root task finds the
console's PL011 and its interrupt in it with the `fdt` crate, which the kernel
uses too. On x86-64 the root task gets no ACPI tables: it asks for COM1's ports
and line 4, fixed on a PC (the static tables do not describe serial ports). The
test driver `serial`, in the default kernel, still tries known addresses.

**Not built.** ACPI tables for the root task (section 4). Of section
6, only the count per line (logged when an interrupt object is freed); no
latency histogram or mapping count. Message-signalled and shared lines, and the
trusted-DMA option, as sections 3 and 5 say.

**Found while building.** The x86 kernel looked for the ACPI root pointer under
two mistyped UEFI GUIDs, so it never had ACPI tables and started cores by
broadcast; both are corrected, and the I/O APIC and the cores now come from the
MADT. The GIC driver's register accesses are in assembly: a release build could
compile them to forms a hypervisor cannot emulate. `scripts/raspi4b.dts` lacked
the PL011's interrupt.
