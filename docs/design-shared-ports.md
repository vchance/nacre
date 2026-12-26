# Handing out devices behind root ports that share a device

Status, 2026-12-25: **P1 and P2 are built** (`iommu::ports` and the kernel's part,
6.5); no real hardware has run P1. P3 and P4 are not built. It takes the place of the half of stage
G6 of `docs/design-shared-groups.md` that is about ports.

The question: Nacre refuses every device behind a PCIe root port that is one of
several functions of its device (`SHARED_PORT`). Most Intel chipsets and most AMD
processors build their ports that way (`00:1c.0`, `00:1c.4`, `00:1d.0` ...), so the
rule refuses much ordinary hardware. When may such a device be handed out?

Claims about the code cite `file:line` at `c9e85f9`. Hardware claims cite a source
of section 11 as [n]. **(from memory)** and **(unverified)** mean what they say.
Line counts of future code are estimates.

## 1. Summary

- **The proof is made port by port.** A request is judged at the port it comes in
  by. If that port sends every request up to the IOMMU, what hangs on the ports
  beside it does not matter.
- **The ground on which a device is handed out**: *every port of the port's device
  either redirects all requests to the root complex (ACS), or passes none up at
  all.* The kernel sets this, reads it back, and checks it again at each claim and
  attach.
- **Then two drivers may work behind two sibling ports at once**, a disk and a
  network card, each as well confined as behind a port of its own. The mark is
  plain `CONFINED`. Nothing is lost.
- **A device whose own port has no ACS** is a weaker case. It gets out only when
  nothing beside it can be hurt (4.2), and in a later stage.
- **Storage is never the one that pays.** No network card gets out in a way that
  could reach a disk behind a sibling port, and no disk is switched off for it.
- **No change of the ABI.** `shared-groups=off` gives today's answers.
- **On the laptop** one more device may be handed out, the card reader. Nacre has
  no driver for it.
- **On other PCs** the gain begins at Intel's **100 series**. The 100 to 400 series and
  the 6th and 7th generation mobile parts do not offer Upstream Forwarding (capability
  `0x0f`), which is not asked for (4.1). The 100 and 200 series need a small addition
  as well, which *also repairs a fault of today's rule* (3.4). **A slot left hot-plug
  capable is still refused**, which may cancel part of the gain on a board that leaves
  the bit on. **AMD gains nothing yet**: the kernel does not drive AMD's IOMMU, and most
  devices of such boards are behind a switch, which stays refused.

## 2. The danger

### 2.1 How a request can miss the IOMMU

Device A is behind port P1, B behind P2; P1 and P2 are functions of one device.
A's driver is hostile. It tells A to write to the address where B's registers are.

| Step | What happens |
|---|---|
| 1 | The request comes up the link into P1 |
| 2 | P1, or the block it shares with P2, compares the address with the windows of the other ports. Without ACS a match is "Route directly to peer-to-peer target" [1] |
| 3 | The request goes down through P2 to B. **No IOMMU saw it** |
| 4 | A's driver now works B's registers: it can make B write anything into the memory B's own driver gave it. For a disk: the disk's queues, so its contents |

The kernel's memory is not at stake: B's own requests still pass the IOMMU. At
stake are B, its data, and its driver.

Two smaller ways:

| Target | Can it be reached? |
|---|---|
| Configuration space of P1 or P2 | Not by a memory request: only the root complex makes configuration requests **(from memory)**. The window at which the processor reaches configuration space is behind the IOMMU |
| Registers of P1 itself in memory | Only if the port has a BAR. Intel's 500 series ports have none: their register list goes from `0Ch` to `18h` [2]. ACS does not clearly cover this case, so a port with a BAR is refused (4.1) |

**This is not special to ports that share a device.** The standard speaks of traffic
between "Root Ports", whether or not they are functions of one device [1]. Sharing a
device adds a likely short way; it is not the only one. See 2.4.

### 2.2 What each measure stops

A **hostile driver** can choose addresses. A **hostile device** (bad firmware) can
also forge the sender's number.

