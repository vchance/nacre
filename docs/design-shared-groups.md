# Handing out devices that share an isolation group

Status: **proposal**, 2026-12-25. Nothing here is built, and no rule has
changed. The owner's decisions are in section 10. Written against `8097ae0`
(`master`).

The question: Nacre refuses every function of a multi-function device, because
such functions may reach each other without passing the IOMMU. On the
owner's laptop that refuses both USB controllers, the Wi-Fi and the wired port. How
can Nacre use such hardware, and what does it give up?

Claims about the code cite `file:line` at `8097ae0`. Claims about hardware cite a
source of section 12 as [n]. **(unverified)** marks what was not checked; **(from
memory)** marks what the PCI Express specification says as far as we know, since
its current text is not public and was not read. Line counts of future code are
estimates.

## 1. Summary

- **Recommendation: hand out one function of a shared group, with every other
  function of the group switched off by the kernel, and only where the owner has
  named the whole group in the boot options.** Off means no memory or I/O
  decoding, no bus mastering, no interrupts, and no program can claim it.
- **Some groups are never shared, whatever the owner says**: those with a host
  bridge, an eSPI or LPC bridge, SMBus, a flash controller or the management
  engine, one with firmware-reserved memory, one behind a hot-plug slot, and one
  the kernel itself uses.
- **What stays protected.** The IOMMU still confines the function's access to
  memory. A hostile driver does not get at the kernel's memory by way of a
  sibling either: a sibling that is off issues nothing, and has no entry in the
  IOMMU's tables.
- **What is lost.** Today isolation follows from the paths alone. For a named
  group it rests on two things more: that the siblings obey their "off" switch,
  and that the vendor left no other way between them. If that is wrong, a hostile
  driver can work the registers of its siblings.
- **This is not `trusted-dma=`.** That option gives a driver all of memory, on a
  machine with no IOMMU. This one needs a driven IOMMU.
- **On the laptop** the rule could allow either USB controller, or the Wi-Fi in
  place of the first of them. The **wired port stays refused**: the eSPI bridge
  beside it cannot be switched off [3], and the flash controller is there too.
- **This alone makes no device work.** Nacre has no USB controller driver and no
  Wi-Fi driver.
- **A gap in today's rule, found on the way**: a root-bus device whose function 0
  does not announce its other functions passes as alone (4.5).

## 2. What the hardware does

### 2.1 Facts and where they come from

| Subject | Fact | From |
|---|---|---|
| Functions of one device | Without ACS, the table of the change says of a request to a peer function: "Route directly to peer-to-peer target". Conceptually the functions "are interconnected through a transparent embedded switch" | PCIe, the 2006 change that added ACS [1] |
| ACS in such a device | A function that supports peer traffic must implement Request Redirect, and Completion Redirect with it. Switched on, they send peer requests up to the root complex. Source Validation and Upstream Forwarding do not exist there | PCIe [1] |
| No ACS capability | Proves nothing: the capability is optional | PCIe [1] |
| Root complex | A peer request *through the root complex* is decoded only after translation. The root complex may refuse peers altogether | VT-d 3.17 [2] |
| Integrated devices | Each must be identifiable by its own requester identifier, so that it can have a domain of its own | VT-d 3.12.4 [2] |
| The gap between those two | Neither says that functions of one integrated device have no shorter way to each other. 3.17 says that they "may support" ACS for more control | our reading |
| Below a root port or switch | Without ACS a switch may turn a request round below the IOMMU. A root port may do so between ports | PCIe [1], Linux [4] |
| Shared identifiers | Behind a PCIe-to-PCI bridge requests may carry the bridge's identifier. Such devices "can only be collectively assigned to a single domain" | VT-d 3.12.1, 3.12.2 [2] |
| Forged identifiers | ACS on the root port is recommended, so that a device cannot use another's identifier | VT-d 3.12.3 [2] |
| ATS | A device may send addresses marked as translated; the unit passes them on unchanged unless told to block them. The kernel's entries block them (`docs/iommu.md` 11.4) | VT-d 4.2.4 [2] |
| Interrupts | A one-word write to `FEEx_xxxx` is an interrupt and is not translated. Remapping checks who sent it | VT-d 3.15, 5.1 [2] |
| Memory Space Enable off | The function does not answer memory requests, whoever sends them | PCIe **(from memory)**; Intel says it function by function [3] |
| Bus Master Enable off | It issues no memory requests, and so no message interrupts | PCIe **(from memory)** |
| D3hot | It answers configuration requests and nothing else | PCIe **(from memory)** |
| Configuration requests | Only the root complex issues them. A function cannot write a peer's configuration space over the bus | PCIe **(from memory)** |
| Function-level reset | Resets one function; optional | PCIe **(from memory)** |
| Secondary bus reset | Resets everything behind a bridge, so the whole group | PCIe **(from memory)**; Linux refuses it to a user who does not own all that it resets [4] |

