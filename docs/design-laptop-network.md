# The laptop on the network

Status: proposal of 2026-12-24, written against `c349a61` (`master`). **Stages
L1 and L2 are built and pass in QEMU** (section 4.7); nothing has run on a real
card or on the laptop. The owner's decisions are in section 10. Sections 1 to
4.6 stand as proposed.

The question: how does the test laptop (Lenovo 21A9) get on a network?
`docs/design-network.md` 2.2 item 6 says that its wired Ethernet function
cannot be handed to a driver. This note looks for another way, and says whether
the drivers of FreeBSD or other systems could be used (section 7).

Claims about the code cite `file:line` at `c349a61`. Claims about hardware cite
the laptop's own report, as `iommu/tests/rule.rs:216-262` reproduces it, or a
source of section 12 as [n]. What was not checked is marked **(unverified)**.
Line counts of our own future code are estimates. Those of other systems were
counted.

## 1. Summary

- **A USB Ethernet adapter does not get round the rule.** Both USB controllers
  of the laptop are functions of multi-function devices, as its Ethernet is, and
  the same rule refuses them with the same reason (section 2). Nacre also has
  no USB code to build on: the matrix lines `x86-usb-*` *boot* from a USB stick
  that the firmware reads.
- **One route needs no change to any security rule**: a wired network card in
  an M.2 slot, behind a PCI Express root port. That is the shape the laptop's
  NVMe drive has, and the drive is handed out, confined. Whether it works for
  the empty slot is for one read-only report to say.
- **Recommendation**: an M.2 2280 module with the **Intel I210** and a new
  driver in Rust, `igb`, that serves the same frame ring as `vnet`. QEMU has a
  close relative of the chip (`-device igb`), so nearly all of it is built and
  tested before the laptop is touched. About 1 900 lines of code and 1 400 of
  tests.
- **Other systems' drivers** help as documentation: FreeBSD's and OpenBSD's
  drivers for this chip have licences that allow it. Running their C code in a
  confined program is possible, and pays only for Wi-Fi. No borrowed driver
  makes the built-in port or the USB controllers any easier to hand out: the
  rule refuses the *function*, whoever wrote its driver.
- **Fit the module and run the hardware report before writing anything for the
  laptop.** Two things can stop this route, the slot's place in the PCI tree and
  a check in the laptop's firmware, and both show in one boot.

## 2. What the laptop has

From its hardware report (revision b17d50e) and today's rule:

| Function | What | Rule says | Why |
|---|---|---|---|
| `00:1f.6` `8086:15f9` | wired Ethernet (I219) | refused | `MultiFunction`: beside eSPI, audio, SMBus and the SPI flash controller |
| `00:14.0` `8086:43ed` | USB controller of the chipset | refused | `MultiFunction`: beside shared SRAM and Wi-Fi |
| `00:0d.0` `8086:9a17` | USB controller of the USB-C port | refused | `MultiFunction`: beside the Thunderbolt controller `00:0d.2` |
| `00:14.3` `8086:43f0` | Wi-Fi | refused | `MultiFunction` |
| `00:07.0` `8086:9a2b` | Thunderbolt root port, buses 20 to 49 | what is behind it is refused | `BehindBridge`; also `HotPlug` if its slot says so |
| `0a:00.0` `17a0:9755` | card reader, behind `00:1c.7` | refused | `SharedPort` |
| `00:1c.0` `8086:43b8` | root port, nothing behind it | would be refused | `SharedPort` with `00:1c.7`; it has no ACS |
| `05:00.0` `1179:011a` | NVMe drive, behind `00:1d.0` | **handed out**, confined by unit 2 | alone behind a root port that is alone in its device |

The verdicts are asserted by a host test (`iommu/tests/rule.rs:264-300`). The
rule itself is `iommu/src/rule.rs:376-390` for `MultiFunction` and `:334-373`
for what is behind a root port. The machine has an IOMMU that the kernel
drives, so `trusted-dma=` does not apply (`docs/devices.md` 5), and should not.

The model's specification [1] adds, for the type and not for this one machine:

- **two M.2 2280 slots**, PCIe 3.0 x4, for drives. The report shows one drive,
  so nothing answers in the other slot. The user guide [2] calls them slot a
  (NVMe1) and slot b (NVMe0) and says that a single drive goes in slot b;
- Wi-Fi is an Intel AX201; the mobile-data card is an option;
- two USB 3.2 Gen 1 ports and one Thunderbolt 4 port.

## 3. The routes

Dropped, with the reason:

| Route | Why it fails |
|---|---|
| Built-in Wi-Fi (`00:14.3`) | Refused like the others, and then needs Intel's closed firmware image, an 802.11 stack and WPA: some 48 000 lines in OpenBSD (section 7) |
| Network adapter or dock on Thunderbolt | The port spans buses 20 to 49 and takes devices in and out; making the tunnel takes the controller `00:0d.2`, itself refused |
| Card in the mobile-data slot | The firmware accepts only authorised cards there [2]; if its port is `00:1c.0` **(unverified)**, that is `SharedPort` too |
| The firmware's own network driver | It exists only until the kernel leaves boot services; after that nobody drives the card |
| `trusted-dma=` | Only for machines without an IOMMU (owner, 2026-12-14); its holder would reach all of memory |
| Serial line over the management engine (`00:16.3`) | Refused as `MultiFunction`; not a frame interface |