| Measure | Where | Stops | Does not stop |
|---|---|---|---|
| IOMMU | above all ports | what reaches it: B's registers are never mapped for A | what was turned round below it |
| ACS Request Redirect | the port A comes in by | step 2: the request goes up to be judged | requests that come in by *other* ports |
| ACS Upstream Forwarding | the same | a request to the port's own side of the bus; without it "undefined" [1] | |
| ACS Source Validation | the same | a sender's bus number that is not behind this port, so A cannot use B's DMA space | a wrong function number on the same bus. Completions |
| ACS Completion Redirect | the same | answers overtaking redirected requests. It is about order: they are delivered "without incurring additional ACS access control checks" [1] | a forged answer from a hostile *device* |
| ACS Translation Blocking | the same | addresses that claim to be translated | |
| ACS P2P Egress Control | the same | optional; Intel's 500 series lacks it [2]. With a clear vector bit it *undoes* the redirect [1] | so the kernel keeps it off |
| ACS Direct Translated P2P | the same | nothing: it *opens* a way past the redirects [1] | so the kernel keeps it off |
| Bus Master Enable off **at a port** | the port B comes in by | every memory and I/O request from behind it: "must be handled as Unsupported Requests" [2] | completions, messages. The processor still reaches B |
| Memory Space Enable off **at a port** | the port in front of B | every access to B's memory from above or beside: "master aborted" [2] | B's own requests |
| Windows closed | the same | the same as the row above | adds nothing and loses firmware's addresses. **Not used** |
| Secondary bus reset, link disable | the same | B altogether | throws away B's state, a disk's cache too. **Not used** |
| Holding off the devices themselves | B | as in G1 | not needed when their port is closed |
| DMA addresses kept clear of bridge windows | the driver | an honest driver's transfer landing in a peer by accident | a hostile driver |

Two things follow.

1. **ACS on the port of the sender is enough, whatever the target's port has.** It
   need not be on both, unless both send.
2. **Bus mastering off at a sibling port costs nothing** for a device under a driven
   IOMMU that nobody holds: the IOMMU refuses its DMA since boot anyway. A screen
   behind that port goes on working, since the processor writes to it.

### 2.3 What is left when all of it is on

- **We believe the port.** The kernel can read back that the redirect is on, not
  that it works.
- **The root complex decides what it does with a redirected request**; the ACS text
  leaves that open [1]. For VT-d the answer is given: translate first, and decode
  peers "only on the translated HPA" [3].
- A hostile *device* may forge completions, or send vendor messages, to a peer. ACS
  stops neither [1]. The peer would have to be waiting for that very answer.