### 2.2 How Linux forms groups

Its documentation [5]: "Groups are therefore the unit of ownership used by VFIO".
The reason is ours: "the enclosure may not require transactions between devices to
reach the IOMMU".

Read in its source for what it does; nothing is copied [4]:

- A group is what shares an identifier, joined with everything up to the first
  bridge that isolates, joined with the functions of the device that do not.
- A function isolates if its ACS bits are on. A bit that is *missing from an ACS
  capability it does have* counts as "this device cannot do that".
- **Exceptions by name.** Intel's integrated endpoints count as isolated, by the
  sentence of VT-d 3.17, but only if their PCI Express capability says that they
  are of that type. Two old wired ports (`15b7`, `15b8`) count by the vendor's
  word. The laptop's `15f9` is not in the list of version 6.12.
- **A group may be used only when no host driver holds any member.** The others
  need not be switched off. In that respect the model proposed here is stricter.

### 2.3 What a program cannot find out

**No software can prove that a device has no other function.** The laptop's
chipset is the example [3]: its bridge to the internal registers, `00:1f.1`, has a
bit "Hide Device". With it set, reads of its configuration space return ones;
"all other transactions including PCI Configuration Writes are unaffected". The
report of the laptop lists neither `00:1f.1` nor `00:1f.2`, though the datasheet has
both. Whether they are hidden or disabled there is **(unverified)**.

## 3. The threat

The attacker is a **hostile driver program** that holds one function A. Next to it
is function B, held by another driver, by nobody, or by the firmware. A
**hostile device** (broken firmware on a card) is the second attacker.

"Shown" means that a specification describes it, or that it was seen in QEMU
(section 8.1). "Not excluded" means that no source forbids it.

| What A's driver could do | Status |
|---|---|
| Read or write kernel memory with A | **Excluded** by the IOMMU, as today |
| Reach B's registers through the root complex | **Excluded**: the kernel never maps device memory for a device (`core/src/scheduler/dma.rs:286`). QEMU: refused and recorded |
| Reach B's registers inside the device | **Shown** for a device without ACS [1]. For the laptop's integrated functions: **not excluded** |
| Make B copy memory for it, once it has B's registers | **Shown** in QEMU without an IOMMU. With one, B reaches *B's own* windows and no more |
| So: read and change all that B's driver shares with B | Follows from the two rows above |
| Make B do what is not DMA: write flash, talk on SMBus, change power | Follows. **The IOMMU does not help here**, so such neighbours are never allowed |
| Raise B's interrupt | Not excluded: B can be told to. A's own messages are checked against A's identifier |
| Reach B's configuration space | Excluded **(from memory)**, unless the vendor mirrors it in a memory BAR |
| Take B down: reset, hang, power | Not excluded, even with B off |

A **hostile device** can do more: it may send requests with the identifier of
another function of its own bus. The root port's Source Validation checks the bus
number, not the function **(from memory)**. So functions of one plug-in card are
separated from each other only as far as the card is honest. While the siblings
are held off, their identifiers have no table entry, and forging one gains
nothing.

**In the other direction**, B can attack A in the same ways if B is hostile, or has
firmware that is. With bus mastering off it cannot, except by a way outside the
standard.

**The kernel's memory is not at stake in any model below.** At stake are the other
drivers of the group, their data, and whatever a neighbour's registers can do
besides DMA.

## 4. The models

### 4.1 (a) One owner for the whole group

