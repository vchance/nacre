# Handing out devices that share an isolation group

Status: **G1 and G2 built**, 2026-12-25: the rule in the `iommu` crate
(`iommu/src/share.rs`) and the kernel that uses it (`docs/iommu.md` 11.10). It
ran on the laptop once, on 2026-12-26: `00:14.0` was claimed with `00:14.2` and
`00:14.3` held off, and read a USB stick (`docs/design-usb.md` 10.6). The owner's decisions of
the same day are in section 10, and sections 1, 4 to 6, 9 and 10 follow them.
Written against `8097ae0` (`master`).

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

- **Hand out one function of a shared group, with every other function of the
  group switched off by the kernel. This is automatic**, wherever the table of
  5.2 allows it. Off means no memory or I/O decoding, no bus mastering, no
  interrupts, and no program can claim it. The first claim decides which member
  it is, for the boot.
- **What may be in such a group is a list, and so is what may be handed out.**
  Held off: network, RAM, USB, multimedia and wireless functions. Handed out:
  network functions and USB host controllers. A member of any other class, one
  that is unknown, or a value that cannot be read refuses the whole group.
- **Some groups are never shared**: those with a host bridge, an eSPI or LPC
  bridge, SMBus, a flash controller or the management engine, one with
  firmware-reserved memory, one behind a hot-plug slot, and one the kernel
  itself uses.
- **`shared-groups=off` gives the old rule back exactly** (5.4).
- **What stays protected.** The IOMMU still confines the function's access to
  memory. A hostile driver does not get at the kernel's memory by way of a
  sibling either: a sibling that is off has no bus mastering and no entry in the
  IOMMU's tables. It is not wholly silent: a function may still send a PME or a
  PCI Express error message (5.5), which are not transfers to memory.
- **What is lost.** Today isolation follows from the paths alone. For a shared
  group it rests on two things more: that the siblings obey their "off" switch,
  and that the vendor left no other way between them. If that is wrong, a hostile
  driver can work the registers of its siblings. Nobody is asked first.
- **This is not `trusted-dma=`.** That option gives a driver all of memory, on a
  machine with no IOMMU. This needs a driven IOMMU.
- **On the laptop** the rule allows the chipset's USB controller, or the Wi-Fi
  in place of it. The USB-C controller stays refused: its neighbour is the
  Thunderbolt controller, which is not on the list. The **wired port stays refused**: the eSPI bridge
  beside it cannot be switched off [3], and the flash controller is there too.
- **This alone makes no device work.** Nacre has no Wi-Fi driver.
- **A gap in the old rule, found on the way**: a root-bus device whose function 0
  does not announce its other functions passed as alone (4.5). Closed since.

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

**The worst case**, if the siblings' switches do not hold or there is a way
past them: a hostile driver that reaches a sibling's registers may hang the
machine, or rewrite that device's own firmware where its registers allow it,
which stays after a reboot.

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

This is what "USB and Wi-Fi together" needs. **Not built** (decision 5): the
first claim decides, and the other members answer `HELD_OFF`.

### 4.4 (d) Consent of the owner, for one machine

A boot option that names the group. **Not taken** (decision 2): sharing is
automatic, so that a PC nobody has prepared has its USB. What naming would have
given, a person who looked at what a sibling is, has to come from the two class
lists of 5.3 instead, and the owner keeps one switch, `shared-groups=off`.

| | `trusted-dma=` | a shared group |
|---|---|---|
| Machine | has no IOMMU on the path | has one, and the kernel drives it |
| The driver reaches | **all of memory**, the kernel's too | its windows; at worst its siblings' registers |
| The driver joins | the trusted base of everything | the trusted base of its group |
| Who asks for it | the owner, for one function | nobody: it is the default |
| Can override the kernel's refusal | no | no |

### 4.5 Rejected, and one repair