Left, and compared in sections 4 to 6:

| | A. M.2 card | B. USB adapter | C. Built-in port |
|---|---|---|---|
| Change to a security rule | **none** | yes | yes, a worse one |
| To buy | an I210 module | an adapter | nothing |
| Missing code | one driver | controller driver, USB core, class driver | one driver |
| Lines, code + tests | 1 900 + 1 400 | 4 200 + 3 000, and the rule | 1 700 + 1 300, and the rule |
| Same chip in QEMU | close relative | controller yes, adapter only at 12 Mbit/s | no |
| The laptop must be opened | yes | no | no |

B and C are not proposed. They are described because the owner may prefer them
to opening the laptop, and because they are what is left if A fails.

## 4. Route A: a wired card in an M.2 slot

### 4.1 Which slot, and what may refuse it

The rule hands out an endpoint behind a root port if the port is alone in its
device, has one bus below it, has only that endpoint on the bus, and its slot
is not hot-plug (`iommu/src/rule.rs:334-373`). It does not ask what kind of
device the endpoint is. Kernel support is complete: context tables for such
buses (`rule::context_buses`), the port's isolation (`rule::isolate`), the
check again at the claim and the attach (`rule::unchanged`), and one message
interrupt, MSI-X or MSI (`pci/src/cap.rs:144-176`).

**Slot b, where the drive should be, is nearly certain.** Its port `00:1d.0` is
alone, has every ACS bit the kernel asks for, and lies under unit 2, which the
kernel drives. What is not known is whether its slot is hot-plug
(`docs/design-nvme.md` 12). A card there means that the drive is out.

**Slot a is not known.** The report shows one root port with nothing behind it,
`00:1c.0`, which may belong to slot a, to the mobile-data slot or to neither.
A port with nothing behind it may also be hidden by the firmware
**(unverified)**. The chipset's ports are numbered through devices 1c (ports 1 to 8), 1d (9 to 16) and 1b (17 to 24).
That table is the 700 series' [4]. The laptop's identifiers agree with it:
`43b8` is port 1 at `00:1c.0`, `43bf` port 8 at `00:1c.7`, `43b0` port 9 at
`00:1d.0` [3].

| Slot a's port | With a card in it |
|---|---|
| `00:1b.0`, or a processor port such as `00:06.0`, alone in its device | handed out |
| `00:1c.0` (port 1), beside the card reader's port | refused, `SharedPort`; the drive as before |
| `00:1d.4` (port 13) | refused, `SharedPort`, **and the drive with it**, since `00:1d.0` is then no longer alone |

The refusals harm nothing: in the last case the drive is refused to Nacre, not to
Windows. They would mean slot b for the card.

**The firmware may object.** The laptop's maintenance manual [5] lists error
1802, "Unauthorized network card is plugged in - Turn off and remove the network
card". On ThinkPads this check is known for wireless cards. Whether it looks at
a wired card in a drive slot is **(unverified)**; no report either way was
found. The cure is to take the card out. It costs the price of the module.

### 4.2 Which chip

| Chip | As an M.2 2280 module | In QEMU 11.2 | Verdict |
|---|---|---|---|
| **Intel I210** (`8086:1533`) | yes, key B+M, PCIe x1 [6] | `igb`: the 82576 (`8086:10c9`), same family; Linux drives both with one driver [7] | **take this** |
| Intel 82574L (`8086:10d3`) | none found; needs an adapter to a full-size card | `e1000e`: exactly this chip | second choice, for its test |
| Intel I225, I226 | yes (I225 seen) | none | no way to test before the laptop |
| Realtek RTL8111, RTL8125 | common **(unverified)** | none (`rtl8139` is another design) | the same |

The I210 has a public datasheet with every register [8]. It says what the driver
needs:

- receive buffers may start at any even address, so a frame can go to
  `offset + 12`, where the stack expects it (4.3);
- with long packets off (`RCTL.LPE` = 0) the chip drops a frame of more than
  1 518 bytes untagged, 1 522 with one tag and 1 526 with two, so nothing it
  accepts overruns a 2 048-byte buffer that is filled from byte 12;
- registers in the memory BAR (128 KiB, more if the card's flash is shown
  there), and the MSI-X table in a BAR of its own, 16 KiB. The driver is given
  the first only, so it cannot change where its interrupt goes;
- the kernel prefers MSI-X (`pci/src/cap.rs:153`), so the driver must set
  `GPIE.Multiple_MSIX`: without it the chip is in its MSI mode.

The module must be a programmed one, with the identifier `1533` and a MAC
address. `1531` is a part with blank flash.

### 4.3 How it plugs into `net`