One program holds every function, with one DMA space or several. This is what Linux
offers. The IOMMU still protects everything outside the group. Lost is the isolation
between the group's drivers: USB and Wi-Fi in one program, which is what a
microkernel is there to avoid. It adds nothing to (b) when one function is wanted,
and is worse than (c) when two are. **Not proposed.**

### 4.2 (b) One function out, the siblings held off

The kernel switches every sibling off before A is handed out, reads the switches
back, checks them again at each attach, and gives the siblings to nobody.

**Does "off" stop peer accesses to a sibling's registers?** By the standard, yes:
the switch governs what the function answers, not where the request comes from.
Intel describes it so for the USB controller and the wired port [3]. QEMU agrees:
the write that had landed no longer did. That is one function each; no real device
was tried.

What "off" does **not** cover:

| Case | Consequence |
|---|---|
| The function has no such switch. The laptop's eSPI bridge: "Memory space cannot be disabled". Its register bridge `00:1f.1`: "Bus mastering cannot be disabled" [3] | The read-back fails, so refused. The class of the eSPI bridge refuses the whole device before that |
| A hidden function | Cannot be seen, so cannot be switched off (2.3). The remaining risk of every group |
| Firmware uses the sibling: SMM, or the management engine, which can have its own access to the network parts [3] | It may switch it on again, or need it. The kernel sees the first at the next check only |
| USB keyboard emulation by the firmware | The firmware owns the controller until the driver asks for it, in the controller's own registers [3]. The IOMMU blocks its DMA from boot on, as today |
| Vendor registers of A that reach B | Not excluded by anything |

**D3 is not used.** By the standard it adds nothing to the switches against a peer,
and a function may not come back from it in order.

**Cost**: the siblings are lost for the boot. On the laptop: USB or Wi-Fi, not both.

### 4.3 (c) Several programs in one trust group

Two functions of a group go to two programs, each with **a DMA space of its own**.

| | |
|---|---|
| Kept | The IOMMU separates their memory, as long as neither works the other's registers |
| Lost | If one is hostile and the short way exists, it owns the other's device and data. They must trust each other |
| Better than (a) | A mistake, as opposed to an attack, stays in one program. Each holds only its own registers |

A **shared** DMA space would give up the separation and gain nothing. The kernel
has one device for each space today (`core/src/dma.rs:499`), and that can stay.

This is what "USB and Wi-Fi together" needs. **Proposed as a later stage**, with
the same option: the owner names both.

### 4.4 (d) Consent of the owner, for one machine

A boot option that names the group. It is not a model by itself but the condition
for (b) and (c).

| | `trusted-dma=` today | `shared-group=` proposed |
|---|---|---|
| Machine | has no IOMMU on the path | has one, and the kernel drives it |
| The driver reaches | **all of memory**, the kernel's too | its windows; at worst its siblings' registers |
| The driver joins | the trusted base of everything | the trusted base of its group |
| Names | one function | the function **and every sibling**, with their identifiers |
| Can override the kernel's refusal | no | no: section 5.2 comes first |

### 4.5 Rejected, and one repair

| Model | Why it fails |
|---|---|
| Hand out A and ignore the siblings | A sibling that decodes memory can be used; nothing would even look |
| Believe integrated functions are separate, by VT-d 3.17 | It speaks of requests through the root complex. The laptop's USB controller has no PCI Express capability in its datasheet [3], so not even Linux's exception covers it |
| Everything behind a PCIe-to-PCI bridge or a switch as one group | Possible later; no machine of ours needs it. Stays refused |

**The repair.** For a function on a root bus the rule counts the functions that the
walk listed (`iommu/src/rule.rs:316`), and the walk asks for functions 1 to 7 only
if function 0 says there are some (`pci/src/scan.rs:152`). For ports the rule asks
regardless (`iommu/src/rule.rs:213`). A root-bus device whose function 0 does not
say so would pass as alone. No such device is known; the laptop's `00:04.0` has not
been asked. Stage G0 closes this, and it makes the rule stricter.

## 5. The rule proposed

### 5.1 The group

Computed at boot, and again at each claim and attach, from configuration space and
not from the walk's list.

| Where the function is | Its group |
|---|---|
| On a root bus | Functions 0 to 7 of its device, each asked directly |
| Behind a root port on a root bus, the port alone in its device, with one bus below | The port, and every function that answers on that bus |
| Anywhere else | Not known: refused, as today |