| Model | Why it fails |
|---|---|
| Hand out A and ignore the siblings | A sibling that decodes memory can be used; nothing would even look |
| Believe integrated functions are separate, by VT-d 3.17 | It speaks of requests through the root complex. The laptop's USB controller has no PCI Express capability in its datasheet [3], so not even Linux's exception covers it |
| Everything behind a PCIe-to-PCI bridge or a switch as one group | Possible later; no machine of ours needs it. Stays refused |

**The repair.** For a function on a root bus the rule counted the functions that
the walk listed, and the walk asks for functions 1 to 7 only if function 0 says
there are some (`pci/src/scan.rs`). A root-bus device whose function 0 does not
say so passed as alone. Since built: the functions are asked directly
(`iommu/src/rule.rs`, `siblings`), at boot and at the claim.

## 5. The rule

### 5.1 The group

Read from configuration space at boot, and again at each claim and attach
(`share::read`). The walk's list is compared with it and does not make it.

| Where the function is | Its group |
|---|---|
| On a root bus | Functions 0 to 7 of its device, each asked directly |
| Behind a root port on a root bus, the port alone in its device, with one bus below | The port, and functions 0 to 7 of device 0 on that bus, each asked directly |
| Anywhere else | Not known: refused, as before |

So a group has at most 8 members, besides the port. A port that forwards ARI may
have functions 8 to 255 behind it: such a group of more than one is refused. A port that is itself one of several
functions (`SHARED_PORT`) stays refused; `docs/design-shared-ports.md` proposes
when it need not.

Of each member the kernel keeps its IDs, class and header type, where its MSI,
MSI-X and ATS capabilities are, whether it has virtual functions on, and whether
the kernel uses it. The capability lists are followed strictly: all ones, a
pointer into the header, a loop, or a second capability of a kind that is to be
switched off make the member **unreadable**, since a list cut short would leave
a switch on. The extended list is read only of a function with a PCI Express
capability: without one there is no extended configuration space.

### 5.2 The decision table

For function `f` with group `G` (`share::verdict`). **The first row that applies
decides.**

| # | Condition | Answer |
|---|---|---|
| 0 | `shared-groups=off` | **today's rule** |
| 1 | `f` is not an endpoint, or is a host bridge | today's rule: `NOT_ENDPOINT`, `HOST_BRIDGE` |
| 2 | `G` is not known | today's rule: `BEHIND_BRIDGE`, `SHARED_PORT` |
| 3 | `G` is `f` alone (the port not counted) | **today's rule**, unchanged; behind a port that forwards ARI it asks every routing ID of the bus itself |
| 4 | The port forwards ARI (and `G` has more than `f`) | `GROUP_UNSAFE` |
| 5 | A member may never share (5.3) | `GROUP_UNSAFE` |
| 6 | A member is unreadable, has virtual functions on, or is of a class that may not be held off | `GROUP_UNSAFE` |
| 7 | The members are not exactly what the walk found and kept, with the same IDs, class and kind of header; or it did not keep every function | `GROUP_UNSAFE` |
| 8 | No IOMMU table, or one that cannot be read | `NOT_TRUSTED`, `NOT_DRIVEN` |
| 9 | An `RMRR` names a member or the port | `RESERVED` |
| 10 | The members and the port are not all under one unit that the kernel drives | `CONFLICT`, `NOT_TRUSTED`, `NOT_DRIVEN` |
| 11 | Interrupts are not remapped | `GROUP_UNSAFE` |
| 12 | The port's slot is hot-plug capable, whatever `hot-plug-ports=` says | `HOT_PLUG` |
| 13 | The port did not take its settings before | `PORT_REFUSED` |
| 14 | `G` is marked: it changed, or a member did not switch off or was on again | `GROUP_CHANGED` |
| 15 | Another member was claimed this boot | `HELD_OFF` |
| 16 | `f` is not of a class that may be handed out | `HELD_OFF` |
| 17 | Otherwise | **confined by the unit, marked `SHARED`** |