`net` drives no virtio device. It knows the ring of `user/src/link.rs:216`:
`ATTACH`, `RX_POST`, `TX`, `RX_DONE`, `TX_DONE`, `LINK`, `GONE`, 256 buffers of
2 048 bytes each way, and a frame that starts 12 bytes into its buffer
(`user/src/bin/net.rs:74`, `:908`). **The interface stays as it is**, and with
it the stack, the grants, the shell's commands and the restart protocol. The 12
bytes are virtio's header. `igb` receives past them and, on transmit, checks
that they are zero, as `vnet` does, and sends from byte 12.

| Exists | Where | For `igb` |
|---|---|---|
| Serving a stack: `ATTACH`, doorbell, sleep, unmap notice, refusals | `user/src/bin/vnet.rs:1360-1478` | moved to a shared module, not copied |
| Backlog, interrupt storm, reset, attach and stall limits | `virtio/src/net.rs:537-769` | used as they are; they know no virtio register |
| Buffer ownership and checks of what the device says | `virtio/src/net.rs:190-222`, `:286-410` | written again: the I210 completes in ring order with a bit in the descriptor, and names no buffer |
| Four DMA windows, transmit pool read-only to the device | `docs/design-network.md` 4.3 | the same |
| Supervision, restart and rewire of driver and stack | `user/src/bin/root/netsup.rs:42-53`, `docs/restart-w1.md` | the same; the hand-over words differ |

Missing:

- the choice of the function. `root` looks for virtio only
  (`user/src/bin/root.rs:1452`) and reads its four regions (`:1462-1492`). For
  an I210 it looks for the identifier, takes the memory BAR and passes no
  regions;
- the driver: stop bus requests and reset (`CTRL`), semaphore with the chip's
  firmware, MAC address, two descriptor rings, link state, one interrupt;
- a kernel feature for an image with `igb` in place of `vnet`.

### 4.4 Isolation

| | |
|---|---|
| The card reaches | the four windows of its DMA space and nothing else, by unit 2 |
| Trusted for memory safety | the kernel and unit 2; the root port's ACS against a forged requester identifier |
| Not trusted | the card, its firmware, `igb`, `net`, the network |
| A hostile `igb` can | drop, change and invent frames, as the network can. It can also write, and in part erase, the card's own flash, through registers in the 128 KiB it is given (below) |
| Rules changed | none |

The last weakness lasts across boots: a changed card stays changed. Under Nacre
it is still confined by the IOMMU; under Windows only as far as Windows confines
it. Handing over only the registers, and no flash BAR, does not close it,
because the chips put their flash and EEPROM controls among the registers:

- **I210** (datasheet 3.3, 8.4): `EEC` 0x12010, `EEWR` 0x12018, `FLA` 0x1201C
  and the burst registers `FLSWCTL` to `FLSWCNT`, 0x12048 to 0x12050. In the
  chip's secure mode a host cannot write the first 8 KB through the burst
  registers, the protected areas of the shadow RAM, the secure firmware area,
  or erase the whole device; it can still write and erase sectors elsewhere in
  the flash, the option ROM's among them, and change the words that are not
  protected. A card with no flash, a blank one or security strapped off is in
  non-secure mode, where everything is open, bit-banging through `FLA`
  included. A card without flash keeps its settings in one-time memory, whose
  registers (from 0x12120) are in the range too.
- **82576** (datasheet 3.3, 8.4): `EEC` 0x10, `FLA` 0x1C. Writing the flash by
  bit-banging through `FLA` is not stopped by the write-enable bits of `EEC`,
  so the whole flash can be rewritten or erased. The EEPROM can be rewritten
  through `EEC` except the areas its own protection covers, if that is turned
  on.

`igb` as written touches none of these. Closing it against a hostile `igb`
needs `root` or the kernel between the driver and those registers, at the
granularity of a page (on the 82576 they share the first page with `CTRL`, so
pages do not do it there); none of that is designed. Handing over only the
first 128 KiB of a BAR that also shows the flash (`DEVICE_MEMORY` accepts only
a whole BAR, `docs/iommu.md` 12.2) keeps the memory-mapped window away, no
more. Both are the owner's to decide.

### 4.5 Speed

The chip and the line are 1 Gbit/s: at most about 949 Mbit/s of TCP payload with
frames of 1 518 bytes. PCIe x1 at 2.5 GT/s carries 2 Gbit/s each way before its
own overhead and is not the limit. Nacre's stack probably is, and has never been
measured on hardware (`docs/design-network.md` 13). 256 buffers hold 3 ms of
full-size frames at line rate, so a stack that sleeps for its 2 ms tick
(`user/src/bin/net.rs:92`) has little to spare. No figure is promised.

### 4.6 Tests without the laptop

QEMU 11.2.0 on this Mac accepts `igb` behind a `pcie-root-port` at `00:1d.0`
with `intel-iommu` (tried, without booting a guest). That is the laptop's shape.
New matrix lines:

| Line | Checks |
|---|---|
| `x86-igb-rootport` | handed out `CONFINED`; DHCP, ping, UDP, TCP echo; every frame of the capture checked, as `x86-net-tcp-q35` does |
| `x86-igb-restart` | the driver ended and started again under a client |
| `x86-igb-rxonly` | the build of stage L3: the capture holds **no** frame from the guest |
| `x86-igb-shared` | the card behind a port that shares its device: refused, nothing claimed |