A port that is itself one of several functions (`SHARED_PORT` today) stays refused
in the first version. Stage G6 has a narrow case for it.

### 5.2 The decision table

For function `f` with group `G`. **The first row that applies decides.** An
unreadable value (all ones where the function answers, a capability list that does
not end) counts as the refusing answer of its row.

| # | Condition | Answer |
|---|---|---|
| 1 | `f` is not an endpoint, or is a host bridge | `NOT_ENDPOINT`, `HOST_BRIDGE` |
| 2 | `G` is not known | `BEHIND_BRIDGE` or `SHARED_PORT`, as today |
| 3 | `f` is the only endpoint of `G` | **today's rule**, unchanged |
| 4 | No option names `G` | `MULTI_FUNCTION` or `SHARED_GROUP`, as today |
| 5 | A member is one that may never share (5.3); or the kernel did not keep every function it found; or the port forwards ARI; or a member has virtual functions on | `GROUP_UNSAFE` |
| 6 | There is no IOMMU, or the members are not all under one unit that the kernel drives | `NOT_TRUSTED`, `NOT_DRIVEN`, `CONFLICT` |
| 7 | Interrupts are not remapped | `GROUP_UNSAFE` |
| 8 | An `RMRR` names a member or the port | `RESERVED` |
| 9 | The port's slot is hot-plug capable, whatever `hot-plug-ports=` says | `HOT_PLUG` |
| 10 | The option's list and `G` differ: a member missing, one too many, another vendor or device | `GROUP_CHANGED` |
| 11 | `G` was marked this boot: a member changed, or did not switch off | `GROUP_CHANGED` |
| 12 | The option lists `f` as held off | `HELD_OFF` |
| 13 | Otherwise | **confined by the unit, marked `SHARED`** |

Without the option, rows 1 to 4 give today's answers, except for the repair of 4.5.
That is a property a test can check on any input.

### 5.3 Members that may never share

| Member | How it is known | Why |
|---|---|---|
| Host bridge | class `0600` | the chipset itself |
| ISA, LPC or eSPI bridge | `0601` | firmware, embedded controller, keyboard; cannot be switched off |
| Any other bridge but the group's own root port | other `06xx` | leads elsewhere |
| SMBus | `0c05` | memory modules' chips, sensors, chargers |
| Flash or other serial bus controller | `0c80` | the firmware's own storage |
| Management engine | `0780`, on a root bus | a second computer with its own access |
| Unnamed "memory controller, other" and "system peripheral, other" | `0580`, `0880` | often chipset control registers |
| A function the kernel uses | its BAR holds the kernel's screen, or it is a bridge above such a one | the kernel would lose it |

Class codes are what the device says of itself. This list is therefore a second
net. The first is that the owner names each member.

Two kinds may be **held off but never handed out**: RAM (`0500`, the laptop's shared
SRAM; decision 4) and a USB4 or Thunderbolt controller (`0c0340`), which makes new
paths on the bus.

### 5.4 The option

    shared-group=00:14.0=8086:43ed/00:14.2=8086:43ef,00:14.3=8086:43f0

Before the slash: what may be handed out. After it: what is held off. Every member
must be there; a root port is implied by the bus. At most 4 groups. As with the
other options (`iommu/src/config.rs:14`), a word with anything wrong in it names
nothing. Naming the siblings has three effects:

- the owner sees what is given up;
- the stick does nothing on another machine, or after a firmware update that shows
  one function more;
- a list cut short by the 1 024-byte limit no longer matches, so it is refused.

The hardware report prints the line, ready to copy, or the row that refuses it.

### 5.5 Holding off, and what happens later

At the claim, before `f` answers anything, the kernel does this for each sibling:

1. compares its identity with boot and with the option;
2. switches off its message interrupts (`pci/src/cap.rs:130`) and, if present, ATS;
3. clears I/O, memory and bus-master enable, and sets Interrupt Disable;
4. reads all of it back. If anything did not take, `G` is marked and the claim
   refused. Nothing is switched on again.

No BAR of a sibling is measured, since measuring writes it. The cost is some ten
configuration accesses for each of at most 7 siblings.