`trusted-dma=` never makes a member of a shared group trusted.

Rows 0 to 3 mean: where the old rule hands a function out, the new one gives the
same answer, and it shares only where the old one said `MULTI_FUNCTION` or
`SHARED_GROUP`. A property test checks both on made-up machines.

What differs from the proposal: there is no row for an option that names the
group or whose list differs. What stands in its place is row 7 at boot, and at
each claim and attach the whole group read again and compared with boot (5.5).
`RESERVED` is said before the unit is looked at, as the old rule does: a unit
with such memory is not driven, and `NOT_DRIVEN` would hide the reason.

Row 7 also refuses a device whose function 0 does not say it has others, and a
conventional PCI device that answers alike at every function number: the walk
lists function 0 alone.

### 5.3 Who may be a member, and who may be handed out

**May never share**, said before anything else about the members:

| Member | How it is known | Why |
|---|---|---|
| Host bridge | class `0600` | the chipset itself |
| ISA, LPC or eSPI bridge | `0601` | firmware, embedded controller, keyboard; cannot be switched off |
| Any other bridge | other `06xx`, or a bridge's header | leads elsewhere |
| SMBus | `0c05` | memory modules' chips, sensors, chargers |
| Flash or other serial bus controller | `0c80` | the firmware's own storage |
| Management engine | `0780`, on a root bus | a second computer with its own access |
| Unnamed "memory controller, other" and "system peripheral, other" | `0580`, `0880` | often chipset control registers |
| A function the kernel uses | its BAR holds the kernel's screen | the kernel would lose it |

**May be held off**, and nothing else may (`share::may_hold_off`). Class codes
are what a device says of itself, and nobody looks first, so the list is what is
allowed and not what is forbidden.

| Class | What | Why it may answer nothing | May be handed out |
|---|---|---|---|
| `02xx` | network | a port or radio that is off is off; nothing of the machine runs through it for the kernel. The management engine's own way to a wired port is not this | **yes** |
| `0500` | RAM | the laptop's shared SRAM: memory decoding is off after reset [3] (decision 4) | no |
| `0c0330` | USB host controller, xHCI | the firmware's keyboard emulation ends with it (4.2), and only once the firmware's switches say it has let go (`docs/iommu.md` 11.10) | **yes** |
| `04xx` | multimedia: audio, video | nothing of the machine waits for it | no |
| `0dxx` | wireless: Bluetooth, infrared | as network | no: no driver, and none planned |

Every other function of class `0c03` refuses the group: USB4 and Thunderbolt
(`0c0340`) make new paths on the bus, and an older controller's switches are
not read.

**Not on the list, with the reason.** *Recommendation: leave both off.*

| Class | Why not |
|---|---|
| `01xx`, storage | Holding it off takes a disk away for the boot, and without anyone asked: the first claim of a USB or network function would do it, before the disk's driver has had its turn or after. It may hold what firmware still writes, or an unflushed cache. A storage function is never handed out of a group anyway (decision 7), so allowing it as a sibling only buys the *other* member, at the price of the disk |
| `03xx`, display | It may be showing the screen. The kernel knows its own screen (the list above) but not what firmware or a later program draws on. Plug-in graphics cards with a USB-C controller, the case that would gain, also have a `0c80` function, which refuses them already |
| all else | nobody has thought about it |

**May be handed out** (`share::may_hand_out`): `02xx`, and xHCI.

### 5.4 The setting

    shared-groups=off

gives the old rule back exactly: no function is shared, and every answer is what
it was before. `shared-groups=on` is the default. Because it only narrows, it is
read the other way from the lists (`iommu/src/config.rs`): **whatever could have
been meant to say it turns sharing off.** That is any word not understood that
has `share` or `group` in it, in any case, and any byte that is not ASCII (a
UTF-8 byte order mark at the start is skipped) or a NUL inside the text, as a
file saved in UTF-16 has. Once off it stays off: a later `shared-groups=on`
does not take it back.