Host tests with a fake register file and a hostile descriptor writer (lengths,
bits set early, completions out of order), and a fuzz target like `vnet_used`.

QEMU cannot show: the I210's differences from the 82576 (its internal PHY, its
flash, its 4 queues each way), link negotiation, real interrupts and real loss.
QEMU's `igb` also marks parts of its legacy descriptors as unfinished [9], so the
driver uses the advanced ones, which both have.

### 4.7 What is built (stages L1 and L2)

| What | Where |
|---|---|
| Serving a stack, shared by both drivers (L1, a move with no change of behaviour) | `user/src/netserve.rs`, `user/src/window.rs` |
| The logic: registers, rings, checks, stop and start | `igb/` (`nacre-igb`) |
| The program | `user/src/bin/igb.rs` |
| Hand-over, and supervision under the driver's name | `user/src/bin/root.rs` (`claim_igb`), `root/netsup.rs` |
| The kernel | feature `igb`, x86-64 only, with `net-service` (or `net-dhcp`, `net-tcp`, `net-restart-test`), and refused with `scale`, `block` and the NVMe sticks; no image embeds another program list, `root` itself is changed in all |
| Tests | the crate's host tests, fuzz targets and QEMU test; matrix lines `x86-igb-rootport`, `-restart`, `-shared` |

`x86-igb-rxonly` of 4.6 is stage L3's and is not built. No rule, kernel call or
message between the driver and `net` changed.

The hand-over: `root` takes the function by its identifiers (`8086:1533` or
`10c9`; a blank `1531` is refused) and refuses it unless the kernel marks it
confined. It hands over BAR 0 only if that is exactly the 128 KiB of registers.
A card that shows its flash there is refused with the BAR's size (what the
registers themselves reach is in 4.4); to hand over
its first 128 KiB, `DEVICE_MEMORY` would have to accept a part of a BAR
(`docs/iommu.md` 12.2), which is still the owner's to decide.

What differs from `vnet`:

- The card is stopped and reset before it is given a window, and the driver
  looks that it is stopped before it attaches the DMA space. A card that does
  not stop ends the program.
- The card is brought up at each `ATTACH` and stopped at the end of each round.
- The answer to `ATTACH` waits, at most 3 s, for the link. Negotiation takes
  time (about half a second in QEMU), and without the wait a command typed just
  after a start, or a restart, would be told that the cable is out. With a
  cable that is out each `ATTACH` takes 3 s longer, and the commands then say
  so at once, as before. After a restart of the driver, a link slower than 3 s
  is told to `net` as down and then up, and DHCP starts again. After a restart of the card inside a round a
  link that is down is likewise not reported for 3 s. A link that goes down
  otherwise is reported at once. The time limits of `net` and `root` for
  `ATTACH` (30 s at a start, 8 s after a restart, 10 s and 15 s in `root`) leave
  room for this and for the half second each that stop and start may take; none
  was changed.
- While the link is down nothing is given to the card to send; the frame's
  buffer goes back to the stack at once. If the link drops while the card holds
  frames, the driver stops and starts the card and gives their buffers back,
  so that they are not sent later, maybe on another network.
- A kernel with the service is needed: `igb` has no self-test of its own.
- In the test kernels (with `netcheck`, without the restart test's options) the
  driver stops and starts the card once, under the first frame the stack
  sends, with the software semaphore taken between the two. It exists so that
  QEMU runs that path at all; a kernel with only a network card (the former `shell-net`) never does it.

Unverified:

- Everything on a real chip: the I210's paths are written from its datasheet
  and QEMU has only the 82576. That copper negotiates within 3 s is assumed;
  if not, a command in the gap still says that the cable is out.
- A card whose BAR shows its flash, and the refusal of it.
- Older QEMU than 11.2 for the matrix lines.
- What the lines cannot show: that nothing is posted while the link is down
  except through the driver's own count (QEMU drops such frames without a
  trace), the semaphore against real firmware, and a link that drops while the
  card holds frames (QEMU never holds one, so that restart has not run).

## 5. Route B: a USB Ethernet adapter

**The rule first.** `00:14.0` is refused as one function of a device whose other
functions are shared SRAM and Wi-Fi. `00:0d.0` is refused beside the
Thunderbolt controller. Neither has reserved memory: the only region of the
laptop's table is the graphics' (`iommu/tests/rule.rs:259`).

What would be needed: a third shape in the rule, "one function of a root-bus
device under a driven unit, all of whose other functions are never handed out
and have memory decoding and bus mastering turned off". What it would weaken:

- Today's rule is a proof about paths. The new shape rests on what the vendor
  says. The VT-d specification requires that a peer request that goes *through
  the root complex* is decoded only after translation [10]. It does not say
  that functions of one device have no shorter way to each other.
- Linux does not treat them as separate either. It excepts Intel's integrated
  endpoints only if they have a PCI Express capability of that type [7]. On a
  desktop board with the same controller, a user's listing shows `8086:43ed` and
  the shared SRAM in one group [11]. Linux gives such a group to one owner.