- Shared bandwidth, a hung block that takes all ports with it, timing.
- **I/O requests are not redirected.** ACS redirects memory requests, not I/O requests,
  so a redirecting port may still pass a device's I/O request to the I/O window of a
  sibling (Intel's ACS text [9]). A hostile driver cannot make an ordinary PCIe endpoint send one; a hostile
  device could.

### 2.4 What today's rule asks of a lone port

| Asked | Where |
|---|---|
| A root port on a root bus, one bus below, one function on it | `iommu/src/rule.rs:412` |
| Function 0 of a device with no other function | `:392`, `:429` |
| No hot-plug slot, unless named | `:445` |
| **If** it has ACS: the five bits of `ACS_ISOLATE` that it has, all others off, read back | `:109`, `:332` |
| Port and endpoint as at boot, at claim and attach | `:189` |

**It does not require ACS** (`docs/design-nvme.md`, decision 2). A lone port without
it is trusted not to talk to *other* root ports, and nothing shows that. Linux does
the same: it joins what is below a port without ACS to that port, but joins the port
to others only if they are functions of the same device [4]. So the strong case below
stands on firmer ground than some of what is handed out today. Decision 2 asks what
to do about it.

## 3. What real ports have

### 3.1 The standard

A root port with an ACS capability must have Source Validation and Translation
Blocking. It must have Request Redirect if it supports traffic to other root ports,
and Completion Redirect with it [1]. A port may lack the capability, and that proves
nothing.

### 3.2 Intel chipsets

| Series | ACS | From |
|---|---|---|
| 5 to 9 (2009 to 2015) | No capability. Registers of its own do the like: a peer-decode register in the chipset's memory block, and a check of the bus number in each port | Linux [5] |
| 100, 200, and the mobile parts of that time | There, **laid out wrongly**: the control register is at offset 8, not 6 | Linux, citing Intel's errata [5] |
| 300 and later | Where the standard puts it. Linux lists no exception for them [5]; read by us only for the 500 series [2]. The 300 and 400 series offer no Upstream Forwarding (found in review) | |

In the 500 series the capability's own header is written **by the firmware**: "For
systems that support ACS ... BIOS should write a 000Dh to this register else it should
write 0" [2]. That fits the laptop, where `00:1c.7` has ACS and its sibling `00:1c.0`,
with nothing behind it, has none: firmware seems to have left it out for a port it did
not use **(our inference)**. So *a sibling without ACS is an ordinary sight on modern
machines*, and a rule that asked every port for ACS would refuse the laptop's reader.

The same datasheet gives the slot's "Hot Plug Capable" as **on** unless firmware clears
it [2]. How many boards clear it is **(unverified)**. Where it is left on, a device
goes from `SHARED_PORT` to `HOT_PLUG` (decision 3).

### 3.3 Processor ports and AMD

- Intel client processors up to about the 10th generation: no ACS on `00:01.x` ("do
  not support ACS" [6], written in 2014; the end of that range is from memory). The
  12th generation has it [7].
- AMD: function 0 of each port device is a "Dummy Host Bridge", the ports are functions
  1 and up. On one X670E board: `00:01.1`, `00:02.1`, `00:02.2`, `00:08.1`, `00:08.3`.
  Linux gives each a group of its own, and most of the board's devices are behind the
  chipset's **switch** [8].
- Old AMD southbridges are isolated by AMD's word [5]. That is about integrated
  functions, not ports.

### 3.4 A fault of today's rule, found on the way

On the 100 and 200 series `rule::isolate` writes the control bits where that chipset
has none, reads them back as zero, and refuses the port. So on those machines
**every** endpoint behind a chipset port is refused, a lone port's too: `CONFINED` at
boot, then `PORT_REFUSED` at the claim. Shown with a made-up port in a copy of the
host tests.

**Repaired by stage P2** (`rule::Layout`). It takes effect with the kernel as it is,
since `rule::isolate` is what the kernel calls.

| Which ports | Root ports of vendor `8086` with one of these IDs |
|---|---|
| 100 and C230 series | `a110` to `a11f`, `a167` to `a16a` |
| 200 series | `a290` to `a29f`, `a2e7` to `a2ee` |
| Mobile parts (Sunrise Point-LP) | `9d10` to `9d1b` |

The IDs were confirmed from Intel's documents [9] in the review of this branch, `9d1b`
(port 12, `00:1d.3`) among them, which the PCI ID database does not list. The layout is
Intel's erratum (23 of the 100 series, 22 of the 7th generation) and Linux's quirk [5].
The 200 series datasheet documents it too (335193, 13.1.48 and 13.1.49).
**Not found:** the specification update of the 200 series, and volume 2 of the 6th
generation mobile datasheet, so the layout of those mobile parts is inferred. The 300 series stays
out: Linux added it to the quirk and took it out again.

Before anything is written at offset 8, the registers must look the part: room for
both, no other capability starting in them, nothing in the high half of the dword at 4,
no reserved capability bit, no egress vector without egress control, no control bit the
capability does not offer. Else nothing is written and the port is refused. No other
device is written anywhere else than before.

What changes for a **lone** port of these chipsets:

| The port | Before | Now |
|---|---|---|
| with ACS | `CONFINED` at boot, `PORT_REFUSED` at every claim | **handed out**, its redirects on and read back |
| without ACS | handed out | the same |
| with ACS registers that do not look the part | `PORT_REFUSED` | the same, and nothing written to ACS |

The hardware report reads ACS at the same place.

## 4. The rule

### 4.1 The strong case

**Port device**: functions 0 to 7 of the device P1 belongs to, each asked directly. For
endpoint A behind P1:

| # | Condition | Else |
|---|---|---|
| 1 | `shared-groups` is on | today's rule |
| 2 | All that today's rule asks of A and P1, except that P1 is alone | today's reason |
| 3 | The functions that answer are exactly those the walk kept, and it kept all | `SHARED_PORT` |
| 4 | Each other function is a root port. (P4 adds: or an inert host bridge) | `SHARED_PORT` |
| 5 | P1 has SV, TB, RR and CR; UF is turned on where offered (below). No port of the device has a BAR set or its expansion ROM enabled | weak case, 4.2; until P3 `SHARED_PORT` |
| 6 | Each sibling port can be made **safe**, as below | `SHARED_PORT` |
| 7 | A's unit is driven. Never `TRUSTED` | today's reason, or `SHARED_PORT` |
| 8 | The port device is not marked | `GROUP_CHANGED` |

Then A is **`CONFINED`** (`WEAKER` with it if interrupts are not remapped, as today).

A sibling port is made safe in one of two ways:

| Sibling | Made safe by | What it costs |
|---|---|---|
| Has SV, TB, RR and CR, and the walk followed it to a bus of its own | Those on, and UF where offered, all other control bits off. Its command register is left alone | nothing. Its device can be claimed later, or stays with firmware |
| Any other: no ACS, only part of it, or no bus number | **Bus mastering off at the port.** Memory decoding stays | DMA from behind it, for the boot |

The second row needs what is behind that port to be nothing, or to be under a driven
unit with no `RMRR`. Else firmware may be using it, and the answer is `SHARED_PORT`. So
is a sibling whose bus numbers contradict the tree (`Below::Refused`). A port that has
no bus number counts as empty: nobody can use what is behind it.

**Why a port with no bus number is closed, not redirected**: its bus range reads as 0
to 0, so Source Validation would let through requests that call themselves bus 0,
which is where the chipset's own functions are.

A second endpoint, B behind P2, is judged by the same table. P2 is safe already, and
P1 too. So **B is handed out while A is in use**, in either order.

**Why Upstream Forwarding is not asked for.** Intel documents it as not supported on the
100 to 400 series and the 6th and 7th generation mobile parts (capability `0x0f`,
found in review): asking for it refuses all of them. It concerns only a request whose
target lies behind the **same** port it came in by. Behind the port of a function handed
out here there is that one function: a second one, also above function 7, and a switch
are refused (row 2), at boot, at the claim and at the attach. So there is no such target
but the function itself. **Before two functions that
both answer, or anything behind a switch, are handed out behind one port, the bit has to
be asked for again.** One function of a card whose others are held off
(`design-shared-groups.md`) needs none: the others answer nothing. A sibling port
without the bit does not matter either, as nothing behind it is handed out unless it
passes these rules itself. Where it is offered it is
turned on, and checked.

**Bus numbers that overlap** (found in review): the walk follows two ports on a root bus
whose ranges overlap, and a function on the shared bus was handed out, behind a port that
shares its device and behind a lone one. Both are now refused (`BEHIND_BRIDGE`,
`rule::overlapped`) if the function's bus is in the range of any bridge of the segment but
its own port. Only contradictory numbers are refused. The lone port's part takes effect
with the kernel as it is.

### 4.2 The weak case: A's own port has no ACS

A can then reach whatever answers behind its siblings. So nothing there may answer,
and nothing there may be in use. Two shapes, both with **memory decoding, I/O and bus
mastering off at every sibling port**:

| | Behind the siblings | Answer | Ground |
|---|---|---|---|
| W1 | nothing, on any of them | `CONFINED`, any class | The same as a lone port without ACS today |
| W2 | only functions that `share::may_hold_off` lists (network, USB, multimedia, wireless, RAM), at any depth | `CONFINED` and `SHARED`, for a class `share::may_hand_out` lists. Interrupt remapping required | G1's: the first claim decides, the others are lost for the boot |
| | anything else: **storage**, display, unknown, the kernel's screen, reserved memory | `GROUP_UNSAFE` | |

Once A is out by W1 or W2, every endpoint behind a sibling answers `HELD_OFF`. Once
anything is out by the strong case, a weak endpoint of that device answers `HELD_OFF`.

### 4.3 All cases, strongest first

"Auto": nobody has to name anything.

"Has ACS" here is the four bits of row 5: a port with capability `0x0f` has it, so the
rows below hold from the 100 series on. A function behind a slot that says it is
hot-plug capable is refused all the same, whatever its ACS.

| Case | Answer | Auto | Lost | Reason seen |
|---|---|---|---|---|
| Every port has ACS and takes it | **out**, several at once | yes | nothing | |
| A's port has ACS, a sibling has none and is empty (**the laptop**) | **out** | yes | nothing | |
| A's port has ACS, a sibling without has a device nobody has claimed | **out** | yes | that device's DMA, which was blocked already | the other: `SHARED_PORT`; with P3 `HELD_OFF` |
| Two confined drivers behind two ports with ACS | **both out** | yes | nothing | |
| The same, one of the ports without ACS | the one behind ACS only | yes | the other | as two rows up |
| The kernel's screen behind a sibling | **out** if A's port has ACS | yes | nothing: the processor still writes | |
| Firmware uses a device behind a sibling (`RMRR`) | **out** if both ports have ACS and that device has a unit of its own; else refused | yes | nothing | `SHARED_PORT`; under one unit `NOT_DRIVEN`, as today |
| Intel 100, 200 series | as the first rows, after P2 | yes | nothing | until then `PORT_REFUSED` |
| Intel 5 to 9 series | the weak case, P3 | yes | W2: the siblings | `HELD_OFF`, `GROUP_UNSAFE` |
| Sibling is an empty hot-plug slot | **out**; the port is redirected or closed, and stays so when something is plugged in | yes | what is plugged in later | |
| A is itself behind a hot-plug slot | refused as today | named by `hot-plug-ports=` | | `HOT_PLUG` |
| A sibling function is AMD's dummy host bridge | **out**, P4: class `0600`, plain header, no BAR, bus mastering off. Nothing is written to it | yes | nothing | until then `SHARED_PORT` |
| A sibling function is anything else, or cannot be read | refused | | | `SHARED_PORT` |
| A is behind a switch | refused as today | | | `BEHIND_BRIDGE` |

### 4.4 A disk and a network card

| Disk's port | Card's port | Disk | Card | Why |
|---|---|---|---|---|
| ACS | ACS | out | out | Neither reaches the other without the IOMMU. **Sound**, on 2.3 |
| ACS | none | out | **refused** | The card could reach the disk. The disk may not be held off, so the card never gets out, whoever asks first |
| none | ACS | **refused** | out | The disk could reach the card |
| none | none | refused | refused | |

So the answer does not depend on who claims first, and a disk is never endangered or
taken away by a card *of the same port device*. **One gap is older than this design**:
a card behind a *lone* port without ACS, and a disk behind any other port (2.4).

## 5. What it gives

### 5.1 The laptop

From its report as `iommu/tests/space/mod.rs` has it. Column "then" was computed with
a rough version of rows 3 to 5 of 4.1 in a copy of the rule.

| Device | Port | Today | Then |
|---|---|---|---|
| `0a:00.0` card reader | `00:1c.7`, ACS. Sibling `00:1c.0`: no ACS, empty | `SHARED_PORT` | **`CONFINED`, unit 2**; bus mastering off at `00:1c.0` |
| `05:00.0` drive | `00:1d.0`, alone | `CONFINED` | the same |
| `01:00.0` second graphics chip | `00:01.0`, alone | `CONFINED` | the same |
| behind `00:07.0`, Thunderbolt | many buses | `BEHIND_BRIDGE` | the same |
| all on the root bus | | | the same; `docs/design-shared-groups.md` 7.1 |

Two reservations. If the slot of `00:1c.7` says it is hot-plug capable the reader
answers `HOT_PLUG`; the report does not say. And no driver exists for it: on the
laptop this is a proof on hardware, not a gain.

### 5.2 Other PCs

From memory unless cited. No such machine was tried.

| Machine | Typical ports | Then |
|---|---|---|
| Intel desktop, 300 series and later | Wired port, Wi-Fi, M.2 drives on `1b.x`, `1c.x`, `1d.x` | **Out, together**, unless the slot is hot-plug capable. A wired port *inside* the chipset (`1f.6`) stays refused |
| Intel desktop, 100, 200 series | the same | The same, after P2. On all of these a slot left hot-plug capable stays refused (decision 3), which may cancel part of it |
| Intel desktop, 5 to 9 series | network on `1c.x`; the disk on the chipset's own SATA | P3: one device, if its neighbours may be held off |
| Intel processor ports `00:01.0` to `.2` | graphics, sometimes a drive; the others often hidden | Hidden ones do not answer: as today. If two are there and lack ACS: refused, since display may not be held off |
| 12th generation and later | `00:01.0`, `00:06.0`, each its own device | As today |
| AMD | ports beside a dummy host bridge | **Nothing**: with no driven IOMMU all of it is `NOT_TRUSTED` or refused. After an AMD IOMMU driver and P4: the drive and the graphics slot at the processor. What is behind the chipset's switch needs a rule for switches |

## 6. What changes

### 6.1 The rule (`iommu` crate)

| Part | Change |
|---|---|
| `iommu/src/ports.rs`, new | `Device`: for each of 8 functions its IDs, class, header, bus numbers, where ACS is and its word, BARs of a port, command. `read`, `verdict`, `secure` (4.1), `intact`. A state: free, open to several, held by one (P3), marked |
| `rule.rs:429` | Where it says `SHARED_PORT` it first asks `ports::verdict`. The tree gives the `Device`; a tree that has none gets today's answer, as with `shared-groups=off` |
| `rule::context_buses` (`:516`) | **Today's buses first, then the new ones.** A unit has 8 context tables (`iommu/src/vtd.rs:284`). In one pass, a newly allowed bus could take the table that the disk's bus has today |
| `share.rs`, `root_port` | A port that passes 4.1 counts as alone. So G1 works for a multi-function card behind a shared port. **Not with the weak case**: two weakenings are not put on top of each other |

### 6.2 The kernel

- Reads the port devices at boot, writes nothing. At most 16: there are at most 32
  bridges, and a port device here has two or more.
- **Claim**: compare with boot; make each sibling safe; `rule::isolate` on P1; read
  everything back. Siblings first, so that P1 never forwards beside an open one. A port
  already in use is compared and not written.
- **Attach**: the port and endpoint as today, and every sibling: IDs, class, header,
  bus numbers, and the ACS word or the command bit. About 6 reads for each, at most 42.
  *What is behind* a sibling is not compared: the port isolates whatever it is.
- **If it does not hold**: at the first claim, `PORT_REFUSED` for all of the device.
  After a claim, the device is marked, all its attached functions are detached (G2's
  way, now for several), and claims answer `GROUP_CHANGED`. This follows decision 9 of
  the shared groups. Only firmware can cause it.
- **Restart**: nothing new. Ports stay as set; the next instance attaches, which checks.
- **Release**: the function's bus mastering goes off, as today. No port is opened again.

### 6.3 The ABI, the setting, `root`

| | |
|---|---|
| ABI | **None.** The strong case and W1 give `CONFINED`; W2 gives `SHARED`, which a program must accept (4.3 of the ABI, built with G2). Reasons 9, 11, 13, 14, 15 exist |
| `PCI_INFO`, `which` = 5 | Unchanged: it speaks of functions of one device. For W2 the log names what was closed |
| `shared-groups=off` | Today's answers exactly. No sibling port is written |
| `root` | Nothing for the strong case. Storage drivers do not accept `SHARED`, so W2 never carries a disk |
| `DMA_MAP` | W1, W2: no window over any memory window of a root port, by G2's `dma_shadowed`. Without a redirect such a transfer may go astray. The strong case needs none |

### 6.4 What the kernel prints

One entry for each port device with an endpoint behind it:

    pci 0000:00:1c: root ports of one device: 00:1c.7 isolates; 00:1c.0 has no
      ACS and is closed upwards when a device behind the others is claimed
    pci 0000:00:1c: not separated: 00:1c.2 has no ACS and 01:00.0 behind 00:1c.0
      is storage, which is never switched off (reason 13)

And, new, for a **lone** port without ACS that has an endpoint behind it:

    pci 0000:00:1d.0: no ACS: nothing shows that 05:00.0 cannot reach devices
      behind other root ports

### 6.5 As built

In `iommu/src/ports.rs`: `Device` (a port device and its `State`: free, open, refused,
marked), `verdict`, `claim`, `attach`, `context_buses`. Where it differs from the above:

| Point | As built | Why |
|---|---|---|
| 6.1, `rule.rs` | `rule::verdict` answers as before; `ports::verdict` is asked beside it, as `share::verdict` is | the kernel cannot hand out behind a shared port by accident, with siblings unset |
| 6.1, `share.rs` | unchanged: **a function of a multi-function card behind a shared port stays `SHARED_PORT`** | G1 with sibling ports needs both claims in one. Not built |
| 6.2, a change after a claim | a change of a **port** (IDs, class, header, buses, BARs, ROM, ACS, bus mastering, a function come or gone) marks the device. A change of a **function**, or of whether its own port forwards, refuses that port alone | what is behind a port that isolates cannot hurt the others, which is why it is not compared |
| 6.2, first claim | a changed port, or any failure once something is written, refuses the whole device (`PORT_REFUSED`). A function that does not read as at boot, seen before the first write, refuses its port alone and the device stays free | a dead card claimed first must not take the disk with it |
| 4.1 row 6 | a closed sibling with a function on its secondary bus that the walk did not list is refused. On deeper buses unlisted functions are not asked | |
| 6.4, the report | the hardware report has a section for each port device: what the rule makes of its ports, each function's command, buses, BARs, ROM, ACS words and slot bit, and what the rule says of each endpoint | |
| 6.2, the cut | the functions of a marked device are cut off one by one, as G2's are (`pci_cut`): under the lock of the call that saw the change, not of the one hold of `STATE` | the core detaches; the lock over all calls is held throughout |

The kernel's part (`kernel/src/arch/x86_64/iommu.rs`): `ports::decide` is the one
place that says which rule a function is under; it asks `ports` only where today's
rule answers `SHARED_PORT`, and keeps that answer for a second function behind the
port or in the device. `PCI_INFO` may measure a function behind such a port before
it is claimed, as it does behind a lone port; only the function's own registers are
written.

How it was asked of the kernel:

- **One `Device` for each port device** with an endpoint behind one of its ports, read
  at boot after the walk (`Device::read` writes nothing). At most 16. Beyond that, pass
  none: today's answers. The `Port` facts inside it are the only ones used for these
  ports.
- **A claim that closes a sibling must not cut off a function in use there.** The table
  ensures it for what drivers hold: nothing behind a port that would be closed is ever
  handed out, by this rule or by today's, and a trusted device cannot be behind a shared
  port. What the kernel itself uses is not asked about. Today it starts no DMA behind a
  port; if it comes to, that device gets no `Device`.
- **A screen behind a sibling** goes on working: only bus mastering is cleared, and the
  processor's writes go down through Memory Space, which must be left on. A screen whose
  picture is in system memory without an `RMRR` was already cut off by the IOMMU.
- **Nothing else may set bus mastering on a port** of such a device, or reset the bus
  below one: release switches off the function only, and no port is opened again.
- **Context tables**: `ports::context_buses` in place of `share::context_buses`. It
  visits today's buses, then the shared cards', then these.
- The lines of 6.4, and the line of decision 2 for a lone port without ACS, are the
  kernel's to print.

Eight points from the review:

1. **No context table for the bus gives `NOT_DRIVEN` before the claim**, as
   `State::verdict` does today: `Out` for such a bus is turned into the refusal, and
   `ports::claim` is not called, so no port is written for it.
2. **One path decides** among today's rule, `share` and `ports` for a function. A
   function never holds a group claim and a port claim at once.
3. **Everything under one hold of `STATE`**, the reads and writes of configuration space
   too. No lock for each port device: a claim writes sibling ports and reads all of them,
   and nothing may come between.
4. **`Changed` detaches every function behind any port of the device**, with the flush
   finished before the lock is let go. It is `GROUP_CHANGED`. **`PortRefused` leaves
   nothing attached behind that port.**
5. **`rule::prepare` and `port_unchanged` never run for these ports.** `ports::claim`
   and `ports::attach` take their place.
6. **`mark`, `prepare`, claim and attach branch on the same answer**, and the claim
   comes before `measure_bars`.
7. **Sleep and resume** are a later matter: the ports' settings would be lost and have
   to be made and checked again before any driver runs.
8. **The hardware report prints each port's ACS words and slot bit**, for every function
   of a port device.

## 7. Tests

### 7.1 On the host

- `iommu/tests/ports.rs`: every row of 4.1 and 4.3, both orders of 4.4, the laptop's
  table. A sibling that ignores its switch, comes back on, changes its bus numbers,
  appears late. ACS with one bit missing, each in turn. A port with a BAR.
- `shared-groups=off` against today's rule on made-up machines. And with it on: where
  today's rule hands out, the answer is the same.
- Context tables: nine buses; today's eight keep theirs.
- Existing tests that say `SharedPort` for two ports with ACS, and for the laptop's
  reader, change with P1: three in `iommu/tests/rule.rs`, one in `iommu/tests/share.rs`.

### 7.2 Fuzzing

A target `ports`: made-up port devices, changes between claims. The check does not use
the rule's code. It is a small model of routing that reads the registers as they are:

> for each function handed out, and each other port of its device: could a memory
> request from behind that port, or from the function, go sideways?

A request goes sideways if the port it enters has bus mastering on and lacks a set
redirect, and another port decodes memory. For the strong case the answer must be no
for every port after every claim. For the weak case: from A's port only, with nothing
decoding. And never a storage function behind a port with memory decoding turned off.

### 7.3 QEMU

Tried 2026-12-25 with QEMU 11.2.0, `q35`, through its test interface, no guest, no
IOMMU: two `edu` devices behind `pcie-root-port` functions `1c.0` and `1c.1`. A copies a
word into B's register:

| Set-up | Result |
|---|---|
| as it starts | arrives |
| all five ACS bits on at A's port, and read back as on | **arrives**: ACS does nothing in QEMU |
| memory decoding off at B's port | does not arrive |
| bus mastering off at **A's port** | **arrives**: QEMU does not model it |
| bus mastering off at A | does not arrive |

So QEMU can show that the kernel sets and reads the registers and that both devices
work. **It cannot show that they isolate**: a test that "the neighbour was not reached"
would pass because of the IOMMU alone. `pcie-root-port` lists no option to leave ACS
out, so the weak case and a sibling without ACS are host tests.

**As built.** QEMU's `pcie-root-port` has a BAR, for its own message interrupts,
and no option takes it away, so row 5 refuses every device behind one (that is what
`x86-nvme-rootport`'s second port shows). The lines below run test builds
(feature `qemu-port-bars-test`) that clear that BAR, of `1b36:000c` only, before
the port devices are read. `ioh3420` has no BAR and no ACS, and stands for a
sibling without ACS.

| Line | What |
|---|---|
| `x86-ports` | two `virtio-rng` behind two of four sibling ports, one without ACS: both claimed and attached, the registers read from outside |
| `x86-ports-changed` | the same; a port is changed from outside between the claims: the first is cut off |
| `x86-ports-refused` | two functions behind a port, a hot-plug slot, a port without ACS |
| `x86-ports-off` | `shared-groups=off` |
| `x86-ports-shell-net` | the shell's disk and card behind sibling ports, both in use |
| `x86-ports-restart` | the same, the network driver ended and started again |
| `x86-ports-nvme` | the NVMe drive behind a port of a shared device, written |

The lines as planned were:

| Line | Topology |
|---|---|
| `x86-ports` | `pcie-root-port,chassis=1,addr=0x1c.0,multifunction=on,hotplug=off` with `nvme`; `chassis=2,addr=0x1c.1,hotplug=off` with `virtio-net-pci`; `chassis=3,addr=0x1c.2` empty, hot-plug on. Disk and network in use at once; the ports' registers printed after |
| `x86-ports-restart` | The same; the network driver is ended and started again while the disk works |
| `x86-ports-refused` | `shared-groups=off`; an `e1000e` as function 3 of the port device; a switch |
| `x86-nvme-rootport` (there) | Its second port expects `SHARED_PORT`; it now expects `CONFINED` |

### 7.4 Only on hardware

- That ports take and keep the settings. The laptop's reader shows it for one pair.
- That a closed port stops requests, and that a redirect works. A test: with drivers
  behind two sibling ports, aim one device's read at the other's register, unmapped. A
  fault recorded by the IOMMU under the first device's number means the request went up.
  No fault means that it did not. The laptop has no two devices behind sibling ports, so
  this needs another PC.
- What firmware does to a closed port. How common hot-plug capable slots are.

## 8. Stages

Sizes are code + tests, in lines. P1 needs the kernel part of G2 merged.

| Stage | What | Size | Useful by itself because |
|---|---|---|---|
| **P1** | The strong case: rule, kernel, fuzz target, QEMU lines, printed lines, the hardware report's port devices (ACS words, the dword after, BARs, slot) | 330 + 600 | The safest, and the largest gain: Intel 100 series and later (100 and 200 with P2), several devices at once, no loss; less where slots are left hot-plug capable. The laptop can show it |
| **P2** | The 100, 200 series layout of ACS, by the device IDs of Intel's datasheets, for lone and shared ports | 50 + 90 | Repairs 3.4 |
| **P3** | The weak case, W1 and W2 | 160 + 300 | Older Intel machines |
| **P4** | The inert host bridge as a sibling | 30 + 60 | Only with an AMD IOMMU driver. Not before |
| not proposed | The registers of the 5 to 9 series; switches | | The first means writing the chipset's memory block for machines over ten years old. The second is a design of its own, and what AMD boards need |

P2 does not depend on P1, and may come first if a machine of that age turns up.

## 9. The owner's decisions

2026-12-25. Ordinary hardware is to work without naming anything, as long as the kernel
can enforce the ground for it; critical functions stay protected.

| # | Question | Decided |
|---|---|---|
| 1 | May two drivers work behind sibling ports at once, one of them a disk's, on the word of the ports' ACS registers? | **Yes, only if the ports really keep them apart**: full ACS on both, set, read back, and checked at each claim and attach. "Full" is what row 4 says |
| 2 | A **lone** port without ACS: allowed today with no word said (2.4) | **Stays allowed, with a printed line** (6.4). It is the one place left where a card might reach a disk |
| 3 | Hot-plug capable slots | **As today**: refused unless named. This may cancel part of the gain of 4 |
| 4 | Must a shared port offer Upstream Forwarding, which Intel does not before the 500 series? | **No** (2026-12-25). SV, TB, RR and CR are required, UF is turned on where it is offered, and it is **required before two functions that both answer, or anything behind a switch, are ever handed out behind one port** (4.1); neither is today |

P3 needs no decision now. When its turn comes: is a machine with such ports at hand?

## 10. What is unverified

- That any real port redirects as it says. The kernel reads switches, not behaviour.
- That bus mastering off at a port stops requests *before* the peer comparison. The
  datasheet says how they are handled [2], not in what order.
- That ports of other makers and years have no registers in memory beyond their BARs.
- Where the ACS registers of the series after the 700 are. Those of the 300 and 400
  (one dword at `144h`, default `0fh`) and of the 600 and 700 (`224h` and `226h`,
  default `1fh`) were read in Intel's datasheets in the review [9]. A summary of one
  listing with ports `1c.0`, `1c.2`, `1c.4`, `1d.0` in groups of their own was seen,
  the listing not. That the 100 to 400 series offer no Upstream Forwarding is from the
  review.
- Why `00:1c.0` of the laptop lacks ACS; whether `00:1c.7`'s slot is hot-plug capable;
  whether `00:1c.0` takes "bus mastering off".
- All of 5.2. Everything marked "from memory". The current PCI Express text was not
  read, only the change of 2006; later versions add ACS controls, among them for a
  port's own memory **(from memory)**, which the kernel would write as zero.
- Every size.

## 11. Sources

Read 2026-12-25.

1. PCI-SIG, engineering change notice *Access Control Services*, 2006, sections 6.11.1
   to 6.11.5: <https://pdos.csail.mit.edu/~sbw/links/ECN_access_control_061011.pdf>.
2. Intel, 500 Series Chipset Family datasheet, volume 2, document 636174, chapter 12
   (root ports: the register list, command register, slot capabilities, 12.1.49 and
   12.1.50): <https://cdrdv2.intel.com/v1/dl/getContent/636174>.
3. Intel, VT-d Architecture Specification 4.0, section 3.17:
   <https://cdrdv2-public.intel.com/671081/vt-directed-io-spec.pdf>.
4. Linux 6.12, `drivers/iommu/iommu.c:1380-1560`, `drivers/pci/pci.c:3567-3665`, read to
   learn what it does; nothing is copied.
5. Linux 6.12, `drivers/pci/quirks.c`: 4641-4690 (AMD), 4766-4827 and 5210-5320 (Intel 5
   to 9 series), 4873-4954 (100, 200 series). The Intel documents it cites were not read.
6. A. Williamson, *IOMMU Groups, inside and out*, 2014:
   <https://vfio.blogspot.com/2014/08/iommu-groups-inside-and-out.html>.
7. Intel, 12th Generation Core datasheet, volume 2, ACS registers at `224h`, `226h` of a
   processor port (seen as a search summary):
   <https://edc.intel.com/content/www/us/en/design/publications/12th-generation-core-processor-datasheet-volume-2-of-2/>.
8. Groups of an X670E board, by a user:
   <https://forum.level1techs.com/t/gigabyte-x670e-aorus-master-iommu-groups-last-update-f34/193681>.
9. Read in the review of this branch, for the 100 and 200 series: Intel documents 332690
   and 332691 (100 series, erratum 23), the 200 series datasheet volume 1 and 335193
   (volume 2), 332995 (6th generation), 334658, 334659 and 334660-009 (7th generation,
   erratum 22); volume 2 of the 300 series datasheet, 620855 (400 series) and 680836
   (600 and 700 series); and Linux `drivers/pci/quirks.c`.