It comes from where the other options come from (6.5). The options text is cut at
1 024 bytes; G2 must treat a cut file as `off`, since the word may be what was
cut off. The same holds for a file that cannot be read, and for a boot volume that
cannot be opened. A boot from no file system (the network, or a kernel loaded
into memory) has no file beside it, and is not one of these.

### 5.5 Holding off, and what happens later

At the first claim (`share::claim`), before `f` is switched on:

1. the group and the port are read again and compared with boot;
2. for each sibling: the command register (no I/O, no memory, no bus mastering,
   Interrupt Disable), which stops it at once; then MSI, MSI-X and ATS off
   (`share::plan`). The command comes first: with bus mastering off it can send
   nothing while the rest is done;
3. the port is set to isolate (`rule::isolate`);
4. every switch of every sibling is read back, after all the writes, and the
   group and port compared again. If anything did not take, `G` is marked and
   the claim refused. Nothing is switched on again.

Interrupt Disable is asked of a sibling only if it has a pin interrupt: without
one the bit may be fixed at 0. No BAR of a sibling is measured, since measuring
writes it, and no power state is changed. The cost is some tens of configuration
accesses for each of at most 7 siblings.

The command write also clears Parity Error Response (bit 6) and SERR# Enable
(bit 8), so a sibling reports no error that way. **Not switched off:** the error
reporting enables of its PCI Express Device Control, and PME. Their messages go
to the root complex with the sibling's own identifier and are no transfer to
memory; the kernel takes no PME and no error interrupt. **(from memory)**

**What is lost with the siblings**, for the boot: whichever member is claimed
first, the others are gone. If the Wi-Fi of the laptop's `00:14` is claimed
first, its USB is lost until the next boot, and with it a stick or a keyboard on
that controller; a card with two network ports gives one. So `root` claims in a
fixed order, the network before USB (`docs/design-one-kernel.md` 2.2). The consequence:
where an Intel card and the xHCI controller are in one group, claiming the card switches
the controller off, and there is no USB keyboard for that boot. The log says so. (A
virtio-net in a shared group is not claimed, and switches nothing off.)

The state of a group over a boot is free, claimed by one, or marked
(`share::State`). It never becomes free again.

| Later event | Effect |
|---|---|
| A function appears or vanishes, changes, or a sibling is found switched on again | Seen at the next claim or attach of any member. That call is refused with `GROUP_CHANGED`, `G` is marked for the boot, and the kernel detaches what is attached and says so |
| It appears between two checks | **Not seen.** Without hot plug only firmware can do this. Section 11 |
| Hot plug | Cannot happen: row 12 |
| `f` is released | As today, bus mastering off and spent; new (G2): memory decoding off too. Today it stays on, which would leave registers open to a neighbour |
| The last member goes | The siblings stay off until the next boot |

A claim that finds `f` itself silent marks the group, where the old rule asks
again at the next claim: for a shared group silence is a change.

### 5.6 Two limits of rows 4 and 12

**ARI.** A function's own ARI capability may name a next function above 7 even
behind a port that does not forward ARI. Among two or more that is `GROUP_UNSAFE`
(row 4). **Today's rule has the same gap for a lone function 0** (row 3): it
asks functions 1 to 7 and reads no ARI capability, so a card whose only function
below 8 is 0 and which names function 8 is handed out as alone. Closing it in
the old rule is small, about ten lines in `rule::siblings` and its callers, but
makes the old rule stricter, so it is only described here.

**`hot-plug-ports=`.** Row 12 refuses a shared group behind a hot-plug slot
whether or not the option names the port, which a function alone may then use.
Kept so. **A decision for the owner** (H1 of the review): honour the option here
too. For it: the option is the owner saying that nothing is plugged into that
port while the machine runs, the same statement for one function as for two, and
many ports report a slot as hot-plug capable that no one can reach. Against: a
card put in later may have more functions than were ever switched off, and the
kernel sees that only at the next claim or attach.