| Later event | Effect |
|---|---|
| A sibling appears, changes, or is found switched on again | Seen at the next claim or attach of any member. That call is refused, `G` is marked for the boot, and the kernel detaches the members already attached and says so |
| It appears between two checks | **Not seen.** Without hot plug only firmware can do this. Section 11 |
| Hot plug | Cannot happen: row 9 |
| `f` is released | As today, bus mastering off and spent; new: memory decoding off too. Today it stays on (`kernel/src/arch/x86_64/iommu.rs:1261`), which would leave registers open to a neighbour |
| The last member goes | The siblings stay off until the next boot |

## 6. Effects

### 6.1 Kernel interface

One minor version (4.3), if the owner agrees. A program that does not know the new
mark cannot get such a device.

| Change | Detail |
|---|---|
| `PCI_CLAIM`, fourth argument | `accept::SHARED` = 1. Without it a function that would be marked `SHARED` answers `NOT_PERMITTED`. Today the argument is ignored (`core/src/scheduler.rs:4126`), and `user::pci_claim` passes 0 |
| `quality::SHARED` = 128 | The last free bit below the reason (`abi/src/lib.rs:648`). In `PCI_INFO`, `PCI_CLAIM` and `DMA_INFO` |
| `reason::GROUP_UNSAFE` 13, `GROUP_CHANGED` 14, `HELD_OFF` 15 | After `HOT_PLUG`, 12 |
| `PCI_INFO`, `which` = 5 | The group: its number, how many members, which are held off, which are claimed. `INVALID` today |
| `DMA_MAP` | For a space attached to a `SHARED` function, a window at the addresses of a claimed member's BAR is `INVALID`, and so is attaching a space that has one. (Those held off answer nothing, and their BARs are not measured.) Otherwise an honest driver's transfer could land in a neighbour's register at the same number. Linux keeps the whole of the bridge's windows free for DMA addresses [4] |

**Capabilities.** The object stays the *function*, not the group. The kernel enforces
what is off, and `root` decides who gets what is on.

### 6.2 Claim, revoke, restart

| Event | Models (b) and (c) |
|---|---|
| Claim | 5.5, then as today |
| Attach | The check of the port today (`rule::unchanged`, `iommu/src/rule.rs:180`), made for every member |
| Driver dies | Its space goes, its function is blocked. `root` keeps the claim (`docs/restart-n6.md`), so the siblings stay off and the next instance attaches |
| In (c), the other driver | Goes on. If the dead one was hostile, the other's device may already have been changed; a restart does not cure that. `root` ends both if the group was marked |
| Memory reuse | Unchanged. The unit does not wait for requests to peers (`docs/iommu.md` 11.1), but those never go to memory |

**Reset.** The new instance resets its device by the device's own means, before the
attach, as today (`docs/design-restart.md` 5.2). A bus reset behind a root port is
allowed only when every handed-out member is detached. On a root bus there is none.
The laptop's USB controller lists neither a function-level reset nor a reset on
return from D3 [3]; the controller's own reset bit is what is left.

**Interrupts.** One message for each function, tied to its identifier, as today.
Held-off siblings send none. Shared interrupt lines stay unsupported.

### 6.3 `root`

- `root` names, in its own code, which driver may take a `SHARED` function. A match
  on the class alone is not enough.
- **Storage drivers refuse it**, as they refuse `TRUSTED` today
  (`user/src/bin/root/supervise_storage.rs:117`): what they carry is worth more
  than the convenience.

### 6.4 What the kernel prints at boot

    pci 0000:00:14.0: SHARED GROUP by the boot option: confined by unit 2, but
      functions of one device may reach each other; held off when claimed:
      00:14.2 8086:43ef class 050000, 00:14.3 8086:43f0 class 028000
    pci 0000:00:1f.6: shared-group= REFUSED: 00:1f.0 is a bridge (reason 13)

One entry for each option, the refused ones too. The claim is logged with `SHARED`,
and the count of such claims joins the report at the end.

### 6.5 Signed boot

The option goes the way of the others (`docs/design-signed-boot.md` 2.4). With
Secure Boot on, or its state unreadable, `NACRE.CFG` is not opened, and only options
compiled into the signed image count. So an unsigned file cannot widen the rule on a
machine that checks signatures. With Secure Boot off it can, but whoever writes that
file can replace the kernel. The table of what an attacker gains
(`docs/design-signed-boot.md` 2.3) gets a line for this option, and
`scripts/test-secure-boot.py` a case.