- Turning off the shared SRAM may disturb the chipset's firmware
  **(unverified)**.

**The adapters.** Three kinds matter: CDC-ECM sends one frame a transfer;
CDC-NCM packs several; a vendor protocol needs a driver for each chip.

| Chip | Standard class | Where |
|---|---|---|
| ASIX **AX88179A** (1 Gbit/s) | CDC-NCM | two configurations: the vendor's, and "CDC-ECM/NCM" [12]. NCM is active by default, by the text of a Linux patch [13] |
| Realtek RTL8156 (2.5 Gbit/s) | CDC-NCM and CDC-ECM | three: 1 vendor, 2 NCM, 3 ECM, from a user's descriptor dump [14] |
| Realtek RTL8153 (1 Gbit/s) | CDC-ECM | beside a vendor configuration. Linux has a CDC entry for it, and picks the vendor mode when it can; the number varies [7] |
| ASIX AX88179, without the A | none found | vendor protocol |

An adapter that starts in its vendor configuration needs only the standard
request `SET_CONFIGURATION` to change. The chip of choice would be the AX88179A.

**The code.** There is none. The kernel writes its report files through the
firmware's file system (`kernel/src/arch/x86_64/usbfile.rs`), before boot
services end; `docs/hardware.md` says there is no USB keyboard driver. Missing:

| Part | Lines, code + tests |
|---|---|
| xHCI controller: rings, contexts, events, ports, reset | 2 000 + 1 300 |
| USB core: enumeration, descriptors (hostile input), hubs | 1 100 + 900 |
| CDC-NCM and ECM, onto the ring of 4.3 | 700 + 600 |
| Hand-over, a second interface between controller and class drivers | 400 + 200 |

**Isolation.** An adapter cannot reach memory: only the controller can, and it
would be confined to its windows. But whoever drives the controller sees *every*
device on it, such as a keyboard, a camera or the boot stick. That driver joins
the trusted base of all of them. A class driver in its own program would hold
only its own adapter's endpoints. The rule's new assumption joins the base too.

**Speed.** 5 Gbit/s on the laptop's USB ports, so the adapter's 1 Gbit/s is the
limit with NCM. ECM costs a transfer for each frame.

**Tests.** `qemu-xhci` and `usb-net` exist. `usb-net` offers RNDIS and CDC-ECM,
no NCM, with 64-byte packets [9], and attaches at 12 Mbit/s (seen here with
`info usb`). So NCM, high speeds and any real chip would be tested only on the
host against recorded bytes, and on the laptop.

**A first run** needs the adapter and a stick with a new controller driver. It
touches every device on that controller, the stick included.

**What speaks for it anyway**: a USB stack would also give Nacre USB keyboards
and storage, on any PC. That is a reason to build one for its own sake, after
its rule is decided, and not as the way to get this laptop on the network.

## 6. Route C: the built-in port

The same kind of exception as B, on a worse device. The neighbours of `00:1f.6`
are the eSPI bridge, SMBus and the **SPI flash controller**, which leads to the
firmware's own storage. They cannot simply be turned off: the machine uses them.
If a function can reach a neighbour directly, a hostile network driver could aim
the port at the flash controller's registers.

Linux has an exception by name for two older I219 parts (`15b7`, `15b8`), and
in version 6.12 none for the laptop's `15f9` [7]. A Nacre exception would rest on
nothing written.

It also needs a driver for a part that QEMU does not have. Nothing must be
bought. Its speed would be that of route A. A first run would touch the port
that Windows uses. **Not recommended, however small the driver.**

## 7. Could FreeBSD's or other systems' drivers be used?

Yes as documentation, now. Yes as running code, in a confined program of its
own, at a cost that only Wi-Fi repays. **Neither solves the isolation problem of
the built-in port, the USB controllers or the built-in Wi-Fi.** The rule refuses
the function because of its neighbours, before any driver runs.

### 7.1 Licences

Nacre is Apache-2.0 (`LICENSE`). It has no third-party runtime code
(`docs/design-network.md` 5.1), and every crate but the kernel's listed places
forbids `unsafe` (`ARCHITECTURE.md` 14).

| Source | Licence, read in its files | Can it go into this repository? |
|---|---|---|
| FreeBSD `e1000` (covers the I210) | BSD, 2 and 3 clauses, much of it Intel's own [15] | yes, with its notices |
| OpenBSD `em`, `xhci`, `iwx` | BSD and ISC [16] | yes, with their notices |
| FreeBSD `cdce` | BSD, **4 clauses** (advertising) [15] | avoid; not needed |
| FreeBSD's `iwlwifi`, from Linux | "GPL-2.0 OR BSD-3-Clause" in the file read [15] | yes, under BSD |
| FreeBSD LinuxKPI, its 802.11 part | BSD [15] | yes |
| Linux in general, `mac80211` | GPL-2.0 only [7] | no; also not translated |
| Genode's own code, `lx_kit` and `lx_emul` | AGPLv3 with a linking exception; the drivers are Linux's, GPL [17] | no; at most a separate program with its own licence |
| Intel's Wi-Fi firmware | OpenBSD's manual: "not free because Intel refuses to grant distribution rights without contractual obligations" [16] | no; the owner would fetch it |