## 6. Effects

### 6.1 Kernel interface

One minor version (4.3). A program that does not know the new mark cannot get
such a device. The numbers are free in `abi/src/lib.rs` as of 2026-12-25 (9.1).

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

One entry for each group of more than one function, the refused ones too:

    pci 0000:00:14.0: SHARED GROUP: confined by unit 2, but functions of one
      device may reach each other; one of them may be claimed, the others are
      then held off: 00:14.0 8086:43ed class 0c0330, 00:14.2 8086:43ef class
      050000 (held off only), 00:14.3 8086:43f0 class 028000
    pci 0000:00:1f.6: group not shared: 00:1f.0 is a bridge (reason 13)

With `shared-groups=off` it prints one line saying so. The claim is logged with
`SHARED` and the members held off, and the count of such claims joins the report
at the end.

### 6.5 Signed boot

The setting goes the way of the others (`docs/design-signed-boot.md` 2.4). With
Secure Boot on, or its state unreadable, `NACRE.CFG` is not opened, and only
options compiled into the signed image count. With it off, the file, if there is
one, stands in place of the compiled-in text.

**Sharing is the default, so a signed image with no options shares.** A strict
image is made by compiling the setting in and signing what comes out:

    NACRE_BOOT_OPTIONS='shared-groups=off' \
      cargo build --release -p kernel --target x86_64-unknown-uefi

with the features the image needs, then signed as `docs/design-signed-boot.md`
3 says. One limit: `scripts/laptop-stick.py` drops `NACRE_BOOT_OPTIONS`, so it
does not make a strict image as it stands. **Compiled in, `off` stands** even
where a `NACRE.CFG` without the word is read: the word only narrows. An options
file that is cut short, or opened and not read, counts as `off` too.

Whoever can write the file can only narrow this rule, not widen it.
`scripts/test-secure-boot.py` asks for both.

## 7. Where it helps

### 7.1 The laptop, function by function

From its report, as `iommu/tests/space/mod.rs` reproduces it; names from the
datasheet [3]. The column "(b)" is what G1's rule answers for that tree
(`iommu/tests/share.rs`, `the_laptop_as_section_7_1_says`). **Nothing was tried on
the machine**: its capability lists, and whether its functions take "off", are
not known, and either can refuse a group that this table allows.

| Function | What | Today | (a) one owner | (b) built in G1 | (c) later |
|---|---|---|---|---|---|
| `00:14.0` | USB controller | refused | with `.2`, `.3` | **could**; SRAM and Wi-Fi off | could, with Wi-Fi |
| `00:14.2` | shared SRAM | refused | with the group | held off only | held off only |
| `00:14.3` | Wi-Fi | refused | with the group | **could**; USB controller off | could, with USB |
| `00:0d.0` | USB controller of the USB-C port | refused | with `.2` | refused: `.2` is not on the list | the same |
| `00:0d.2` | Thunderbolt controller | refused | with the group | refused (`0c0340`) | refused |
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
- whether the firmware touches the USB controller after the start.

**What each still needs.** The figures are those of `docs/design-laptop-network.md`
5 and 7.4.