## 7. Where it helps

### 7.1 The laptop, function by function

From its report, as `iommu/tests/rule.rs:216-262` reproduces it; names from the
datasheet [3]. **Nothing in this table was tried.** "Could" means that the rule would
not refuse what the report shows.

| Function | What | Today | (a) one owner | (b) proposed | (c) later |
|---|---|---|---|---|---|
| `00:14.0` | USB controller | refused | with `.2`, `.3` | **could**; SRAM and Wi-Fi off | could, with Wi-Fi |
| `00:14.2` | shared SRAM | refused | with the group | held off only | held off only |
| `00:14.3` | Wi-Fi | refused | with the group | **could**; USB controller off | could, with USB |
| `00:0d.0` | USB controller of the USB-C port | refused | with `.2` | **could**; Thunderbolt off | the same |
| `00:0d.2` | Thunderbolt controller | refused | with the group | held off only | held off only |
| `00:16.0`, `.3` | management engine, its serial line | refused | refused | refused | refused |
| `00:1f.6` | **wired port** | refused | refused | **refused** | refused |
| `00:1f.0`, `.3`, `.4`, `.5` | eSPI, audio, SMBus, flash | refused | refused | refused | refused |
| `0a:00.0` | card reader | refused | refused | refused until G6 | the same |
| `00:02.0` | graphics | refused (`RMRR`) | the same | the same | the same |
| `05:00.0`, `01:00.0`, `00:04.0` | drive, second graphics chip, `1180` device | handed out | as today | as today | as today |

What could still stop it, all **(unverified)**:

- whether the shared SRAM takes "off", and whether anything misses it. Its datasheet
  calls it the power controller's memory, and shows memory decoding off as the state
  after reset [3];
- whether the USB-C controller works with its Thunderbolt neighbour off;
- whether the firmware touches the USB controller after the start.

**What each still needs.** The figures are those of `docs/design-laptop-network.md`
5 and 7.4.

| Device | Missing |
|---|---|
| USB controller | Controller driver, 2 000 + 1 300 lines; USB core, 1 100 + 900. Then one driver for each kind of device; for a network adapter 700 + 600 |
| Wi-Fi | A borrowed driver and 802.11 stack, about 48 000 lines of C, Intel's closed firmware file, and a layer to run them. Months for people |
| Wired port | Would be 1 700 + 1 300 lines, but stays refused |

For **the network** the M.2 card of that document is still the shortest way, and
needs no change of rule. This change pays for USB: keyboards, sticks and adapters.

### 7.2 Other PCs

- **A plug-in card with several functions**, such as graphics with sound: the second
  shape of 5.1, if its slot is not hot-plug capable.
- **USB on an older PC** often has firmware-reserved memory; VT-d names USB as a
  user of it [2]. The kernel then leaves the whole unit alone
  (`docs/iommu.md` 12.2), and everything under it is refused. Stage K3 of
  `docs/design-nvme.md` 3 would free the unit's other devices, but not a USB
  controller with such memory: that one stays refused. The laptop has none.

## 8. Tests

### 8.1 What QEMU shows

Tried on 2026-12-25 with QEMU 11.2.0, `q35`, two `edu` functions, driven through its
test interface without a guest:

| Set-up | Result |
|---|---|
| Functions 0 and 1 of `00:10`, no IOMMU; 0 writes to 1's register | arrives |
| The same, memory decoding of 1 off | does not arrive |
| 0 programs 1's DMA engine; 1 copies a word of memory | works; with 1's bus mastering off it does not |
| With `intel-iommu`, the register not mapped | refused, a fault recorded for `00:10.0` |
| With `intel-iommu`, the register mapped for 0 | arrives |
| Two devices behind `pcie-pci-bridge` | both fault as `02:00.0`: one identifier |
| Two functions behind a `pcie-root-port` | fault as `01:00.0` and `01:00.1` |

So **QEMU does not model a short way inside a device**. With an IOMMU, every request
of a function goes to it. A test that "the neighbour was not reached" would pass in
QEMU even if the kernel switched nothing off. The tests must look at the switches.