Rust written while following a C driver line by line is a translation, and keeps
that driver's notice. Rust written from the datasheet, with a driver read to
learn the order of steps and the chip's faults, should still name it. This is
our reading, not legal advice.

### 7.2 (a) Read it, write ours in Rust

For the I210 this is the plan of section 8. The datasheet is the first source.
FreeBSD's `e1000_i210.c` (829 lines) and `igb_txrx.c` (572), and OpenBSD's `em`,
show what the datasheet does not stress: the order of the reset, the flash and
PHY semaphores, workarounds. FreeBSD's directory has 43 500 lines because it
covers some twenty years of chips, and offloads we do not use.

Isolation, tests and `forbid(unsafe_code)` stay as section 4 has them. Upkeep is
a look at those drivers' histories when something fails.

### 7.3 (b) Run the C driver in its own program

The driver would be one more program: it holds one function, its BAR, one DMA
space and one notification, and speaks the ring of 4.3. **It stays confined by
the IOMMU exactly as `igb` would.** Its memory errors are its own: a C driver
taken over by the network can do what a hostile `igb` can (4.4), and no more.
What suffers is the chance that it *is* taken over, and the rule that code
outside the kernel has no `unsafe`.

What such a program needs, and what we have:

| The driver expects | Nacre has | The shim adds |
|---|---|---|
| A C compiler and library | none; the build is Rust only | a freestanding C toolchain in the build and CI; string, print and sort functions |
| Memory for the device (`bus_dma`) | windows of up to 512 pages, 64 a space | an allocator over a few windows, with device addresses, scatter lists and alignment |
| Interrupts | one message a function, as a notification | a thread that turns it into the handler's call |
| Locks, sleeps, wake-ups | `user/src/sync.rs`, notifications | mutexes, condition waits, task queues; simplest with all driver code on one thread |
| Timers | the clock and waits with a deadline | callouts |
| `malloc` in the kernel's kinds | `user/src/heap.rs` | a thin layer |
| PCI configuration space | the kernel keeps it; a program sees `PCI_INFO` | a pretend configuration space, and changes to drivers that write it |
| `mbuf` or `skb`, and `ifnet` or `iflib` | the ring's buffers | the whole packet layer: the largest part for a wired driver |
| Firmware files | no driver loads one; the file service exists | a read of one named file |
| 802.11, WPA | nothing | the system's own stack, taken along |

By source:

| Source | What it brings | Unsafe C taken in | Upkeep, tests |
|---|---|---|---|
| **FreeBSD** native | `e1000` on `iflib` (7 175 lines more). Its USB stack is already built outside the kernel for the boot loader, over a shim of about 2 200 lines (`stand/kshim`) [15]: the best model for USB | wired: about 51 000 lines | follow its releases; QEMU `igb` |
| **OpenBSD** | small, plain drivers with few layers: `em` 16 300 lines, `xhci` 3 400, `iwx` with its registers 21 900, `net80211` 26 100 [16] | Wi-Fi: about 48 000 lines | our own shim; its internal interfaces promise nothing |
| **NetBSD rump kernels** | the shim is *designed*: hypercalls (`rumpuser`) and a PCI list (configuration space, interrupts, DMA memory) [18]. PCI drivers ran on Xen this way in 2013 | the driver and a good part of a kernel | the parts are in NetBSD's tree; the projects that ran them outside it were last pushed to in 2019 and 2020 |
| **FreeBSD's LinuxKPI** | Linux drivers unchanged, `iwlwifi` above all | `iwlwifi` about 88 000 lines, LinuxKPI 26 000, `net80211` 60 000, **and** the FreeBSD kernel interfaces LinuxKPI itself stands on | tracks Linux closely; the most code of all |
| **Genode's DDE Linux** | the widest set of devices, `iwlwifi` with `mac80211` and `wpa_supplicant` in one user program [17]: proof that the design works on a microkernel | Linux subsystems, and Genode's interfaces | follows Linux; licence as above |

QEMU has no Intel Wi-Fi card, so a borrowed Wi-Fi driver could be tested only on
the laptop. Its 802.11 stack and shim could be tested on the host.

### 7.4 Where borrowing pays

| Device class | Better | Why |
|---|---|---|
| I210 and its kind | **ours** | About 1 200 lines without offloads, against a shim with a packet layer of 2 000 to 3 000 lines **(estimate)** and 16 000 to 51 000 lines of C |
| USB CDC-NCM and ECM | **ours**, clearly | A public standard and a few hundred lines. FreeBSD's `cdce` is 1 746 lines, most of it glue |
| USB controller and core | ours, with OpenBSD's `xhci` beside the specification | One controller interface for all PCs, and it parses hostile descriptors: Rust's best case |
| USB adapters with a vendor protocol | ours, or buy another adapter | OpenBSD's Realtek driver is 3 700 lines; an adapter with a standard class costs less than either |
| **Wi-Fi** | **borrow** | The chip's interface is known only from drivers, changes with each firmware file, and drags in a stack. Writing 48 000 lines again is not realistic |