| Device | Missing |
|---|---|
| USB controller | An xHCI driver and a USB core are built since this was written (`docs/design-usb.md`), tried in QEMU; neither on this machine. A network adapter on it still needs its driver |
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
| Host, `iommu/tests/share.rs` (built) | The rows of 5.2, and pairs of rows for the order. The laptop's tree: every function against 7.1. `shared-groups=off` against the old rule on made-up machines |
| Host, the same file (built) | A sibling that ignores a switch, comes back on, changes its identity, appears late, answers ones, or loops its capability list |
| Host, `core/src/tests/dma.rs` | Claim with and without `accept::SHARED`; the window over a neighbour's BAR; a marked group detaches; the end of one of two holders |
| Fuzz target `group` (built) | Made-up devices, ports, machines and options, and changes between claims. Checks against its own reading of 5.3 and of the input that made the machine: never a shared group with a member that may not be one, with virtual functions on or naming a function above 7; none where the input put reserved memory or a second unit on a member, a hot-plug slot or ARI forwarding on the port; never two members; never without every sibling in the plan; after a claim, the siblings' decoding, mastering, errors, pin, MSI, MSI-X and ATS off and the port forwarding with the isolating bits its ACS has; never without a driven unit and remapped interrupts; `off` turns sharing off. It does not check the other rows, the order of the writes, or which refusal is answered |
| QEMU `x86-shared` (G2) | Two functions of one device of listed classes, for example `virtio-net-pci` or `e1000e` with `multifunction=on` and `qemu-xhci`: one claimed and doing DMA; the kernel's line that the other is off; the other refused with reason 15. **`edu` cannot be used**: its class `00ff` is not listed, and its group is refused |
| QEMU `x86-shared-refused` (G2) | `shared-groups=off`; `00:1f`, which `q35` also has as a shared device; an `edu` beside a network function; `intremap=off`; a hot-plug port |
| QEMU `x86-shared-rootport`, `-restart` (G2) | The group behind a root port; the driver ended and started again, the other function off throughout |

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
| G0 | The repair of 4.5 (built). The hardware report prints each group, its members' switches and capabilities, and the row of 5.2 that applies (not built) | 180 + 160 | One read-only boot of the laptop answers several questions of 7.1 |
| G1 | **Built.** The rule, the setting and the fuzz target in the `iommu` crate | 450 + 900 | The table can be reviewed and attacked before it decides anything |
| G2 | **Built.** The kernel: 9.1; `root`'s policy; the QEMU lines of 8.2 | 300 + 350 | Model (b) works, in QEMU |
| G3 | A laptop stick that claims `00:14.0`, holds the siblings off, reads the controller's fixed registers and lets go. No DMA | 150 + 60 | Shows that real siblings take the switches |
| G4 | The experiment of 8.3 with the USB driver running | small | Evidence on the main assumption |
| G5 | Model (c): two members, two programs. Not decided to build | 120 + 200 | USB and Wi-Fi together, once there is Wi-Fi |
| G6 | No holding off where ACS does it: every function of a card has the capability, and its redirects are on or declared absent, behind a port with ACS. Ports that share a device with other ports, the card reader's among them, have a design of their own: `docs/design-shared-ports.md` | 100 + 150 | Narrower than sharing; helps server cards |

### 9.1 What G2 needed

Built, with three things added: the claim is refused where a USB controller to
be held off may still be the firmware's (`docs/iommu.md` 11.10); a function
that changed since its claim is refused at the attach instead of stopping the
kernel; a released function stays spent, so its siblings stay off.

**ABI**, checked against `abi/src/lib.rs` on 2026-12-25 (version 4.2):

| Addition | Number | Free because |
|---|---|---|
| Version | 4.3 (`VERSION_MINOR` 3) | it is 2 |
| `PCI_CLAIM`, fourth argument, `accept::SHARED` | 1 | the argument is ignored; there is no `accept` module yet |
| `dma::quality::SHARED` | 128 | bits 1 to 64 are used; the reason begins at bit 8 |
| `dma::reason::GROUP_UNSAFE`, `GROUP_CHANGED`, `HELD_OFF` | 13, 14, 15 | the last is `HOT_PLUG`, 12 |
| `PCI_INFO`, `which` = 5 | 5 | 0 is a BAR, 1 to 4 are virtio |

No new call and no new feature bit. `share::Refusal` maps to them: `Rule(r)` to
`r`, `Unsafe` to 13, `Changed` to 14, `HeldOff` to 15.