### 8.2 Plan

| Where | What |
|---|---|
| Host, `iommu/tests/rule.rs` | Each row of 5.2, and pairs of rows for the order. The laptop's tree: every function against 7.1. The table in code is the table here |
| Host, on a made-up configuration space | A sibling that ignores a switch, comes back on, changes its identity, appears late, answers ones, or loops its capability list |
| Host, `core/src/tests/dma.rs` | Claim with and without `accept::SHARED`; the window over a neighbour's BAR; a marked group detaches; the end of one of two holders |
| Fuzz target `group` | Any configuration space, `DMAR` and options. Checks: no panic, bounded reads; without an option the answer of today's rule; never `SHARED` with a member of 5.3; after a claim every sibling is off, or the claim was refused |
| QEMU `x86-shared-edu` | `edu,multifunction=on` and a second `edu`, the option given: the DMA test of `docs/iommu.md` 12.5 on function 0; the kernel's line that function 1 is off; function 1 refused with reason 15 |
| QEMU `x86-shared-refused` | No option; an option that leaves one out; one that names `00:1f`, which `q35` also has as a shared device; `intremap=off`; a hot-plug port |
| QEMU `x86-shared-rootport`, `-restart` | The group behind a root port; the driver ended and started again, function 1 off throughout |
| QEMU `x86-shared-two` (G5) | Both named, two programs, two spaces; each outside its own windows is refused |

**Not to be had in QEMU**: a direct path between functions; a function that ignores
its switch; hidden functions; firmware that interferes; ACS that has an effect. Such
cases are host tests, or hardware.

### 8.3 What only hardware can show

One experiment gives evidence on the main assumption. With the USB driver running,
aim one of the controller's own *reads* at an address where a sibling's register
would be, with no window there:

| Outcome | Meaning |
|---|---|
| The IOMMU records a fault from `00:14.0` | The request went up. For this pair and this address there is no short way |
| No fault | The request did not go up: there is a short way, or the device dropped it |

A sibling that is off answers neither way, so the second outcome needs one switched
on (decision 8). It is evidence for one machine, not a proof.

## 9. Stages

Sizes are code + tests, in lines.

| Stage | What | Size | Useful by itself because |
|---|---|---|---|
| G0 | The repair of 4.5. The hardware report prints each group, its members' switches and capabilities, and the row of 5.2 that applies | 180 + 160 | Closes a gap; one read-only boot of the laptop answers several questions of 7.1 |
| G1 | The rule, the option and the fuzz target in the `iommu` crate, not yet used by the kernel | 350 + 600 | The table can be reviewed and attacked before it decides anything |
| G2 | The kernel: holding off, checks, `accept::SHARED`, the printed lines, ABI 4.3; `root`'s policy; the first four QEMU lines | 300 + 350 | Model (b) works, in QEMU |
| G3 | A laptop stick that claims `00:14.0`, holds the siblings off, reads the controller's fixed registers and lets go. No DMA | 150 + 60 | Shows that real siblings take the switches, before a USB driver is written |
| G4 | The USB controller driver, with its own design note | 2 000 + 1 300, then the core | The first real use |
| G5 | Model (c): several named functions, two programs | 120 + 200 | USB and Wi-Fi together, once there is Wi-Fi |
| G6 | No consent needed where ACS does it: every function of a card has the capability, and its redirects are on or declared absent, behind a port with ACS. And a port that shares its device with *empty* ports, which are held off: the card reader | 150 + 250 | Narrower than sharing; helps server cards |

G0 needs no decision on the rule. G4 is the large one, and G1 to G3 are worth
building only if it is wanted.

## 10. Decisions for the owner

1. **May the rule change at all, in the form of section 5?** It costs a proof: for
   a named group, isolation inside a device is then assumed and not shown. Not
   doing it leaves the laptop, and PCs built like it, without built-in USB. *Recommend:* yes.
2. **Must the owner name each group, or is it automatic wherever the table allows?**
   Naming costs a rebuild or an edited file for each machine, and an unprepared PC
   has no USB. Automatic means that nobody has looked. *Recommend:* naming, and ask
   again after G4 and the experiment of 8.3.