For Wi-Fi the candidate is **OpenBSD's `iwx` with its `net80211`**. It lists the
laptop's `8086:43f0` by name, does WPA2 with a shared key without a second
program, and is the smallest of the choices [16]. An order of size: 3 000 to
5 000 lines of shim, months and not weeks for people **(estimate)**.

It would still need a function that can be handed out. The built-in one is not.
The same driver supports plug-in AX200 and AX210 cards [16]; such a card behind a
lone root port would pass the rule as the I210 does. But a wireless card is just
what error 1802 is known for, and the drive slots have the wrong key for it. So
Wi-Fi is a project for later, on hardware chosen for it.

**The recommendation does not change.** Borrowing moves no route past the rule,
and for the one that passes it is more work than writing our own.

## 8. Recommendation

**Route A, with an I210 module and our own driver in Rust**, written from Intel's
datasheet with FreeBSD's and OpenBSD's drivers open beside it. It is the one
route in which the rule stays as it is and the card is confined as the drive is.
It is also the smallest, and QEMU can test it in the laptop's own PCI shape.

| Stage | What | Lines | Proven by |
|---|---|---|---|
| L0 | The owner fits the module; the existing hardware report runs once (section 9) | 0 | the module's line says `may be handed out: confined by unit 2` |
| L1 (built) | Split `vnet`: the part that serves a stack becomes a shared module. No change in behaviour | 150 + 50 (700 moved) | every `x86-net-*` and `x86-vnet-*` line as before |
| L2 (built) | Crate `nacre-igb` (registers, rings, checks, no `unsafe`) and program `igb`; hand-over in `root`; the lines of 4.6 | 1 200 + 1 000 | host tests, fuzzing, QEMU |
| L3 | Receive-only stick: a build in which no transmit descriptor can be made. Writes link state, counts and faults | 350 + 200 | QEMU's capture is empty; then the laptop's report |
| L4 | `full` (then `shell-net` with `igb`): DHCP, `ping`, `lookup`, `fetch` on the laptop | 100 + 100 | QEMU, then the laptop |
| L5 | Measurements: throughput, loss, interrupts, against section 4.5 | 100 + 50 | a report from the laptop |

L1 and L2 do not depend on L0 and may start at once. They are worth having if
L0 fails, too: `igb` serves any PC with such a card. L3 and L4 wait for L0.

If L0 fails in slot a, try slot b with the drive out. If the firmware refuses
the card in both, stop: the choice is then question 5 of section 10.

## 9. The first laptop runs

**L0 needs** the module, a screwdriver and the hardware report stick of
`docs/laptop-measurements.md`, which exists. Before that: Windows shut down
fully, a backup, and the BitLocker recovery key at hand. A new card can change
what the firmware measures at boot, and then Windows may ask for the key
**(unverified for this laptop)**. The user guide [2] has the steps: turn off the
built-in battery in the firmware setup, unplug, remove the base cover. Whether
the cover closes over the module's cable is **(unverified)**.

**L0 touches** nothing but the stick: the report reads configuration space and
writes one file. No network cable is needed. Read in it:

1. the module: `8086:1533`, class `02 00 00`, and its verdict;
2. its root port, and whether the drive's verdict is still what it was;
3. if refused, the reason: `SharedPort` (use slot b) or `HotPlug` (the boot
   option `hot-plug-ports=` exists for that; naming a port is the owner's to do,
   `docs/design-nvme.md` 9 item 7).

**L3 needs** two boots, as the NVMe report did, and a cable to a second computer
or a lone switch. It touches the card's registers and the firmware variables
that carry the report to the second boot. The image holds no `nvme` driver, so
Nacre does not touch the drive. It sends no frame; the link itself comes up,
which the other end sees. The report counts frames by kind. It holds **no MAC
address and no frame contents**, its own included, so that it can be committed.

**L4** is the first run that sends anything, and the first on a real network.

## 10. Decisions for the owner

1. **May the laptop be opened, and a card put in a drive slot?** Everything here
   rests on it. *Recommend:* yes, slot a first, the drive left where it is.
2. **Which card?** *Recommend:* an M.2 **2280** module, key **B+M** or **M**,
   PCIe x1, with the **Intel I210** (the copper part, `8086:1533`), one RJ45
   port, a programmed MAC address, and the right to return it if the firmware
   refuses it. Not an I225 or I226, not a Realtek, not a USB adapter.
3. **If only slot b works: may the drive come out for the tests?** It would
   also put the Windows drive out of Nacre's reach. But the user guide advises
   against frequent changes of a drive. *Recommend:* yes, for a few sessions,
   after a backup.
4. **Which network first?** *Recommend:* L3 and the first run of L4 on a cable
   to a second computer or a lone switch; the home network after a clean run.
5. **If the firmware refuses the card: may the rule get the shape of section 5
   for the USB controller?** This weakens a security rule, so it is only a
   question. *Recommend:* no. Use another PC with a free PCIe slot for network
   tests. If USB is wanted for its own sake, it gets its own note, with the rule
   reviewed first.