**The kernel.**

- At boot, `share::read` for each endpoint, with "used" true for the function
  whose BAR holds the screen; one `share::State` for each group, shared by its
  members. At most 64 functions are kept, so at most 32 groups.
- `pci_quality` asks `share::verdict`. A `Shared` function is claimed through
  `share::claim`, not `rule::prepare`, which refuses any sibling. The claim
  comes before the function is measured or switched on.
- A claim of a member of a claimed group must reach `share::claim` although the
  verdict already says `HELD_OFF`: that is where a sibling found on again is
  seen. Today `PCI_CLAIM` stops at the verdict.
- Each attach calls `share::attach`; on `Marked` the kernel detaches what of the
  group is attached.
- `share::context_buses` in place of `rule::context_buses`, or a card behind a
  root port has no context table. No context entry for a held-off member.
- Release: memory decoding off too.
- `DMA_MAP` and attach refuse a window over a claimed member's BAR (6.1).
- An options file cut at 1 024 bytes turns sharing off.
- The lines of 6.4; the hardware report.

## 10. Decisions

Taken by the owner, 2026-12-25, unless marked open.

| # | Question | Decided |
|---|---|---|
| 1 | May the rule change? | **Yes**, as in section 5 |
| 2 | Named, or automatic? | **Automatic** wherever the table allows. No option names a group. `shared-groups=off` gives the old rule back |
| 3 | Where may the setting come from? | As today's options; the proposal's recommendation, built so |
| 4 | May the laptop's shared SRAM be held off? | **Yes**. It is never handed out |
| 5 | May two drivers share a group (c)? | **Open** in principle; not built. The first claim decides |
| 6 | Is the wired port closed for good? | **Yes**: the list of 5.3 that never shares comes first |
| 7 | May a storage driver use a shared function? | **No**: storage is on neither list |
| 8 | May the laptop run the experiment of 8.3 with a sibling switched on? | **Open**, until G4 |
| 9 | A group changes under a running driver? | **Cut it off**, and refuse for the boot |

With the decisions came the instruction that the class list is now the strong
net, and starts narrow (5.3). Storage and display are recommended to stay off it.

## 11. What is unverified

- **The central one:** whether functions `00:14.x` or `00:0d.x` have a way to each
  other that passes no IOMMU. No source found settles it. Nor whether the laptop has
  hidden functions, in `00:1f` or elsewhere.
- That real siblings take and keep the switches, and that nothing misses them.
  Nobody is asked first, so this is assumed of every PC, not of one.
- That a device says its class truly. A sibling that calls itself something on
  the list and is chipset control would be held off.
- That real functions have capability lists as strict as 5.1 asks. A device that
  ends a list with all ones is refused.
  That firmware leaves them alone between two checks: the kernel does not watch.
- What the PCI Express specification says now, where marked "from memory". Only the
  change of 2006 was read; the numbering and details of today's text may differ.
- What the USB-C and Thunderbolt controllers share: the processor's datasheet was
  not read. Whether a forged function number passes the root port (section 3).
- The chipset facts are the datasheet's, for the family. The laptop's own registers
  beyond its report were not read, and the report file itself is not in the
  repository: its content is taken from the tests and notes that cite it.
- Every estimate of size. Nothing was run on the laptop, and no Nacre kernel was
  run, when this note was written.

## 11.1 Future work

Not built, and none of it needed for what is built:

- A root-bus group does not ask that the kernel kept every function
  (`Tree::complete`), as a group behind a port does.
- Intel's 100 and 200 series have a thermal function (device `1180`) beside the
  USB controller, of a class that refuses the group. It could be listed by vendor
  and device after reading its datasheet.
- Ports that share a device with each other (G6).
- AMD's IOMMU is not driven at all, so none of this applies on an AMD machine.
- The hardware report could print each member's `0x100` region and Interrupt
  Disable.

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