3. **Where may the option come from?** *Recommend:* as today's options: the file
   with Secure Boot off, the image alone with it on. "Only ever the image" costs a
   build for each try, and gains nothing while the kernel can be replaced.
4. **May the laptop's shared SRAM be held off?** We do not know what the power
   controller's firmware does with it. At worst the machine hangs or sleeps badly
   until it is switched off. If not, `00:14.0` and `00:14.3` stay refused.
   *Recommend:* yes, after G0 has shown its state, and first on the G3 stick.
5. **May two drivers share a group (c)?** It costs the separation between them if
   one is hostile. *Recommend:* yes in principle, built only when a second driver
   exists.
6. **Is the wired port closed for good?** *Recommend:* yes, and the option cannot
   open it. Its neighbours lead to the firmware's storage.
7. **May a storage driver use a shared function?** It would help PCs whose disk
   controller shares a device, and would put the disk's data at risk from a
   neighbour. *Recommend:* no.
8. **May the laptop run the experiment of 8.3 with a sibling switched on?** It costs
   a small risk to that boot. *Recommend:* yes, reads only, when G4 runs there.
9. **When a group changes under a running driver: cut it off, or only refuse new
   claims?** Cutting off can end USB in the middle of work. *Recommend:* cut off;
   the ground on which it was given has gone.

## 11. What is unverified

- **The central one:** whether functions `00:14.x` or `00:0d.x` have a way to each
  other that passes no IOMMU. No source found settles it. Nor whether the laptop has
  hidden functions, in `00:1f` or elsewhere.
- That real siblings take and keep the switches, and that nothing misses them.
  That firmware leaves them alone between two checks: the kernel does not watch.
- What the PCI Express specification says now, where marked "from memory". Only the
  change of 2006 was read; the numbering and details of today's text may differ.
- What the USB-C and Thunderbolt controllers share: the processor's datasheet was
  not read. Whether a forged function number passes the root port (section 3).
- The chipset facts are the datasheet's, for the family. The laptop's own registers
  beyond its report were not read, and the report file itself is not in the
  repository: its content is taken from the tests and notes that cite it.
- Every estimate of size. Nothing was run on the laptop, and no Nacre kernel was
  run for this note.

## 12. Sources

Read 2026-12-25.

1. PCI-SIG, engineering change notice *Access Control Services*, 2006:
   <https://pdos.csail.mit.edu/~sbw/links/ECN_access_control_061011.pdf>, sections
   6.11.1.2, 6.11.2 and 6.11.3. The current base specification was not read.
2. Intel, VT-d Architecture Specification, revision 4.0, D51397-015:
   <https://cdrdv2-public.intel.com/671081/vt-directed-io-spec.pdf>, sections 3.12,
   3.15, 3.17, 4.2.4, 5.1.1, 8.4.
3. Intel, 500 Series Chipset Family Platform Controller Hub datasheet. Volume 1,
   document 635218, revision 008: device identifiers, 3.1.1, memory map, power
   management. Volume 2, document 636174, revision 002: chapter 2 (eSPI), 3 (P2SB:
   command register and 3.1.21), 8 (wired port), 19 (USB: 19.1, 19.1.27, 19.2.67),
   21 (shared SRAM). <https://cdrdv2.intel.com/v1/dl/getContent/635218>,
   <https://cdrdv2.intel.com/v1/dl/getContent/636174>.
4. Linux 6.12, read to learn what it does: `drivers/iommu/iommu.c:1380-1574`,
   `drivers/pci/pci.c:3567-3665`, `drivers/pci/quirks.c:4956-5088`,
   `drivers/pci/search.c:28-110`, `drivers/iommu/dma-iommu.c:517`,
   `drivers/vfio/pci/vfio_pci_core.c` (`vfio_pci_dev_set_hot_reset`).
5. Linux, *VFIO*: <https://docs.kernel.org/driver-api/vfio.html>, "Groups, Devices,
   and IOMMUs".
6. QEMU 11.0 source, for 8.1: `hw/misc/edu.c`, `hw/pci/pci.c`
   (`pci_device_iommu_address_space`), `hw/pci/pcie.c` (`pcie_acs_init`),
   `hw/i386/intel_iommu.c`. The runs were made with 11.2.0.