6. **Is the built-in port closed for good?** *Recommend:* yes, until Intel
   documents that the functions of `00:1f` cannot reach each other.
7. **May C code from another system ever run in a Nacre program?** It would be
   the first third-party code and the first C in the tree. *Recommend:* not for
   wired or USB devices. For Wi-Fi yes in principle, in a program of its own,
   confined, outside the default build, and only after its own note.

## 11. What is unverified

- Everything about slot a: its root port, whether it is hot-plug, whether it
  works at all on this machine. That the drive is in slot b.
- Whether the firmware's check for network cards looks at the drive slots.
- That a given I210 module fits in height and cable, and whether it shows its
  flash in the BAR.
- The chipset's port table for the 500 series itself.
- That a bought AX88179A starts in NCM: that is one patch's text.
- That functions `00:14.x` or `00:1f.x` can or cannot reach each other. No
  source settles it, and the rule therefore refuses.
- That every file of a borrowed driver has the licence of the files read. Each
  would be checked before use. Intel's own firmware licence was not read.
- Every estimate of lines and effort. No code was written, no foreign driver was
  compiled, and nothing ran on the laptop.

## 12. Sources

Read 2026-12-24.

1. Lenovo PSREF, ThinkPad P15v Gen 2, May 22 2023: `psrefstuff.lenovo.com`,
   `ThinkPad_P15v_Gen_2_Spec.pdf`. Lenovo's support pages give 21A9 and 21AA as
   its types.
2. Lenovo, P15v Gen 2 and T15p Gen 2 User Guide, "Wireless WAN card" and "M.2
   solid-state drive": `download.lenovo.com`, `p15v_t15p_gen2_ug_en.pdf`.
3. The PCI ID list, `github.com/pciutils/pciids`, vendor 8086.
4. Intel 700 Series Chipset Family datasheet, volume 1, "Device and Revision
   ID": `edc.intel.com`.
5. Lenovo, P15v Gen 2 and T15p Gen 2 Hardware Maintenance Manual, error 1802:
   `download.lenovo.com`, `p15v_t15p_gen2_hmm_en.pdf`.
6. That such modules exist: a web search's summaries of product pages (for
   example Delock 62751). The pages themselves were not read.
7. Linux 6.12: `drivers/net/ethernet/intel/igb/igb_main.c` (device table),
   `drivers/pci/quirks.c:4972-5088`, `drivers/pci/pci.c:3604-3665`,
   `drivers/iommu/iommu.c:1388-1411`, `drivers/net/usb/r8152.c:10102`,
   `drivers/net/usb/cdc_ether.c:772`, `net/mac80211/main.c` (licence line).
8. Intel Ethernet Controller I210 Datasheet: 7.1 (length filter, 7.1.4.2.1
   receive descriptors), 7.3.1 and 7.3.3.6 (interrupt modes), 8.1 (memory map).
   Read from a mirror (`ipng.ch`), not from Intel.
9. QEMU 10.0 source (the Mac runs 11.2.0): `hw/net/igb.c`,
   `hw/net/igb_core.c:243-280`, `:641-643`, `hw/usb/dev-network.c`.
10. Intel VT-d Architecture Specification, revision 5.20, D51397-019, 3.17
    "Root-Complex Peer to Peer Considerations".
11. A user's IOMMU listing of an ASRock Z590 board, `forums.unraid.net`, topic
    154130.
12. ASIX AX88179A datasheet, 2021, section 4: "2 USB Configuration, 1 for
    AX88179A proprietary driver, 1 for CDC-ECM/NCM".
13. LWN, article 1080720: the text of a Linux patch series for AX179A chips.
14. Linux kernel mailing list, August 2020, "Help with Realtek RTL8156 USB 2.5G
    NIC": the descriptors of an adapter `:8156`.
15. FreeBSD `releng/14.2`, `github.com/freebsd/freebsd-src`: `sys/dev/e1000`,
    `sys/net/iflib.c`, `sys/dev/usb/net/if_cdce.c`, `stand/kshim`,
    `sys/contrib/dev/iwlwifi` (`iwl-drv.c` for the licence),
    `sys/compat/linuxkpi/common/src` (`linux_80211.c`), `sys/net80211`.
16. OpenBSD `master`, `github.com/openbsd/src`: `sys/dev/pci/if_em.c`,
    `if_em_hw.c`, `if_iwx.c`, `if_iwxreg.h`, `pcidevs`, `sys/dev/usb/xhci.c`,
    `if_ure.c`, `sys/net80211`, and the manual page `iwx(4)`.
17. Genode `master`, `github.com/genodelabs/genode`: `LICENSE`,
    `repos/dde_linux/README`.
18. NetBSD: manual pages `rumpkernel(7)` and `rumpuser(3)`, and the blog post
    "PCI driver support for rump kernels on Xen" (by search summary);
    `sys/rump/dev/lib/libpci/pci_user.h` (read). Last pushes of
    `github.com/rumpkernel/pci-userspace` (2019-11) and `rumprun` (2020-05).
