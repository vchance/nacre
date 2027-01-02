# USB in user space

Status: **proposal** of 2026-12-25, written against `fca17b6` (`master`). The owner approved stages U0 to U8
with the recommended decisions of section 13. Of these U1 is built (`usb/`); what building it changed here is in
sections 4.2, 5, 7.4, 8.1 and 14. U4, the program, is in section 4.3. U8 is in 7.5 and 7.6:
`usbfat` writes a report to a stick. On 2026-12-26 a real controller was driven and a real stick read for
the first time, on the laptop: 10.6. On 2026-12-27 a report was written to that stick: 10.7.

The goal: a USB stack made of user programs, an xHCI controller driver first, built and tested in QEMU, that can
later serve sticks, keyboards and network adapters on real PCs.

Claims about the code cite `file:line` at `fca17b6`. "xHCI 4.22.1" is a section of the specification [1]. What
was not checked against a document, a source or a machine is marked **(unverified)**.

## 1. Summary

**Recommendation: build it, in eleven small stages in QEMU, sticks first. Do not count on it for the laptop's
reports soon.**

- **One controller program and one program for each class.** `xhci` holds the controller, finds the devices and
  runs the hubs. `usbdisk`, `usbkbd` and `usbnet` hold no device and no DMA space. Each gets a session to one
  interface of one device, and nothing else (section 3).
- **No kernel ABI change, and no change to the hand-out rule, for QEMU.** The existing calls are enough. Above
  the class drivers the existing interfaces stay: the block session, the frame ring, the console.
- **Sticks are served without asking. Keyboards and network adapters only when the owner names the port.** A
  stick that turns into a keyboard types nothing (section 5).
- **Order:** list devices, read a stick, removal and restart, write files, keyboard, Ethernet (section 7).
- **The laptop needs other work first.** Its USB controllers are refused by today's rule. The shared-groups note
  [2] would allow them, but it is not decided, and as written it also refuses storage drivers there. Until both
  are settled, a report on the laptop still goes through the firmware's variables (section 10).
- **Our own code**, with OpenBSD's driver as companion reading (section 11).
- **Size:** about 7 400 lines of code and 6 100 of tests for all stages; the first useful one (a stick that can
  be read) is reached after about 7 600 of the two together (section 12).

## 2. What xHCI requires

### 2.1 Registers

All in one memory BAR. The first group gives the offsets of the others.

| Group | What the driver uses | Section |
|---|---|---|
| Capability | `CAPLENGTH`; `HCSPARAMS1` (slots, interrupters, ports); `HCSPARAMS2` (scratchpads, event ring segments); `HCCPARAMS1` (64-bit addresses, context size, extended capabilities); `DBOFF`, `RTSOFF` | 5.3 |
| Operational | `USBCMD`, `USBSTS`, `PAGESIZE`, `CRCR`, `DCBAAP`, `CONFIG`, one `PORTSC` for each port | 5.4 |
| Runtime, doorbells | Interrupter 0: `IMAN`, `IMOD`, `ERSTSZ`, `ERSTBA`, `ERDP`. One doorbell for each slot; number 0 is the command ring | 5.5, 5.6 |
| Extended capabilities | A list. Two matter: Legacy Support (7.1), Supported Protocol (7.2) | 7 |

Every offset comes from the device. The crate checks each against the BAR's length once, before the first use.

### 2.2 Taking the controller over and starting it

1. **Hand-off from firmware** (4.22.1, 7.1). If the Legacy Support capability exists: set "OS owned", wait until
   "BIOS owned" is 0, at most 1 s. Then clear the SMI enables in `USBLEGCTLSTS` and its write-one-to-clear
   status bits. OpenBSD waits up to 5 s and then goes on [5]. We wait 5 s, then take the bit and say so.
2. **Halt**: clear Run/Stop, wait for `HCHalted`: at most 16 ms (5.4.1).
3. **Reset**: `HCRST`, only when halted. No other write until it reads 0 and `CNR` (not ready) is 0 (4.2,
   5.4.1). EDK II waits 1 ms before the first read for some controllers [7].
4. **Memory**: device context array, scratchpads, command ring, event ring and its segment table. Then `CONFIG`,
   `DCBAAP`, `CRCR`, interrupter 0 (4.2).
5. **Run**, then look at every port once. The specification promises an event for a device that was plugged in
   earlier (4.19.4); QEMU sends none (8.1).

Steps 1 to 3 are done with bus mastering off: the kernel keeps it off until `DMA_ATTACH` (`docs/iommu.md` 12.2).
So nothing that firmware left in the controller can reach memory. This is the order `igb` has.

### 2.3 Rings, contexts, commands

- **A TRB is 16 bytes.** A cycle bit says who owns it. A link TRB closes the ring (4.9).
- **Three kinds of ring** (4.9.2 to 4.9.4): one command ring; one event ring, with a segment table; one transfer
  ring for each endpoint in use.
- **Alignment** (Table 6-1): ring segments are at most 64 KiB and may not cross a 64 KiB line. Contexts may not
  cross a page. A TRB's data may not cross 64 KiB either, so longer transfers are chained (6.4.1).
- **Contexts** are 32 or 64 bytes, as `HCCPARAMS1.CSZ` says (6.2). The crate takes the size as a value from the
  first line on. QEMU only ever shows 32.
- **Scratchpads** (4.20): 0 to 1 023 pages that only the controller uses. They must be zero and in place before
  Run.
- **Commands used** (4.6): Enable Slot, Disable Slot, Address Device, Configure Endpoint, Evaluate Context,
  Reset Endpoint, Stop Endpoint, Set TR Dequeue Pointer, Reset Device. Each is answered on the event ring. A
  command that is not answered is aborted through `CRCR` (4.6.1.2). If that fails, the controller is reset.
- **Errors** (4.10.2): a stall, a babble or a transaction error halts the endpoint. It takes Reset Endpoint and
  Set TR Dequeue Pointer to use it again. "Host controller error" means a full reset (4.24.1).
- **Streams** (4.12) are not used. UAS at SuperSpeed needs them; section 7.3.

### 2.4 Devices and ports

- **A USB 3 connector is two ports** in the register list, one for each protocol. The Supported Protocol
  capability says which number is which (4.19.7, 7.2).
- **USB 3 ports enable themselves. USB 2 ports need a reset** by the driver, and the speed is valid only after
  it (4.3, 4.19.5).
- **One device at a time** may be in the default state (4.5.3). So enumeration is a queue with one place. One
  try, from the port reset to the device's listing, has 10 s in all. A try that fails disables the port (USB 2;
  a USB 3 device has no default address to share) and the port goes behind the others that wait. Each failed
  try counts towards turning the port off; after three the port is left.
- **The steps**: 10 ms after a USB 2 port reset; Enable Slot; Address Device; 8 bytes of the device descriptor;
  Evaluate Context if the packet size they give is another; then all 18; each configuration's header, then the
  whole; Configure Endpoint, then `SET_CONFIGURATION` (4.3, 4.6.6).
- **Address Device is never put on the ring again** (4.6.5): after an abort, its own or another command's, the
  device may or may not have its address. So after it, and after any failed step, the slot is disabled and the
  port disabled, and reset again for the next try.
- **Behind a hub** the slot context carries the route, and for a slow device behind a high-speed hub also the
  hub's slot and port (4.3.7). Hubs are described below.
- **What `xhci` configures** (U3): only the endpoints of the grants (`endpoints_in`), no others a device
  describes. An alternate setting other than 0 that a grant needs, such as bulk-only behind UAS, is selected
  before the class driver starts. A control read of length 0 has no data stage.
- **Detach**: Disable Slot. Its rings are free only after the answer (4.6.4).

**Hubs**, as built (`xhci/src/bus/hub.rs`, `usb/src/hub.rs`):

- A hub is a device of the bus with no session: nothing but `xhci` asks it anything. Its descriptor is read,
  the slot context told that it is one (Configure Endpoint with the slot context alone), a USB 3 hub told its
  depth, the ports powered, and after the power-good time (100 ms at least) each port is read. The interrupt
  endpoint then says which ports changed. A port's reset is also looked at every 10 ms.
- A hub's port is a **place** like a port of the controller: it has its own failures, its own turning off and
  its own connections, kept by its path when the hub leaves and returns. 64 places for hubs' ports; when all
  are taken, one that is off and whose hub is not there is used again, never the keyboard's.
- **Turned off behind a hub.** The three seconds a port has to be empty start when **the hub says** that it is,
  not when the hub leaves. So after the whole hub was unplugged, the device must also be taken out of the hub's
  port once before the port takes it again.
- **One device at the default address**: no port is reset while a hub's port is to be disabled or is being
  disabled; a hub started again has its own port disabled; a port given up is disabled, also when its reset
  ends after that.
- **Translators**: one a hub (alternate setting 0, `MTT` 0), also in a hub that has one for each port.
- **Limits**: 15 ports of a hub are used; five hubs deep are walked, and a sixth is listed with nothing behind
  it; devices behind hubs are 12 of the 16 at most, so that the computer's ports always have places.
- **A hostile hub** costs its own port. A request unanswered, or three that fail, restart it, which counts
  against the port it is on; so does a controller that refuses its context, a failing status endpoint, or more
  than 300 reports in 10 s (they are asked 20 ms apart). A change that will not clear after six reads fails
  that port of the hub and it is not read again. An over-current of the hub counts against its port, and a port
  that is off is not said to fail again. A USB 3 port whose link is inactive is given a warm reset, and each
  counts.
- **`CLEAR_TT_BUFFER`** (`USB2` 11.17.5, 11.24.2.3): a control or bulk transaction of a low- or full-speed device
  behind a high-speed hub that did not end in a handshake stays in the hub's translator. So after a transfer
  error, a stall of a bulk endpoint (part of halt processing; one not needed does nothing) and a Stop Endpoint that
  took a transfer back, the hub is asked to clear it, by the device's address from its output slot context and `wIndex` 1; twice for endpoint 0, once a
  direction. The endpoint's recovery commands wait for the answer. It costs 500 ms at most: one not sent in that
  time is dropped, and a hub that refuses or does not answer is not asked again until it is started anew, with
  nothing counted against it. Four wait at once; a fifth is not asked for. They go before the ports' requests but
  take every other turn at most.
- **Removal** of a hub takes everything below it, each request answered once, nothing counted against the
  places below.

**Known limits** of the hubs:

- **A translator is cleared only where a transfer says it failed or is taken back.** A device removed with a
  transfer outstanding and no event for it (its slot disabled) is not followed by `CLEAR_TT_BUFFER`.
- **A hub that is just being started again counts as not there**: with all 64 places taken, one of its ports
  that is off could be given to another hub in that moment.
- **Ports turned off behind hubs, other than the keyboard's, are forgotten when `xhci` is started again**: the
  root task keeps the controller's ports and the keyboard's place.

### 2.5 Interrupts

The controller must offer MSI or MSI-X (5.2.8). The kernel gives a function one message (`abi/src/lib.rs:558`),
and one is enough: interrupter 0, one event ring. Where the machine does not remap interrupts there is no
message, and the driver looks at the ring on a timer. `IMOD` limits the rate to one in 125 µs (4.17.2). An
endless event storm then costs at most 8 000 wake-ups a second, and the driver's passes are bounded.

### 2.6 What differs between controllers

| | QEMU `qemu-xhci` | QEMU `nec-usb-xhci` | The laptop's `00:14.0` [4] |
|---|---|---|---|
| Id | `1b36:000d` | `1033:0194` | `8086:43ed` |
| BAR | 16 KiB | 16 KiB | 64 KiB, 64-bit |
| Interrupt | MSI-X; table in the same BAR | MSI and MSI-X | **MSI only**, 8 messages |
| Ports | 4 + 4 | 4 + 4 | 16 USB 2; USB 3 from port 17; 26 in all |
| Slots | 64 | 64 | 64 |
| Scratchpads | none | none | **34 pages** |
| Context size | 32 bytes | 32 bytes | 32 bytes |
| Legacy Support | **none** | **none** | yes, at `846Ch` |

The laptop's column is the datasheet's defaults. Firmware may change most of them, so the driver reads them all.
The second controller, `00:0d.0`, belongs to the processor and was not looked up.

- **Older Intel chipsets** route ports between two controllers with registers in configuration space. FreeBSD
  does it for six ids, Bay Trail to Broadwell, and lists the laptop's two controllers without any quirk [6].
  Nacre does not support it: a program cannot write configuration space.
- **In the same BAR**: Intel's vendor registers (port disable override at `84F4h`, power management), which an
  honest driver never writes; and QEMU's MSI-X table, with which a driver can only raise or lose its own
  interrupts (`docs/iommu.md:109`).
- **Table above 4 GiB.** The kernel refuses to arm it (`kernel/src/arch/x86_64/iommu.rs:1011`). OVMF may place a
  64-bit BAR there. The NVMe lines already avoid that with `X-PciMmio64Mb=0` (`scripts/test-matrix.py:2157`).
  The USB lines do the same.

## 3. Programs

### 3.1 One or several

| | A: one program | **B: controller, and one program a class** | C: as B, enumeration apart |
|---|---|---|---|
| A bug in SCSI, HID or NCM parsing gives | the controller, every device | **one interface of one device** | the same |
| A bug in descriptor parsing gives | everything | the controller, every device | the enumerator, which may address any device |
| Copies on the way to `files` or `net` | none or one | one | one |
| New interfaces | none | the pipe session, the device list | those, and one for slots and contexts |
| Code | smallest | about 600 lines more | about 1 200 more |

**B.** The code that reads what a stranger's device sends is mostly class code. B takes the controller away from
it. C buys little: whoever enumerates sets the address, the route and the endpoints of every device, which is
nearly the controller's power. Instead, descriptor parsing is a crate with `forbid(unsafe_code)`, bounded and
fuzzed. **Hubs stay in `xhci`** for the same reason: a hub's port numbers go straight into slot contexts.

### 3.2 Who has what

| Program | Holds | Can do to the others |
|---|---|---|
| `root` | The function and its BAR for the whole boot, the budgets, the binding rule | Starts, stops, binds |
| `xhci` | The function (`CONTROL` only), the BAR, one DMA space | Read and change all USB traffic; invent or hide devices. Not reach memory outside its windows |
| `usbdisk` | One pipe session; the endpoint of a block service | Lie about its stick's contents. See no other device |
| `usbfat` | One block session, the one that may write (7.6); the endpoint that takes report files | Damage the stick |
| `usbkbd` | One pipe session; a badged console capability that only adds keys | Type on that console. Not read it |
| `usbnet` | One pipe session; the endpoint `net` attaches to | What a hostile `vnet` can: read, drop or forge frames |

### 3.3 Crates

| Crate | Contents | Pattern |
|---|---|---|
| `usb/` | Descriptors, requests, the request filter, the binding rule, hub logic, HID's boot protocol | New; no `unsafe`; pure |
| `xhci/` | Registers, rings, contexts, commands, ports, the enumeration steps; a fake controller | As `igb/`: a trait for registers and memory, `fake.rs`, `tests/qemu.rs` |
| `usbstor/` | Bulk-only transport and SCSI | As `nvme/`: the write command exists only with the `write` feature (`nvme/src/cmd.rs:133`) |
| `fat/` | A volume read block by block (section 7.2) | Changed |
| `usbnic/` | CDC-ECM and NCM framing | New |

## 4. Interfaces

### 4.1 Kept

- **Block session** (`blk/src/call.rs:18`): `usbdisk` serves it, so every client of `block` and `nvme` can use a
  stick.
- **Frame ring** (`user/src/link.rs:216`, `user/src/netserve.rs:40`): `usbnet` serves it, so `net` does not
  change.
- **Console decoder** (`console/src/keyboard.rs:97`): `usbkbd` sends set 1 scan codes, so layouts and shift
  handling stay in one place.
- **`ring/`**, as in the network: descriptors of 64 bytes, two pools, a peer that is not trusted.

One change in shared code: `serve` maps a client's buffer straight into the driver's DMA space
(`user/src/blockserve.rs:535`, `Buffers` at `:507`), and `usbdisk` has none. It has a second way in,
`serve_copying` (`:555`), for a `CopyDevice`: the buffer is mapped in the driver alone, which copies between it
and the USB pool. `block` and `nvme` keep their path.

### 4.2 New

**(1) The pipe session**, `xhci` to a class driver. `ATTACH` is a call on an endpoint whose badge root made for
exactly one (device, generation, interface). A CDC network adapter's function has two interfaces: the badge
names the communications interface, and the session also covers the data interface that its union descriptor
names (CDC 5.2.3.2). Its bulk endpoints are in an alternate setting other than 0 (NCM 1.0 section 5.3), or, on
some ECM adapters, in setting 0. It carries what `vnet`'s does: the ring's memory, two pools and a
signal. Pool 0 is mapped writable for the device and pool 1 read-only, as `igb` does
(`user/src/bin/igb.rs:303`). The answer gives the interface's checked descriptors: class, endpoints, packet
sizes, speed.

| Ring opcode | Direction | Meaning |
|---|---|---|
| `CONTROL` | to `xhci` | A setup packet, a pool range, time limit. Filtered (5.3) |
| `IN`, `OUT` | to `xhci` | Endpoint number, pool range, time limit |
| `CANCEL` | to `xhci` | Stop an endpoint; everything queued on it is answered |
| `CLEAR` | to `xhci` | Clear a halt: the controller's side and the device's; time limit |
| `DONE` | to the class driver | Tag, status, bytes moved |
| `GONE` | to the class driver | The device left or the port was turned off. Nothing follows |

**(2) The device list**, `xhci` to root. `xhci` signals; root calls. `LIST` gives one record for each interface:
port path, generation, ids, class triple, speed. `BIND` ties a badge to a record. `UNBIND` ends a session.
`PORT_OFF` turns a port off. Every call root makes has a time limit; an `xhci` that does not answer is
restarted.

**(3) `KEYS`**, operation 7 of the console protocol (`docs/terminal.md`, "As built", has 1 to 6). It adds up to
24 scan code bytes. Only the badge root gave to `usbkbd` may send it, and that badge may send nothing else.

**(4) `REPORT`**, root and programs to `usbfat`: open a name, append text, finish. One file at a time, at most
256 KiB, no reading back.

**(5) Boot options**: `usb-keyboard=<port path>`, `usb-net=<port path>`, `usb=off`. They reach root as the
existing `options` image does (`kernel/src/kmain.rs:402`), which today only the restart test kernels carry. With
Secure Boot on they are compiled in (`docs/design-signed-boot.md` 2.4).

**No kernel ABI change.** `PCI_INFO` already gives the class, so root finds `0c0330` before the claim. The
kernel needs only a `usb` feature with its list of images, as `nvme` and `net` have (`kernel/src/kmain.rs:103`).
The usual kernel's list is full: 17 of 17 (`kernel/src/kmain.rs:121`, `abi/src/lib.rs:1210`).

### 4.3 What U4 built

The program `xhci` (`user/src/bin/xhci.rs`), the root task's claim and listing (`user/src/bin/root/usb.rs`), the
kernel feature `usb`, and of the device list `LIST` and `STATS` (`user::link::usb`). `STATS` says how often
`xhci` woke and how long it was awake, by its own clock. `BIND` and `UNBIND` come with U5, `PORT_OFF` with U6.

- `xhci` sleeps on one notification and cannot receive while it does, so root signals it and then calls. Until
  the call has come `xhci` looks for it between its other work, and root asks once more after a time-out.
- A `LIST` record gives the **device's** class triple: the crate `xhci` does not keep the interfaces'. Its
  configuration is 0 for a device with nothing bound, which is left unconfigured.
- No strings are read from devices, so none reaches a log.
- Boot lines `x86-usb-list`, `x86-usb-list-nec` and, with no message interrupt, `x86-usb-list-timer` (daily).

### 4.4 What U5 built

`BIND` and `UNBIND`, the pipe session (`user/src/bin/xhci/sessions.rs`, `user::link::usb`), the program `usbdisk`,
and the root task's test of one stick (`user/src/bin/root/usbdisk.rs`).

- **The session.** The class driver lays out a ring (32 requests, 64 answers, 2 pages), signals its doorbell and
  calls `ATTACH`. The two pools of 128 KiB are `xhci`'s memory (U6): it maps them for the controller, the second
  read-only, and lends them with the answer. `Bus` checks endpoints and ranges; `xhci` checks that a range is
  inside its pool.
- **Time limits.** `IN` and `OUT` are `Bus`'s. A late `CONTROL` is cancelled by `xhci`, and then answered with a
  time-out; a `CLEAR` (which has 3 s at least), or a cancel that does not end within 1 s, resets the device.
- **Three sessions, not four**: a program has 32 capability places and a session takes 4.
- **Only a stick on a named port is served**, which is stricter than 5.2: the root task names the SuperSpeed port
  of the second connector until the boot options of U9 exist.
- **A client's request** may be `MAX_TRANSFER`: `usbdisk` reads it in pieces of 64 KiB, all within one call's
  40 s. A call that uses that up gives the disk up, as the block session's `TIMEOUT` says.
- **Two copies.** A stick's data goes from the pool to `usbdisk`'s buffer and from there to the client's.
- Boot lines `x86-usb-read`, `x86-usb-read-nec` and `x86-usb-pull` (daily).

### 4.5 What U6 built

The root task supervises `xhci` and `usbdisk` (`user/src/bin/root/usbsupervise.rs`), with the policy of
`nacre_supervise`: started again at once, then after 100 ms doubling to 10 s, five times in ten minutes.

- **`xhci` ends or does not answer** `STATS` (asked every 3 s, the first time after its first sign of life or
  10 s; it also looks at the controller's status then): it is reaped, its budget and with it its DMA space
  destroyed, then `usbdisk`, which is not counted against its own limit unless the controller ended with new DMA
  faults. After the limit USB is off until the next boot. A controller that did not halt within 100 ms is not given
  to another instance. A slot the controller will not disable ends `xhci`, so that the next instance resets it.
- **`usbdisk` ends, says nothing for two looks, does not start or cannot serve**: unbound (`UNBIND` answers `AGAIN`
  until the session is released), ended, started again. After the limit the port is turned off (`PORT_OFF`), until
  the stick is taken out, the port has been empty for 3 s, and one is put in.
- **What a failure is counted against** (`supervise/src/usbstick.rs`): the port's connection, which the list names.
  A device reset gets a new generation on the same connection, and keeps its record; a new connection starts clean.
- **DMA faults** (decided by the owner, 2026-12-27): one record for the controller of when `xhci` ended with new
  ones. From the third in 10 minutes on, each turns off one port that had a session bound: the stick's, else the
  network adapter's, else the keyboard's (`docs/design-one-kernel.md` 10). With one stick, no other end of `xhci`
  in those 10 minutes and no device that comes back, all three are off before the limit of `xhci` is reached.
- **A slot that cannot be disabled** ends `xhci`. It first says the device's port with the end of the list, and ends
  when that was read (1 s at most). The root task counts it against that port, any port, and at the third in 10
  minutes the port is off before the next `xhci` looks at it.
- **A warm reset** of a USB 3 link that brings its device back keeps the port's count of connections, so the
  stick's record stays. It still counts as a listing, so a link that never holds is turned off.
- **An empty drive** (`usbdisk` says `EMPTY`) is no failure. Its driver stays, asks again every 2 s and says when
  there is a medium.
  In the write build the same: it has served nobody, so no session can reach the card that comes in. A disk that
  was served is never started again: a card exchanged under it is told by the unit attention, which ends the disk
  and its sessions before anything reaches the new card. A card taken out of a drive that is served is noticed at the next read, as before, and costs
  one failure then.
- **Only the root task's own calls end USB.** A check of a stick that fails (a sector that cannot be read,
  contents that are not the test's) is printed as `CHECK FAILED` and the root task goes on.
- **The pools are `xhci`'s.** A class driver can drop its own mapping and nothing else, so no transfer is left
  writing to memory that is gone. `xhci` pays for them: 256 KiB a session, and an ended session's until the class
  driver's capabilities are gone.
- **An off port** is taken up after it was empty for 3 s, also in an `xhci` just started: a stick that needs warm
  resets to connect does not turn it on.
- **A port's failures** (five in 60 s, 5.1): a device that was listed for 2 s and left is not one, or ten pulls
  would turn the port off.
- Boot lines (daily): `x86-usb-cycle`, `-empty`, `-card`, `-kill`, `-hang`, `-halt`, `-off`, `-slot`, `-fault`,
  `-error`; `kill`, `hang`, `halt`, `off`, `slot` and `fault` in the kernel
  `usb-restart-test`, whose boot options name the test (`usb-test=`, `kill-seed=`, `service-kills=`).

**For later, before USB shares a kernel with the shell:** USB's supervision blocks its thread of the root task,
so it needs a thread of its own there; and the test of the first stick (`user/src/bin/root/usbdisk.rs`, a test
kernel's) must leave the supervisor's path.

## 5. Security

### 5.1 A hostile device

A USB device cannot do DMA. It answers, late, wrongly or not at all.

| It does | What happens |
|---|---|
| Descriptors with false lengths, loops, too many interfaces | One bounded walk over a copy. Limits for a configuration: 4 KiB, 8 interfaces, 32 interface descriptors (alternate settings included), 32 endpoint descriptors (all settings together); 8 configurations for a device. Beyond them, or with a false length in the walk or an address in two interfaces, the configuration is refused, by name, in the log, and the device only if none is left (below) |
| A different descriptor at the second read | Lengths and values come only from the last copy; the 8-byte and 18-byte reads must agree |
| More data than asked | The controller stops at the buffer's end and reports babble (4.10.2.4) |
| Less data than asked | `DONE` gives the bytes moved. The rest of the buffer is never passed on as data |
| Silence | Every transfer has a time limit (6.3) |
| Leaves and returns without end | The port is turned off, until it has been empty for 3 s and something is connected again. Five failures in 60 s do it: a departure within 2 s of being listed, a failed enumeration, a reset by `xhci`. So do 30 connections listed in 10 minutes, for a device that stays a little longer each time. It does not restart `xhci` |
| A name with control characters | Strings are printed as plain ASCII, 32 characters at most, and decide nothing |
| A capacity that changes, or wrong data | The stick is not trusted by its readers. `fat` and `gpt` already take hostile input |

**Real devices break small rules.** So not every fault refuses (`usb/src/descriptor.rs`):

| Fault | What happens |
|---|---|
| A wrong packet size, interval or companion | That alternate setting is not used; the rest of the device is |
| Interface numbers with gaps or not from 0; a wrong `bNumInterfaces` | The real numbers are kept; the count is of those there are |
| A high-speed interrupt interval of 0 or over 16 | 8 ms are used: the longest allowed is 4 s, too slow for a keyboard |
| A high-speed bulk endpoint of 64 bytes | 512 is used |
| A SuperSpeed endpoint without its companion | It does not burst |
| More endpoints than the interface says | The first ones are used |
| Bytes or zeros after the last descriptor; a read shorter than `wTotalLength` | The walk ends; a descriptor cut in half is not used, nor a setting that lacks an endpoint |
| `wBytesPerInterval` over what packet size, burst and mult allow | Cut to that |
| Two configurations of one value | Only the first is used |

Each is noted for the log. None gives a class driver more than the same device without the fault would.

**BadUSB**, a stick that is or becomes a keyboard:

- A device may show a disk and a keyboard at once. Only the interface the rule allows is bound. The other is
  listed and gets no driver.
- A device that returns on a port as another class is a new device with a new generation. The old session is
  gone, and the rule is asked again.
- Its ids prove nothing: a hostile device copies them. So the options name a **port**, not a device.

### 5.2 What is bound, and when

| Class | Bound | Why |
|---|---|---|
| Hub | Always | It has no user; it is walked by `xhci` |
| Mass storage (SCSI command set, bulk-only) | Always, read-only; not on the port named for a network adapter | Reading it changes nothing but what a client asked for |
| Mass storage, for writing | Only if its FAT volume has a file `NACRE.RPT` in the root | A borrowed stick is never written. The stick builder can make the file |
| Keyboard, mouse (HID boot interface) | On the port in `usb-keyboard=` or `usb-mouse=`; on another port as below | A keyboard has the power of the person at the shell |
| Network adapter (CDC ECM or NCM) | Only on the port in `usb-net=` | It would see and change all traffic |
| Anything else | Never | Listed only |

At most one function of each kind is bound on a device, the lowest interface number first. A device whose class
is hub is bound as a hub and nothing else; a hub interface on any other device is not walked. A network adapter's
union may name only an interface of the CDC data class, so it cannot take in a keyboard. A port path is the
controller's port and then each hub's, in decimal with dots (`3.1.4`), at most five hubs deep, which is what the
route string holds.

**Behind a hub** a device has the rights of its own path and none of a port above it. `usb-keyboard=2` is the
computer's port 2: a keyboard behind a hub there is listed, not bound, and the log names its path.
`usb-keyboard=2.1` binds the keyboard at that place only. Sticks are bound wherever they are, read-only as on
a port; the stick `usbdisk` is tested with is the one on the computer's port 2 itself. `usb-report` and
`usb-save` look at sticks behind hubs as at others.

**A named path trusts whatever is on it.** The path names a place, not a device: a hostile device plugged in
there, or anywhere on the way, can pose as a hub and put a keyboard at any port behind the path's hubs,
including the named one. And one connector is two of the controller's ports, one for USB 2 and one for
SuperSpeed: `usb-net=` names one of them, the one the adapter's speed uses.

**A keyboard or mouse on a port that is not named** (the owner's decision of 2027-01-02, which loosens the rule
above for these two kinds; never for sticks or network adapters). In a kernel with their drivers:

- Where no other of its kind is in use, it is used without a question, and the console says so on its own line
  with the kind and the port.
- Where one is in use, the console asks, and only a whole typed line `yes` from a keyboard already in use means
  yes: anything else, and Esc, mean no. Never from the serial port, a program or the device asked about (a device
  that is a keyboard already in use and also a mouse can answer for its own mouse: it is trusted to type). The
  question is shown, and answered, on the text face only, and not before a line that is being typed on the text has
  ended (one left half typed before going to the windows too): Enter, Ctrl-C, Ctrl-D and Ctrl-U end it, and so does
  a program's end, if no line is begun. For a keyboard it says that it can type anything the
  person can. One USB keyboard and one USB mouse are served at a time, so a yes puts the new one in place of the
  one served.
- One question at a time; a port that was said no to is not asked about again until the next start; at most four
  questions of each kind in a start, after which a device is listed only. A device that is pulled takes its
  question with it. Nothing is saved.
- **A question waits only while somebody can answer it.** When no keyboard is in use it is taken off the screen,
  and keyboards are looked at before mice.
- **A keyboard plugged in beside one in use is never taken without a yes while it stays plugged in**, asked about
  or not: also when the one in use drops, or `xhci` restarts. Plugging it in again makes it new. After a restart
  the keyboard that was in use (and the mouse) is given back first, and for ten seconds nothing else of its kind
  is looked at. A yes lasts over that with the one it chose; a keyboard given a yes and never typed on was not in
  use, and is asked about again.
- **A mouse is in use** while one is served. **A keyboard is in use** if the built-in one is there, or a key has
  come from the USB keyboard that is served. The built-in one is there if a key has come from it, or it answers
  an echo the console sends after `xhci` has taken the controller over from the firmware; nothing is decided
  about a USB keyboard until the echo is answered or half a second has passed.
- While no keyboard is in use, a keyboard that appears later takes the place of one that has never typed, and a
  keyboard alone goes before the keyboard interface of a device that is also a mouse: a security key or a gaming
  mouse found first must not lock the real keyboard out. The named one makes way for nothing unasked, and has
  its port back as soon as it is there, whatever was taken while it was away (unless a yes put another there).
- A device with both is treated by each kind's rule: taking its mouse never opens its keyboard.

The rule is `nacre_usb::ask`, run by the root task (`user/src/bin/root/usbask.rs`); `xhci` is told which port
is the keyboard's or the mouse's (`GRANT_HID`) and enumerates that device anew.

**What this gives up.** A device that poses as a keyboard types without being asked about on a computer where no
other keyboard is in use, and does so too when it is swapped in for the only one. A mouse it poses as, where
there is no other, can move the keys' focus between windows. **Gaps:** a firmware that still emulates a PS/2
keyboard (a second USB controller Nacre does not take) could answer the echo, and a built-in keyboard that
answers neither of two echoes and has not been typed on is not seen: in the first case a person with only a USB
keyboard is asked and cannot answer, in the second a USB keyboard is taken unasked. Naming the port in the options
works in both, as before. A restart of `xhci` knows a device again by its port alone, so one swapped there in that
moment is taken for the one that was. Eight devices that need a yes are remembered of each kind: with more
keyboards than that beside the one in use, the oldest is forgotten.

A keyboard on an approved port is trusted as the built-in one is: `Ctrl-]` works on it, so it can take the
terminal back from a program. Asking for a code from the screen to be typed first would allow any port; that is
a later step.

`usbfat` looks for `NACRE.RPT`, and only `usbfat` gets a range it may write. The file is no secret: a hostile
stick can carry it and would be given the report. So a report must not hold secrets.

### 5.3 A hostile class driver

- It reaches one interface. `xhci` checks each request again: endpoint of this interface, range inside the pool,
  length, count in flight.
- **Control requests are filtered by a list of what is allowed** (`usb/src/filter.rs`). Class requests only as
  named for the function, to its own interface: bulk-only reset and Get Max LUN; `SET_PROTOCOL` to the boot
  protocol, `SET_IDLE` and the one-byte lamp report; the Ethernet packet filter; for NCM also its parameters,
  format, input size and datagram size. Not every class request: `SET_NET_ADDRESS`, for one, changes an
  adapter's address. Standard ones: the device, configuration and string descriptors, `GET_STATUS` of the device
  or an own interface or endpoint, and `SET_INTERFACE` to a setting of its own, which `xhci` carries out itself,
  since the controller's endpoints change with it. Everything else is refused, `CLEAR_FEATURE` included (the
  ring's `CLEAR` does that).
- **Only the selected setting's endpoints.** `xhci` holds a session for each grant that knows the setting of an
  adapter's data interface. An endpoint of a setting that is not selected is refused to `IN`, `OUT`, `CLEAR` and
  `GET_STATUS`.
- **A grant is of one reading of one device.** After every reset the device is read again and compared; the
  grants of the old generation end, and the rule is asked again. A device that says something else after a
  reset is marked so in the list.
- **A new session starts from a reset.** A grant whose session asked anything opens again only after a port
  reset: the call is refused and starts one, and the device comes back under a new name. So that one class
  driver's restarts do not end another's sessions, or reset a port without end, the call is refused "busy"
  instead while another session of the device is open, and after 5 such resets of a port in 60 s. The program
  passes "busy" on, and root asks again later, backing off as for a driver that fails. To restart one driver of
  a device with two while the other keeps running, root has to end both.
- **`SET_INTERFACE`**: `xhci` stops the interface's endpoints and takes nothing for them ("busy"), configures
  the new setting's, answers what was on the old ones "cancelled" and only then sends the request. The session has the
  new setting only after success. If it stalls or times out, the device's setting is not known: the device is
  reset and the session ends.
- **A value that two configurations have**: if one that was refused has the same `bConfigurationValue` as a
  good one after it, the good one is passed over, since `SET_CONFIGURATION` could select the broken one.
- It may change its ring and pools at any time. `xhci` copies each descriptor once, and never reads a length
  from a pool.
- **Not covered: its own device.** SCSI commands pass through as data. A hostile `usbdisk` can erase the stick,
  and on some sticks rewrite the firmware, which is how a BadUSB stick is made. `xhci` does not parse SCSI. The
  `write` feature keeps the command out of an honest build only.

### 5.4 A hostile controller, or a hostile `xhci`

The controller can reach its windows and nothing else. In the windows are its rings and contexts, the
scratchpads, and **the pools of every session**. So it can:

- read and change all USB data, of every device;
- invent a keyboard on an approved port and type;
- write into a pool after it said `DONE`. Class drivers copy first, then check.

DMA confinement separates the controller from the system, not USB devices from each other. The specification has
a way to tag each slot's requests (VTIO, 4.25). It is optional and not used here. A hostile `xhci` can do the
same as the controller, and can write vendor registers, which may outlast it until power off **(unverified)**. A
Nacre pool on USB is not proposed.

**Root** refuses a controller that is `TRUSTED` or not `CONFINED`, as `claim_igb` does
(`user/src/bin/root.rs:1555`). So there is no USB on a PC whose IOMMU is absent or switched off in the firmware.

## 6. Memory, limits, time, and things that go away

### 6.1 Buffers and copies

A stick's data is copied once in programs, between the USB pool and the client's buffer. So is a frame, out of
the NCM block, which holds many frames, into a frame buffer. Keyboard reports travel in message words. If a
stick's speed ever matters, the client's buffer can be mapped as `blockserve` does today. That is not in the
first version.

### 6.2 Sizes and limits

| What | Size |
|---|---|
| Command ring, event ring, segment table, context array | 1 window, 64 KiB |
| Contexts and control buffers | 3 pages a device: the device context, the input context, enumeration's data |
| Transfer rings | 1 page an endpoint, 255 TRBs: endpoint 0 and at most 6 others a device |
| All of `xhci`'s own, but scratchpads | 10 pages a device; with 16 devices and the first row, 672 KiB in one piece |
| A configuration's descriptors | 4 KiB as read; parsed under 1 KiB: 8 interfaces, 32 settings, 32 endpoints |
| Scratchpads | As the controller asks, at most 1 023 pages: 2 windows. The laptop: 136 KiB |
| A disk session's pools | 128 KiB each way; one command moves at most 64 KiB |
| Other pools | Network: 256 KiB each way. Keyboard: 1 page each |

- **16 devices, hubs included (at most 12 behind hubs), 4 sessions.** The limit is capability places: a program has 32
  (`abi/src/lib.rs:31`). `xhci` uses about 12 for itself, 4 for each session and 4 in passing. A fifth session
  is refused with a line in the log. Larger capability tables (`docs/limits.md`) would lift it.
  The crate has 8 session places: one that is closing holds its place until its transfers are stopped.
- DMA windows are no limit: 64 of 2 MiB (`abi/src/lib.rs:689`), about 12 used.
- Domains are close: 16 in all (`core/src/scheduler.rs:97`). Root, `xhci`, a disk with `usbfat`, a keyboard,
  console, shell, `usbnet` and `net` are 9.
- **Back-pressure**: a class driver's ring is the queue. `xhci` takes at most 32 requests of a session at once
  and serves sessions in turn. A full ring stops only its owner.
- **The event ring must not overflow.** It has 1 024 places. The sum of what may be in flight, plus port
  changes, is kept below that.

### 6.3 Time limits

| Wait | Limit | Then |
|---|---|---|
| Firmware hand-off | 5 s | Take the controller, say so |
| Halt | 16 ms (5.4.1); we allow 100 ms | Give the controller up: a reset is allowed only when halted |
| Reset and "not ready" | 1 s | Give the controller up |
| A command | 1 s; Address Device 5 s | Abort; 1 s later reset the controller |
| A steady connection; a port reset | 100 ms; 500 ms | Port failed, counted |
| A control transfer | 5 s | Stop the endpoint, `DONE` with a time-out |
| A disk read or write | 10 s | Bulk-only reset; second time: device failed |
| `SYNCHRONIZE CACHE` | 30 s | As above |
| Root's calls to `xhci` | 2 s | Restart it |

A disk client waits 45 s for one call (`blk/src/call.rs:350`). All of `usbdisk`'s waits for one call, recovery
included, must add up to less; a host test checks the sum, as `wait_order_tests` does today.

### 6.4 Removal

1. The port reports a change, or a transfer fails first. Both lead to the same place. A transfer in flight may
   never be answered: QEMU does not (8.1).
2. `xhci` disables the slot and waits for the answer. Only then may its rings and the session's pools be reused.
   If Disable Slot fails, they stay the controller's until it is halted, and a device that was to be enumerated
   again is reported failed.

**Without a removal**, what proves that the controller has done with a transfer's memory is: its own event; a
halting error (stall, babble, the bus errors), or another error after which the endpoint's output context says
halted or error; Set TR Dequeue Pointer succeeding after a stop; or Configure Endpoint succeeding, for a ring
that it drops. A stop or reset that is refused is followed by what the output context says, a few times; then
the slot is disabled. A closed session ends within 30 s while the controller answers commands.
3. `xhci` itself answers every request in flight with "gone", then sends `GONE`.
4. `usbdisk` answers its clients `GONE` and ends. Root releases it and frees the places.

**In the middle of a write** it is a power cut for the stick:

- What a completed `SYNCHRONIZE CACHE` covers is on the stick, if the stick is honest. Anything later may be
  there, or not, or partly.
- `fat`'s order is data, then the FAT copies, then the directory entry, then freeing the old clusters
  (`fat/src/lib.rs:49`). With a flush between the steps, a cut leaves the old file or the new one, and at worst
  lost clusters, which any disk check frees.
- `usbfat` says "saved" only after the last flush and after reading the file back.
- Cheap sticks may lose data that was not being written at the time **(unverified, commonly reported)**. No
  order of writes helps there.

### 6.5 When a program dies

| Dies | Effect | State kept |
|---|---|---|
| `usbkbd`, `usbdisk`, `usbfat`, `usbnet` | `xhci` sees the memory go, stops the endpoints and resets the device. Root starts the program again on the same record | None. A client of a disk gets `GONE` and opens again |
| `xhci` | All class drivers end first (the cascade of `docs/restart-n6.md`). Its budget is destroyed: the DMA space goes, bus mastering is off, the invalidation is awaited. The next one does 2.2 from step 1 with bus mastering off, then attaches a new space | Root's function and BAR, the ports turned off, the failure counts |

- **A controller reset does not reset USB 2 devices** (5.4.1). Every port is therefore reset, and every device
  gets a new generation.
- Limits are the supervisor's: 5 restarts in 10 minutes (`supervise/src/lib.rs:42`), then USB is given up until
  the next boot. The rest of the system goes on.
- **If the controller does not stop**, `xhci` deletes its DMA space before it exits (`docs/restart-r5.md`, "A
  driver that ends itself").

**Known gaps.** The five of 2026-12-25 are closed (4.5). What is left:

- A card taken out of a drive that is being served is noticed only at the next read, since `usbdisk` asks nothing
  of an idle disk.
- A stick put into a port that was off and empty, within 3 s of an `xhci` start, is not seen until it is taken out
  again.

## 7. Features, in order

### 7.1 The order and why

| | Feature | Why here |
|---|---|---|
| 1 | Find and list devices | Everything needs it. Safe: nothing is bound |
| 2 | Read a stick | The simplest class with a real use. Every x86 test already boots from such a stick (`scripts/test-matrix.py:736`) |
| 3 | Removal and restart | Before the first write, not after |
| 4 | Write files to the stick's FAT volume | What the owner needs: results without firmware variables or photographs |
| 5 | Hubs, then a keyboard | Docks and many keyboards are hubs. Some laptops have no PS/2 keyboard (`docs/hardware.md:61`). The owner's works today |
| 6 | Ethernet adapter | Route B of `docs/design-laptop-network.md` section 5. The largest, and the wired port has its own plan |

### 7.2 A stick's file system

What the `fat` crate has: reading and installing a file on FAT32 with 512-byte sectors, all FAT copies, errors
for hostile volumes. What a real stick needs beyond it:

| Missing | Why it matters |
|---|---|
| Reading block by block | It takes the whole volume as one slice (`fat/src/lib.rs:38`, `:49`). A 32 GB stick does not fit in memory |
| The free-space hint (FSInfo) | Not updated. It stays wrong after our write, and other systems then show a wrong free size |
| Replacing a file | **A defect.** `write_entry` takes the first free place *or* the same name (`fat/src/lib.rs:313`). With a deleted entry before the file, a second entry of the same name appears, and the old clusters stay taken |
| Names | 8.3, letters and digits only. `BENCH-NVME-<rev>.TXT` does not fit |
| A full directory | An error; it does not grow |
| The partition table | None. Sticks come with MBR, GPT or no table |

A host program against the crate showed the second entry, the unchanged hint and the full directory. The defect
matters today only for `esp`, which uses this crate on Nacre's own volume. **It should be fixed by itself,
now.**

Proposed: a volume trait (read a block, write a block, flush), MBR and GPT and no table, FSInfo, directory
growth, the fix. Names stay 8.3, for example `BENCH/1A2B3C4D.TXT`: long names cost about 200 lines and only look
better. exFAT, which new sticks above 32 GB usually have, is not read. The log then says so.

**Where the text comes from.** Today the kernel keeps the bench's lines and writes them itself. `usbfat` is a
program and cannot read what the kernel keeps. So programs that produce figures send them through `REPORT` too.
The measuring kernel for the laptop (`docs/laptop-measurements.md`) holds its report itself. It would have to
start the USB programs after its run and hand them the text as one more image, as `options` is. That needs no
new call, and belongs to the laptop's stage.

### 7.3 Bulk-only transport or UAS

| | Bulk-only (BOT) | UAS |
|---|---|---|
| Devices | All sticks, and nearly all disks as a fallback; one command at once | Faster disks and enclosures; many commands |
| Needs | Two bulk endpoints | Four, and **streams** at SuperSpeed |
| Recovery | One known sequence | Task management; known for quirks |

**BOT only.** A command block of 31 bytes, data, a status of 13. Commands: `INQUIRY`, `TEST UNIT READY`,
`REQUEST SENSE`, `READ CAPACITY` (10 and 16), `MODE SENSE` for write protection, `START STOP UNIT` (1Bh) for a
unit that asks to be started, `READ(10)`, and in the write build `WRITE(10)` and `SYNCHRONIZE CACHE`. OpenBSD keeps a table of sticks with wrong status signatures and tags
[5]. We start without one: a stick that breaks the rules is refused. A disk that offers both gets its BOT
setting. One that offers UAS only is refused.

### 7.4 Ethernet adapters and keyboards

| Chip | Speaks | Note |
|---|---|---|
| ASIX AX88179A | CDC-NCM | The best first target |
| Realtek RTL8156 | CDC-NCM, CDC-ECM | 2.5 Gbit/s |
| Realtek RTL8153 | CDC-ECM | In its second configuration |
| ASIX AX88179 | Its own protocol | Not supported |

From `docs/design-laptop-network.md` section 5. NCM first, ECM with it, since QEMU's `usb-net` has only ECM (and
RNDIS, which we leave out). `usb-net` and some adapters have it in their second configuration. So `xhci` chooses
the configuration, by one rule in `usb/`: the first in which something is bound on this port, or else the first
with a function we serve, or else the first. It reads them all before it chooses. One that is refused is passed
over and logged; the device is refused if none is left.

**`usbnic/` as built** (the first half of U10; no program yet). Recognising a function and choosing the
configuration are `usb/`'s (`bind::function`, `bind::choose`), which `xhci` already uses. The new crate has the
MAC string, the notifications, ECM framing, NCM blocks and an adapter's start, stop and recovery over a trait for
control requests.

- NCM blocks are 16-bit only, which every NCM function has (NCM 1.0 section 3.5), and at most 16 KiB each way.
  The device's divisor, remainder and table alignment are honoured (3.3.4); only what the document does not allow
  is replaced. An adapter under which no full frame fits a block is refused.
- The MTU is 1500. An adapter whose `wMaxSegmentSize` is under 1514 is refused. An NCM function that takes
  `SetMaxDatagramSize` is told 1514, with the data interface in setting 0 (7.2); a stall is passed over.
- The link is up until a notification says otherwise, so that an adapter that sends none can be used. Only a
  change of link or speed is reported.
- **QEMU's `usb-net`** (checked by a run, `xhci/tests/qemu.rs`, QEMU 11.2): RNDIS in its first configuration, of
  value 2, CDC-ECM in its second, of value 1. Its interrupt endpoint is not silent: every time it is asked it
  answers `NETWORK_CONNECTION` (connected) naming interface 1, the data interface, where CDC has the
  communications interface (0). The reader passes it over, so under QEMU the link is up by default, not by a
  notification, and a link that goes down cannot be tried there.
- The packet filter is directed and broadcast; a device that stalls it goes on. A data interface with one setting
  is never selected.
- A recovery has 5 s for all its requests (about 8 s with `xhci` as it is, which gives a `CLEAR` at least 3 s). More than 3, each less than 60 s after the end of the one before, or
  one that fails, end the adapter.
- A received transfer's frames are taken one at a time (`Inbound::next`), so that each can wait for a buffer. A
  receive that was cancelled or timed out part way is told to the adapter (`receive_cut`), which under ECM drops
  the rest of that frame.

**`usbnet`** (`user/src/bin/usbnet.rs`; what it does between the two sides is `usbnic/src/engine.rs`, which has
no system call and is tested against the fake adapter). It is bound only on the port in `usb-net=` (5.2,
unchanged). **No kernel starts it yet** ("To be joined", below), so the program itself has been built and never
run.

- **Who binds and starts it.** `BIND` is an unbadged call, which only the root task's USB supervisor can make;
  `netroot`, the network's supervisor beside the shell, has no capability for it and should get none, since the
  same capability turns ports off. So the USB supervisor binds and hands the session to `netroot`, which starts
  `usbnet` ("Joining it", below).
- **Start.** Its argument is the interface; the configuration value and the speed come with `ATTACH`.
  `Adapter::start` reads the descriptors and the MAC string through `CONTROL`, sets NCM's parameters and selects the
  data interface's setting. `usbnet` reports ready only after it, within one time limit for the whole start; only
  then is `net` started, or told of the new driver.
- **Endpoints.** Bulk IN and bulk OUT of the data interface; interrupt IN of the communications interface, if
  there is one.
- **Pool 0** (the device writes it): 7 receive slots of 16 KiB (NCM) or 2 KiB (ECM), 4 KiB for control data,
  one packet for the interrupt endpoint. Every slot is posted; a slot is posted again when its frames have been
  copied. A completed transfer is copied into the program's own memory before it is read (5.4).
- **Pool 1** (the device reads it): 4 send slots of 16 KiB and the control data. A block is built in the
  program's own memory and copied into its slot. Up to 8 waiting frames go into one NCM block. ECM keeps at most
  3 in flight, each with its packet of no bytes where one is needed, so that the session's 16 requests are not
  passed. That is at most 14 receives, sends and the interrupt transfer in flight.
- **While the link is down** a frame `net` sends is answered `TX_DONE` and dropped.
- **Frame ring to `net`**: `vnet`'s protocol, served as `user/src/netserve.rs` does. `ATTACH` is answered once the
  adapter has started, with its MAC. When `net` has posted a buffer, the next frame is taken (`Inbound::next`)
  and copied into it (`RX_DONE`); with none posted it waits, and its slot is not posted again, so a slow `net`
  makes the adapter drop. A frame to send is copied out of `net`'s pool once, and answered `TX_DONE` when it is in
  a slot. `LINK` follows the notifications, at most about once a second and always with the latest
  state: `net` prints a line and starts DHCP again for each. The speed is only logged.
- **Log.** What a device can repeat at will is limited: the lines about its link and speed, and about bad blocks
  (which are counted), are at most a few a minute.
- **`receive_cut`** is called for every receive that did not end `OK`, with the bytes moved, in the order they were
  posted; else the rest of a cut ECM frame is passed on as a frame. Time-outs and cancels (`TIMEOUT`, `CANCELLED`)
  are not errors and call no recovery: the receive is posted again.
- **Errors.** A stalled, babbled or failed transfer: cancel both bulk endpoints and the interrupt endpoint, then
  `Adapter::recover`, then post again. The cancels go one after another, each after the answer to the one before:
  a `CANCEL` is a request too, and 14 of the 16 may be in flight. A bad NCM block is counted, no more.

**When the adapter is pulled, or `usbnet` fails.** Treating it as `vnet` ending is wrong for the code as it is:
rewiring is on by default (`docs/restart-w1.md`), so `net` keeps running, detached; every death of the driver is
counted, and without an adapter the failed starts would use up the limit and end the network for good; and with no
adapter at boot nothing would try again. So, for a USB adapter:

- `netsup` has a state "no adapter", outside the restart policy: nothing is started and nothing counted while
  it lasts. The policy holds `net` alone; `usbnet`'s limit is `usbroot`'s.
- **An adapter that is gone when `net` attaches is "no adapter", not a failed rewire.** `net` answers `REATTACH`
  with `Gone` when its `ATTACH` is not taken. Before the cascade, `netsup` looks whether `usbnet` has ended (and
  asks `usbroot`, if it has not): if the adapter is gone, `net` is left running, detached, with its sessions, and
  is told `REATTACH` again when there is an adapter. A `net` in that state is as usable as after a `vnet` that
  ended: its `reattach` lays the ring out afresh each time, and no failure of it is kept. A first start of `net`
  that finds the adapter gone is reaped and not counted.
- When the device is gone, `netsup` ends `usbnet`; `net` stays, and is told the link is down (`DETACHED`,
  a call of `netroot`'s to `net`). Frames on the way are lost, as on a wire.
- An adapter on the named port again: start `usbnet`, and when it is ready send `net` `REATTACH`. With the same
  MAC it is rewired; with another, `net` answers `Gone`, `usbnet` is running, and the cascade runs: sessions are
  lost. The link that was down and comes up starts DHCP again.
- With no adapter at boot, `net` is first started when there is one. Until then `netroot` answers what calls
  `net`'s endpoint: `NoAdapter`, a new status of `net`'s protocol (it accepts and deletes what a call carries).
- `net` is never sent `GONE`, which would retire the device for good.

**What counts as a failure of the adapter.** `usbroot` counts, against the session it handed out, with the
stick's policy (`nacre_supervise::usbstick`: the back-off, the limit, and only a new connection starts clean).
`netroot` says which end it was, from what `netroot` itself did, never from `usbnet`'s word:

| `usbnet` | Counted |
|---|---|
| Ended, or said `FAILED`, or said nothing in 25 s, before `READY` | Yes |
| Said `AGAIN` | No; asked again later |
| Ended or hung after `READY`, while `netroot` had started `net` on it, or sent `net` `REATTACH` to it (also while the attach was under way), and that `net` had not ended since | Yes |
| Ended sooner than 25 s after `READY`, with no `net` having ended in between | Yes |
| Ended otherwise while no stack was asked to attach to it. This is where its own end after 30 s with no `ATTACH` falls | No |
| Ended by `netroot`: the adapter gone, the network given up | No |
| Of an `xhci` that has ended (its session is not the current one any more) | No, whatever `netroot` says |

**A failed attach** (`net` started, or sent `REATTACH`) asks whose it was before anything is done to `net`:
`netroot` waits up to 1 s for `usbnet`'s end and then asks `usbroot` about the session. Ended, or any answer but
`SAME` (no answer says nothing either way): it is the adapter's, `net` is not charged (a start is made again
uncounted, a running `net` stays, detached). Else a `net` being started that ended by itself in less than two
thirds of the 30 s it gives its own `ATTACH` is its own matter: it is charged, and reaches its own limit. Current, and `usbnet` gave no sign of life since the attach began: it is hung, ended and counted, and
`net` is not charged. Only otherwise is it `net`'s (a start) or a matter of another MAC (a `REATTACH`). So a
`usbnet` that ends or hangs on every `ATTACH` reaches its limit, and `net` does not reach its own.

A pull is so at most one failure of the connection that went, which the next does not inherit. A record that
has left the list does not show a pull by itself (`xhci` takes it off when it resets a device too); `usbroot`
goes by the connection number, and neither `GONE` from the ring nor `usbnet` decides it. Uncounted ends cannot
follow each other quickly: `netroot` starts `usbnet` at most once a second. **At the limit** the port is turned
off until there is a new connection, as for a stick. These ends never count toward `netsup`'s own limit (5 in 10
minutes), which ends the network for good.

**The port.** `usb-net=` is a port path, as `usb-keyboard=` is, and by the same rule: the whole path, so a port
of a hub may be named; two words that differ, or one that is no path, name none. An adapter that comes up at the
other speed is on the connector's other port number: it is only listed, and the log is to say so.

`xhci`'s argument has no room for a second path. So the root task sets `NET_FOLLOWS` in it, and then makes the
unbadged call `NAME_NET` with the path's word. Until that call, or 2 s, `xhci` looks at no port, so no adapter is
listed before its port is known; a call that was not announced, or comes late, is answered `BAD`. A root task
that starts `xhci` again does the same again, and calls `NAME_NET` before its `PORT_OFF` calls. A port turned
off before the first look begins its time as an empty one (6.4) at that look, not at the call.

**What is under it, as built:**

- `ATTACH`'s answer carries the configuration value (bits 32 to 39 of word 0).
- An `IN` with a limit of 0 has no limit; a cancel, a close or a reset of the device ends it. Every receive and
  the interrupt transfer are posted so, or a quiet link would have all of them cancelled every 30 s.
- An interrupt and two bulk endpoints in one session, and a transfer of no bytes out, work against the fake
  controller, and the bulk transfer of no bytes and the interrupt transfer against QEMU's.
- Pools are 128 KiB each way, not the 256 KiB of 6.2; the slots above fit. `usbnet` takes one of 3 sessions.
- A second stack may attach after the first has gone, as to the other network drivers. It gets nothing that `usbnet`
  had received before its `ATTACH`, also what was still in the session's ring. `usbnet` waits 30 s for one, and
  does not see that the adapter left until the next `ATTACH`.
- A send that ran out of its time having moved part of its bytes, or all of them and not the packet of no bytes
  that ends them, is recovered as a failed one. One that moved none is not counted: there may only be no cable. **Limit:** an adapter that takes no byte of any send, with
  its link up, is not recovered; frames to it are lost, 5 s for each.

**Joining it** (built, in `full`: `nacre_supervise::adapter`, `root/netadapter.rs`, `root/usbnetlink.rs`). Who holds
what, what each end does, the choice of network, room and boots are in `docs/design-one-kernel.md` 10. Here is
what crosses between the two supervisors, and what each owes `xhci` and `usbnet`.

One endpoint, one direction. `netroot` calls, `usbroot` receives. Neither waits for the other without a limit:

- `netroot` asks every second, and when `usbnet` has ended; its call has a deadline of 5 s.
- `usbroot` looks at the endpoint with a receive that does not wait, at least every 250 ms, and takes one call a
  look. It makes no call to `netroot`. It answers with the reply object it has for its drivers' reports, so it
  answers one call before it takes the next.
- **The answer is not always at once.** A `HERE` first calls `xhci` (2 s each, repeated once), and reaping a
  driver can take 10 s, so `netroot`'s 5 s can have passed. If the reply fails (`GONE`, `REFUSED`), `usbroot`
  deletes both capabilities and does `UNBIND`, and nothing is counted. An `ASK` that names no session, or an
  older one, while a session is current means the same; it is answered `LATER` until a new `BIND` works.
- **`LATER` is never said of the current session**, also not to `READY`: `netroot` takes it as `NONE`. For a new
  offer it is said, among other times, while the keyboard driver starts or a disk driver starts that is
  not waiting on an empty card reader. An empty reader can wait for the whole boot (its deadline is never), and
  must not hold the network back. An `ASK` that names the current session is answered `SAME`, and reports are
  taken, during a start too.
- A report is sent again until it is answered. `usbroot` acts on a session once: a report of a session that is
  not the current one is ignored.

| `netroot` says (`ADAPTER`: a word of what, a word of the session) | |
|---|---|
| `ASK` | Nothing to report |
| `READY` | The session's `usbnet` has started: `Stick::ready(now)`. The record is clean only after the healthy time (60 s) |
| `COUNT` | It ended: one failure ("What counts") |
| `FREE` | It ended and is not counted |
| `LEAVE` | The network is given up for the boot (no instance number of `net` is left; restarts used up set the connection aside the first two times, and give up for the boot the third, `docs/design-one-kernel.md` 10.3): `UNBIND`, and offer nothing more |

| `usbroot` answers | |
|---|---|
| `NONE` | No adapter: what `netroot` holds is gone. So does `HERE` say of an older one |
| `SAME` | The session `netroot` named is still the current one |
| `HERE` | A new session: its number, and two capabilities |
| `LATER` | Ask again |
| `OFF` | The port is off until a new connection |

- **The session** that `HERE` carries is bound for this call: `BIND` with a badge never used before, then the
  badged endpoint (`SEND` and `GRANT`) and the doorbell bit of the place `BIND` answered (`SIGNAL`), moved in the
  reply. The number is
  the badge, so it is new across instances of `xhci`. `usbroot` binds only when asked.
- **`UNBIND`** is `usbroot`'s: on `COUNT`, `FREE` and `LEAVE`, and when the list no longer shows the adapter the
  session is of. That last one `usbroot` counts itself, as for a stick (reset or taken out, it is one failure of
  its connection, which the next does not inherit), and the session is then not current, so `netroot`'s report
  of it changes nothing. `xhci` keeps the old session's place until its memory is gone: with a keyboard and a
  stick a new `BIND` is answered `FULL` until then, which is "later".
- **A device that reconnects by itself** is a new connection each time and starts clean: no limit of failures is
  reached. What bounds it is the rate: `netroot` asks once a second and starts `usbnet` at most once a second,
  `xhci` settles a connection before it lists it, and `BIND` is `FULL` while old sessions' places are held.
- **`PORT_OFF`** is `usbroot`'s, at the limit. DMA faults turn the adapter's port off after the stick's (6.5).
- **Who is wrong.** A `netroot` that lies can use this one adapter as `usbnet` may, ring `xhci`'s bell, and get
  the port turned off; the badge takes `ATTACH` alone, so it cannot list, bind or turn off a port. A silent one
  leaves the session bound and costs nothing. A `usbroot` that lies can give `netroot` a capability that is not
  `xhci`'s, and `usbnet` then lends it its own ring and nothing else; or offer sessions without end, which the
  once-a-second limit bounds. A silent one costs `netroot` 5 s a call; the network goes on as it was. `netroot`
  deletes capabilities that come with any answer but `HERE`.

**`netroot` and `usbnet`.**

- Start: argument, the interface (which `usbnet` does not use: `ATTACH` tells it). Slots (`link::usb::adapter`):
  `XHCI` 0 the badged endpoint, `DOORBELL` 1, `SERVICE` 2 the endpoint `netroot` keeps for the whole boot, as
  for `vnet`, `REPORT` 3, `ALIVE` 4. A budget of 1 024 pages.
- `REPORT` is received in slices, with `netroot`'s other events looked at between them. `READY`: then, and only
  then, `net` is started or sent `REATTACH`. No `ALIVE` is promised before it: `ATTACH` to `xhci` takes up to
  10 s and the adapter's start up to 10 s more, so the limit for `READY` is 25 s.
- `ALIVE` (at least every 0.5 s) is watched only while a stack is attached. Two looks, 3 s apart, without it:
  hung, ended.
- `netroot` ends `usbnet` with no `SHUTDOWN`: it holds no device and no DMA space, and `SHUTDOWN` is taken only
  while it waits for a stack. It ends it when the adapter is `NONE` or `OFF`, since a `usbnet` that waits for a
  stack does not notice.
- **When the link to `usbroot` is gone**, nobody will say `NONE`. `netroot` keeps its own copy of the badged
  endpoint while `usbnet` runs, and once a second makes a `CALL` on it with a deadline of 0, which delivers
  nothing: `TIMED_OUT` says `xhci` lives (it alone holds `RECEIVE`, and a closed endpoint is looked at before the
  deadline). Anything else: `netroot` ends `usbnet`, tells `net` the link is down, and there is no adapter for
  this boot. The doorbell says nothing here: `usbroot` made it.
- **With no card**, `netsup` starts with no function and no BAR (`Hardware` and the hello to `netroot` have both
  now), and a start that waits for an adapter is not a failed one. While there is no `net` yet, `netroot` answers
  its clients "no adapter", with the port it waits for, also during its own waits (the 25 s for `READY`). The
  shell's network command says which port.
- **Another MAC, or a `REATTACH` refused,** restarts `net` through `nacre_supervise` without counting against it:
  one can replug adapters for ever.

**`usbroot` and `xhci`.** If `usb-net=` names a path: `NET_FOLLOWS` in the argument, then `NAME_NET` with
`PortPath::word`, before the `PORT_OFF` calls and the first `LIST`, in every instance. `NAME_NET` answered `BAD`:
said, and not tried again for this instance; sticks and keyboards go on. A `LIST` during the hold is empty and
says nothing. An adapter is the record with an `Ecm` or `Ncm` interface on that path, `Bound`. On that path no
storage interface is bound (the port was named for a network adapter), so a configuration with storage that
comes before the adapter's does not hide it.

**Keyboard**: HID boot protocol only: 8-byte reports, no report descriptor parser. `usbkbd` compares two
reports, makes press and release codes, and repeats a held key itself. Keyboards without the boot interface are
refused. Lamps are set through the control pipe.

### 7.5 `usbfat`, as built (first part of U8)

The program (`user/src/bin/usbfat.rs`), its logic and `REPORT` (`report/`). On a stick it is beside `usbdisk`
(below); it is also run alone on a virtio-blk disk in a test kernel (`usb-write` without `usb`; boot lines
`x86-usbfat-report`, `-refused`, `-cut`). No other
build has the program: `scripts/test-matrix.py` refuses any other kernel that holds its name.

- **The messages** are one call each, with no capability: `OPEN` (a name), `APPEND` (at most 24 bytes, in the
  message's words), `FINISH`, and `DROP` (a badge), which only root's badge may send, after it saw a sender end.
  Badge 0 is refused. The answer's label says what happened; `Status::say` in `report/` has the words for a
  person.
- **The text** may hold printable ASCII, tabs and line ends. Any other byte, or a byte over 256 KiB, gives the
  whole report up. None of it is logged.
- **One report at a time.** Another sender is told "busy" until the first finishes, root drops it, it has been
  idle for 60 s, or 180 s have passed since its sender first opened it. Opening again does not start that time
  again, and a sender whose report ran out of it is refused until `usbfat` starts again or root drops it. The time
  ends with the report: when it is finished, refused for a byte or its length, or dropped. The report is held in
  memory until `FINISH`, so a dead sender leaves no file.
- **Counts.** 16 reports of one badge, and 64 of all of them together: those saved and those refused for their
  own text, not those the stick failed. Root's badge has neither a count nor the 180 s. `usbfat` keeps the counts,
  so on a stick (below) they begin again with each new one: when the stick is put in again, or its driver or
  `usbfat` started again. **For later:** once real programs send reports, the root task has to keep the counts, or
  they limit nothing across a boot.
- **The name** is 8.3 and ends in `.TXT`, so a sender cannot make a file that a computer runs. Root chooses any
  such name; every other badge's must begin with `NR`. A list of forbidden names cannot be complete: systems
  read many text files of a stick or a boot medium when they start (`CONFIG.TXT`, `SSH.TXT`, `USERCONF.TXT`,
  `AUTOBOOT.TXT` among them), so a program gets a space of names that none of them reads. A name is never one
  that is taken: `NR.TXT`, then `NR1.TXT`, to `NR999.TXT`, the taken ones found with one look at the root
  directory. A name that only the creation finds taken (another file's long name) costs a pass over the
  directory: after 8 of those the report is refused ("every name is taken").
- **The volume** is looked for at each `OPEN` and `FINISH`. A GPT with more than 128 entry slots, or more than 16
  KiB of entries, is not read. `NACRE.RPT` on an EFI system partition alone is answered "this is a boot stick".
  Before anything is written the disk is asked to flush: one that has none is refused, a write would leave it
  marked dirty; a flush that fails is the stick's failure. Then the session is narrowed to the partition (`DERIVE`), so the driver refuses a write outside it.
- **The session** takes transfers no larger than `INFO` says, sends `OPEN` again before the next look if it could
  not be widened, asks `INFO` again at each look for the volume and each time it is opened again, and ends the
  program if the size or the block size is another.
- **"Saved"** means written, flushed and read back equal. The read-back may be answered from the stick's own cache,
  so it does not prove what is on its medium. Once the file is written, a read-back that fails is never told as "no
  stick". A failure after a write was asked for, even one that was not answered, says that the stick may need a
  check on another computer.
- **A power cut** can leave the volume dirty. The next report is then refused until another computer has checked
  the stick, also when the file is not on it at all. The `x86-usbfat-cut` line kills QEMU, which is not a power
  cut: the host keeps what was written and not flushed. The loss of unflushed writes is what
  `fat/tests/power.rs` covers.

#### On a stick (the join)

In the kernel with `usb` and `usb-write` the root task starts one `usbfat` for each `usbdisk` that serves
(`user/src/bin/root/usbsaver.rs`).

- **One pair for each stick.** `usbfat`'s block session is on its `usbdisk`'s endpoint, with `WRITER_BADGE`, and
  nothing else holds that badge. Both end together: when the stick goes, when either ends, and with `xhci`. So a
  stick exchanged for one of the same size is seen by a new `usbfat`. `usbfat` is the only client of the stick.
- **`REPORT` has one endpoint for the whole boot**, so that a sender keeps its capability from one stick to the
  next. The root task makes a sender's capability, with a badge of its own (not 0, not 1). While no `usbfat` runs
  it answers there itself, "no stick", within half a second; while `xhci` is being started again a call waits.
  A report that was open ends with its `usbfat`: the next call is answered "no report is open".
- **Answers.** `OK` only as below ("saved"). No stick, no `NACRE.RPT`, write protected, full, dirty: the status of
  that, and the sender may send again. A stick pulled or a driver ended under a report: the root task ends the
  driver first and gives `usbfat` 5 s to answer (it finds its disk gone). If `usbfat` itself ends, the sender's
  call ends and its library says "may or may not be on the stick" (`Status::Unknown`), as when it gets no answer
  in time. A sender should give a call 150 s: each of `usbfat`'s calls to the disk has 45 s, and a report takes
  several. An answer after "may or may not be", or after "may not be on it", does not say the report is missing:
  sent again it can become a second file, with the next number. It never replaces one.
- **A `usbfat` that does not finish** is ended. It says between requests that it is alive (at least each second
  when idle); one that is silent for 150 s, hung or at a request without end, is ended with its driver, which
  counts against the port.
- **After a call that timed out** `usbfat` neither touches its buffer nor asks anything until a new `OPEN` has
  been answered: the driver may still be copying.
- **What counts against the port** (6.5): a save that is refused or fails counts nothing by itself. The driver
  ending counts, as before, and so does `usbfat` ending. A driver that lost writes ends (7.6), so a flush that
  the stick failed is counted, although the transport did not fail.
- **The stick is not looked at by the root task.** The read test and the reads of a stick served again (U5, U6)
  are for the scripts' pattern and are not in this kernel.
- **Capability places.** The root task has 32. In this kernel it deletes the device control, the entropy and the
  clock capabilities once the controller is claimed, which nothing here uses again, and the boot options' image
  once it is read. Measured with the test's sender, three places are left at the lowest (`x86-usb-join-kill-xhci`).
- **One program sends:** the root task of the kernel `usb-save` (10.7), with its own badge on `REPORT` (the
  supervisor's, which has no count and no time). The other sender is the test's (`usb-report-test`, `usbsender.rs`).

Boot lines (daily): `x86-usb-join-report`, `-refused`, `-pull`, `-kill-usbfat`, `-kill-usbdisk`, `-kill-xhci`, `-hang`, `-product` (which proves only that `usbfat` starts for
each stick and that nothing is written without a sender). Each
begins with a stick without `NACRE.RPT`, which must stay byte for byte what it was.

### 7.6 `usbdisk` writes, as built (second part of U8)

Only the kernel built with `usb` and `usb-write` together has it: `xhci` and `usbdisk` able to write. `usbfat`
is started beside each `usbdisk` and holds the badge that may write (7.5). In the kernel with `usb-write-test`
there is no `usbfat`: the root task's test holds the badge. `usb-write` turns `usbstor`'s `write` feature on. Without it,
`usbdisk` is as in 4.4, and no code that can send a `WRITE` is in the image.

**Who can write.** One badge, `nacre_blk::WRITER_BADGE`. *(In the kernel `full-pearl` only, and not with `WRITER_BADGE`, which does not exist there: the badge of a stick's own file service, `PINNED_BADGE`, writes inside the range its pin binds and where the pin's `write` word is set, through a writable range that only the root task can ask for; `nacre_blk::pearl_may_write`, docs/design-pearl-sticks.md 7.1. Every other build is as written here.)* A badge is set once, on a capability derived from the
endpoint without one, and only the root task ever holds that: it keeps none that receives, and `usbdisk` makes
none. `blockserve` asks the driver for each call which disk its badge has. A client of any other badge has a
read-only disk: the same `INFO`, and `READ_ONLY` for `WRITE`, `WRITEV`, `FLUSH` and a `DERIVE` that may write.
`block` and `nvme` answer as before. The right is over the whole disk: that nothing but the report's volume is
written, and only a stick with `NACRE.RPT`, is `usbfat`'s doing (5.2), which also narrows its session.

**A write** goes to the stick in pieces of 64 KiB, each copied whole out of the client's buffer before it is
sent, and each command sent once. All of one call shares the 40 s: a command is begun only with its 10 s and the
9 s of a recovery left, and a `CLEAR` begun at the end has its 3 s. A further extent of a `WRITEV` that has not
that is not begun (`AGAIN`: the client sends the rest). One transfer that uses the call's time up gives the disk
up, as for a read. The one command sent twice is one that a stick refused before it took any data, because it
was still waking (`usbstor`, "What common sticks do wrong").

**`FLUSH`** is `OK` only after `SYNCHRONIZE CACHE` passed. A stick without it answers `UNSUPPORTED`; its `INFO`
still has the flush flag, which says that the call is taken. `usbfat` flushes before it writes anything, and so
refuses such a stick. **A write-protected stick** says so in `INFO` to every client. **Writes that may be lost**
(a flush that failed with writes waiting, a command whose end is not known), whether a write, a flush or a read
found it, and **a transport fault under a `WRITE`**, in its command, data or status, end `usbdisk` after the call
in hand. A read that finds such a loss is answered `GONE`, not with what may be old data. Then the clients get `GONE`, the next instance resets the stick, and the supervisor counts it (6.5).

**What is on the stick.** Nothing is durable before a `FLUSH` that answered `OK`.

| After | On the stick |
|---|---|
| `FLUSH` answered `OK` | Every write answered `OK` before it, if the stick is honest |
| `WRITE` answered `OK`, no flush | Each block old or new |
| A write answered with an error, a time-out (`TIMEOUT`), a pull (`GONE`), or `usbdisk` ending in the middle | The pieces before the one that failed are written; its blocks may be old, new or part of each; none after it was sent. Nothing is durable without a flush |
| The client's buffer gone in the middle (`GONE`) | Whole pieces copied before; of the piece that was being copied, nothing |
| A write past the end, a refused one | Nothing of it |
| `AGAIN` for a vectored write | The extents before the one named; it and those after it were not begun |
| `usbdisk` or `xhci` started again | Nothing is written again |

**The test that writes** is in the root task only with the kernel feature `usb-write-test`, which is `usb`,
`usb-write` and the test. It runs
after the read checks, and not if one of them failed.

Boot lines (daily): `x86-usb-write` (the image compared byte for byte), `-protect`, `-unsigned` (the root task's
test overwrites the stick, so it writes nothing unless sector 12600 says that it may), `-flush` (QEMU's `blkdebug`
fails the flush) and `-pull` (in the middle of a 2 MiB write, held to 2 MiB/s).

## 8. Tests

### 8.1 What was tried for this note

A script drove QEMU 11.2.0's `qemu-xhci` and `nec-usb-xhci` on the qtest and monitor sockets, with no guest. It
enumerated a stick, a keyboard, `usb-net` and a hub with a stick behind it, and the MSI-X message arrived. The
two models behaved alike; only their ids and the NEC's extra MSI capability differ.

| Seen | What it means for the driver |
|---|---|
| Devices that were there from the start gave **no port event** after Run | Look at every port once. Never wait for the event |
| `INQUIRY`, capacity, a 64 KiB read and `SYNCHRONIZE CACHE` work. The first `TEST UNIT READY` fails with "unit attention" | Ask again before giving up |
| An unknown command gives status 1 in the status block, no stall | Real sticks may stall instead. The fake does both |
| A key pressed through the monitor arrives as two 8-byte reports | `usb-kbd` can be tested in full |
| A keyboard pulled with a transfer waiting, a stick pulled between two halves of a write: a port event, and **the transfer is never answered**. Disable Slot is | Removal is driven by the port, and `xhci` answers what was in flight (6.4) |
| `usb-net` takes class requests that it does not implement; `usb-storage` stalls `GET_STATUS` of an interface | The harness's control stall is the stick's |
| `sendkey` holds the key for 100 ms: its release is a second report, that much later | The harness takes both before it goes on |
| `usb-net` has RNDIS in its first configuration, of value 2; ECM is in the second, of value 1 | The configuration is chosen, not the first taken (7.4), and set by its value, not its index |
| `usb-hub`'s hub descriptor has 10 bytes for 8 ports: its power mask has one byte where USB 2.0 (11.23.2.1) has two | U9 must not require the mask |
| `usb-hub` is full speed, and there is no other hub | Transaction translators, high-speed and USB 3 hubs run only against the fake |
| The script did not clear a ring when a slot number came back. The controller then ran the old device's requests on the new device | Zero every ring before its slot is used again. The fake checks it |

### 8.2 Layers

| Layer | What | Where it runs |
|---|---|---|
| Host tests | `usb`, `usbstor`, `fat`, `usbnic`: tables of good and bad input | Pull requests, seconds |
| Fake controller | `xhci/src/fake.rs`: runs our rings, answers wrongly on demand: 64-byte contexts, 34 and 1 023 scratchpads, a firmware that does not let go, lost events, a halted endpoint, a stale cycle bit | Pull requests, seconds |
| QEMU's model, no guest | `xhci/tests/qemu.rs`, as `igb/tests/qemu.rs`: the qtest socket with `-accel tcg` and a halted processor, since Ubuntu's QEMU 10.2 has no `-accel qtest`. Real stick, keyboard, hub, `usb-net`; plug and unplug through the monitor | Pull requests, beside the `igb` step (`.github/workflows/ci.yml:270`); under a minute **(estimate)** |
| Fuzz | `usb_descriptors`, `usb_control_filter`, `xhci_events`, `usbstor_answers`, `fat_volume`, `cdc_ncm` | The nightly run |
| Boots | Below | The daily run |

**Boot lines**, all with `intel-iommu`, 1 and 4 cores where it matters:

| Line | Checks | Stage |
|---|---|---|
| `usb-list` | Stick and keyboard are listed; nothing is bound; 0 DMA faults | U4 |
| `usb-read` | A file on a stick is read; the image is unchanged | U5 |
| `usb-pull`, `usb-kill` | The stick is removed through the monitor during a read, and put back. `xhci` and `usbdisk` are killed by seed, as in the network lines | U6 |
| `usb-report` | A report file is written; the host reads it and checks the volume. With removal in the middle: old or new, never broken | U8 |
| `usb-kbd` | A line typed through the monitor reaches the shell; a second keyboard on a port that was not named types nothing | U9 |
| `usb-net` | DHCP and one fetch over ECM; `pcap=` shows the frames | U10 |

Eight boots or so of about 30 s: 4 to 6 minutes a day more **(estimate)**. A pull request that touches USB runs
its own lines by hand, as is the habit. The `pcap=` property of QEMU's USB devices records the traffic; a check
reads it to prove that a read-only build sent no write command (`START STOP UNIT`, 1Bh, is one of its own).

**Only real hardware shows** the firmware hand-off and SMIs, scratchpads in use, real times, power, link errors,
sticks that break the rules, NCM, MSI without MSI-X, and a hub's transaction translator.

## 9. Why QEMU needs no rule change

`qemu-xhci` is a single function on the root bus, which the rule hands out today, confined (`docs/iommu.md`
11.4). Most boot lines have two: OVMF's, with the boot stick, and one for Nacre at a lower address, since root
takes the first of class `0c0330` that the rule allows. One takes over the boot stick's own controller.

## 10. The laptop

Sections 10.1 to 10.4 are the plan as it was written before the first run. What the laptop did is in 10.6.

### 10.1 What is in the way

`00:14.0` shares its device with shared SRAM and the Wi-Fi, `00:0d.0` with Thunderbolt
(`docs/design-laptop-network.md:46`). Both are refused as `MultiFunction` (`iommu/src/rule.rs:390`). That is
right as the rule stands: the functions could reach each other without the IOMMU seeing it.

### 10.2 Steps

1. **The owner decides the shared-groups note** [2]: its stages G0 to G2 let the owner name `00:14.0` with its
   two siblings held off. They need ABI 4.3. That is that note's change, not this one's.
2. **Its G3**: a stick that claims `00:14.0` and only reads registers. It gives the real values of 2.6 and shows
   whether firmware let go. EDK II halts the controller and gives it up at the end of boot services [7]. The
   laptop's firmware is Lenovo's: **(unverified)**.
3. **List only** (U4's program on the laptop): the first run that writes registers. It shows the devices on the
   screen.
4. **Read a stick**, then **write one report**, to a second stick with `NACRE.RPT` on it.
5. **The boot stick** as the target, when 4 has worked several times.

**Step 4 needs one more decision.** The shared-groups note says that storage drivers refuse a `SHARED` function
(its 6.3). That protects pools. A report on a FAT stick is a smaller thing: we propose an exception for
`usbdisk` with `usbfat` as its only client, never for a pool.

### 10.3 What may go wrong

| Risk | Answer |
|---|---|
| **The boot stick is on this controller.** After the take-over the firmware cannot reach it | Nacre is in memory by then and needs the stick no more. The file is written by our driver or not at all |
| Firmware left "SMI on PCI command" or "SMI on BAR" on. The kernel writes both when it hands the function out, **before** the driver's hand-off | Firmware should ignore it. If the machine hangs at the claim, this is the first suspect. If firmware does not let go, we take the controller after 5 s and clear these switches |
| The firmware's keyboard emulation uses the controller | The built-in keyboard is PS/2. After the hand-off, a USB keyboard is dead until `usbkbd` |
| No function-level reset, and D3 does not reset it either [2] | `HCRST` and a reset of each port. If the controller is stuck: power off |
| The camera, Bluetooth and perhaps the fingerprint reader are on the same controller **(unverified)** | Listed, never bound. They lose power management, no more |
| A write to the wrong stick | `NACRE.RPT`. No other volume is written. Internal disks are not on USB |

### 10.4 The reports, honestly

The report of 2026-12-25 was lost because the firmware had 82 of 245 KiB free and the kernel keeps 64 KiB back
(`kernel/src/arch/x86_64/varstore.rs:49`, `:264`). USB on the laptop is eight stages of this note (U1 to U8) and
four of the other (G0 to G3) away. That report also came from the kernel, not from a program (7.2). Something
smaller has to serve until then: a shorter report, or a smaller reserve. That is outside this note. **USB should
be built for its own sake, not as the quick repair.**

### 10.5 The report of an ordinary stick

The kernel `usb-report` (`usb` with no test) looks at sticks as they come: any disk, 512 or 4096 bytes a block,
any size. It prints, in lines that start `usbr:`:

- every xHCI controller the kernel lists: handed out and confined, trusted by a boot option, or **refused, with the
  reason in words** (`PCI_INFO` gives the number; one it has no words for is printed as the number);
- then, for each controller handed out confined, one after the other: the values of 2.6 that a program can see
  (version, ports of each bus, slots, scratchpads, context size, address width, Legacy Support, whether the
  firmware let go and after how long, whether there is a message interrupt), every device (ids, class, speed; no
  serial number), why anything failed, and the DMA faults counted;
- for every stick with a disk: its blocks, the partition table, whether a FAT32 volume is there (no name or label),
  a timed read of up to 64 MiB and a checksum of the first MiB read twice.

The list is taken once `xhci` says that it has nothing left to list (`LIST`'s end, word 3) and has said nothing new
for 3 s, at most 40 s after its start; else the report says which port was still being looked at. What there is no
time for is named, a controller or a stick, and no more than 32 interfaces of a controller are listed. What is
behind a hub is listed with its path. It writes nothing: it is built without `usbstor`'s `write`, which its boot lines check by
the mark in the image (the writing test kernel is required to hold it) and by the commands sent. Every wait has a
limit, the whole ends in about two minutes, and `usbr: done` is the last line.

**Getting it off the laptop.** `scripts/laptop-stick.py --usb-report REVISION` builds the stick; it refuses an image
with either write mark. As with the NVMe report (`docs/laptop-measurements.md`), the kernel keeps the `usbr:` lines
and its own `pci` and `iommu` lines as they pass the console, saves them in the firmware's variables, restarts, and
at the next boot, while the firmware still runs the machine, writes `USBREPORT-<rev>.TXT` to the stick it was loaded
from. No system call changed. Where the whole report does not fit the free variable storage, the most important
lines are saved instead, at most 2 KiB, and the file says that it was shortened. The kernel's lines about the
firmware's switches (`pci usb-switches`) have a buffer of their own and stand first, in the whole report and in the
short one; a trace holds them too. A kernel not loaded from USB shows
the report on the screen only. **The device rule refuses the laptop's controller** (10.1), so today this report
would say that, with the reason, and look at no stick.

With `usb=off` in the boot options no controller is taken, and the report says that.

**A run that freezes leaves a trace.** The report is saved only at the end, so before each stage that could stop
the machine one variable (`NacreTraceA`, `B`, ...) is stored: before the claim of each controller; in the claim, at
its last line before it writes anything (the firmware's switches, `USBLEGSUP` and `USBLEGCTLSTS`, go with it, and it
says if what shares the device is about to be switched off); before the controller's driver starts (the hand-off);
before the halt and the reset; before the controller is started, from which on it reaches memory; before the first
look at the ports (the first port reset); before each stick; before the driver is ended; and before the report is
saved. A record holds the stage and what became known since the last one. The programs name a stage in a line that
starts `usbr: stage: `; the kernel, which already reads every line for the report, stores the record before the print
returns. No system call and no ABI changed.

**The claim reads the switches twice** (every kernel, `share::after_reading`). Storing a record is a call into the
firmware, which may take the controller back; so after the claim's last line every controller's switches are read
again, silently and under the lock the writes are made under, and if one is no longer let go nothing is written.

The next start that finds a trace and no report writes `USBSTOPPED-<rev>.TXT` to the stick, removes the variables
only once the file has read back, and runs nothing. The start after that runs the whole look again. A run that ends
removes its records; if its report cannot be saved, they stay, with one more that says so.

What the file cannot say: a freeze, a panic and the power button look alike in it, but for a panic whose first line
the kernel could still store. It stores a panic of any core's, made on that core's ordinary stack, outside a
firmware call and a record being stored; **every other panic is only on the screen**. The stacks of page faults, of
traps from programs, and of double faults, NMIs and machine checks (16 and 8 KiB) are too small for a call into the
firmware.

**A panic on a core other than 0** is stored by that core. The variable services are not tied to one processor: what
UEFI 2.10 forbids (8.1, "Runtime Services", the table of rules for reentry) is entering one while a call of them is
under way, and a run's records are already stored from whichever core printed the line. So core 0 is not asked to
do it: it has been stopped. The reporter sends the NMIs and waits its 10 ms first, as before, and another core than 0
stores only if every core it stopped has said so. A call under way, or a record half stored, on a core stopped in it,
is seen (`varstore::in_firmware`, the trace's own flag), and then nothing is called. A call that did not return would
cost only the halt: the panic is on the screen before it. The stage named is the last one
**stored**: later ones may be missing, and a freeze in the call that stores one is reported as the stage before. That
call may enter system management mode, where the firmware's USB code also runs. A freeze before the first record (the
kernel's own start) leaves nothing, and the next start simply runs.

**Storage.** A record costs its data and under 100 bytes of the firmware's; a run stores at most 24 records and
3 KiB of data, so under 6 KiB. The last record is kept for saying that later stages are not stored. None is stored
once less than 64 KiB (never touched), 5 KiB kept for the report and the record itself are free: the run says so and
goes on, and so it does if `SetVariable` fails.

**When the result is only on the screen, or lost.** The file is written only if the report gets from this boot to the
next. After these it does not: `SetVariable` or the read-back fails (the store is full or the firmware refuses), there
are no runtime services, the kernel was not loaded from USB, a panic, or a freeze. Saving may also use up variable
storage that a restart does not give back: about 9 KB a run in QEMU's firmware. The report prints the free bytes it
found. On the laptop: **one run, then look at that number before another**.

The short report does not help where the store has less than its 64 KiB reserve free. The shootdown measurement's
way out for that (branch `diag/shootdown-both`, `ce5b2a5`: the report kept in reserved low memory over a warm
restart) would be worth taking over only if the laptop says `NOT SAVED (too little free variable storage)`: it
rests on the firmware leaving memory alone, which no test here can show, and it is not built.

Boot lines (daily): `x86-usb-report-gpt`, `-shared` (its device's other function is held off), `-nec`, `-floppy` (two
sticks), `-empty` (4096-byte blocks), `-none`, `-hub`, `-bad`, `-pull`, `-file`, `-refused`, `-odd` (a stick that
cannot be served), `-short`, `-off`; and `x86-usb-trace-claim` (a shared device), `-driver`, `-reset`, `-start`,
`-stick` (stopped on the way), `-panic`, `-panic-ap`, `-panic-fault`,
`-done`, `-full` (a nearly full variable store). CI also builds the
stick and boots it (`scripts/test-laptop-stick.py --usb-report`).

### 10.6 The first run on the laptop

2026-12-26, one run of the `usb-report` kernel of `ddac1ed`. It only reads USB devices; the report was written by the
firmware, after a restart, to the stick it was loaded from.

**The controller `00:14.0`** (`8086:43ed`) was handed out as a shared function (`docs/iommu.md` 11.10), with
`00:14.2` (shared SRAM) and `00:14.3` (Wi-Fi) held off for that boot.

| What | Value |
|---|---|
| Firmware's hold | `USBLEGSUP` `0x01002201`: firmware does not own it. `USBLEGCTLSTS` `0xe0000000`: no SMI switched on. The driver's hand-off took 0 ms |
| State when claimed | `USBCMD` 0, `USBSTS` 1: halted |
| Capabilities | xHCI 1.20, 64 slots, 34 scratchpad pages, contexts of 32 bytes, 64-bit addresses, 64 KiB of registers |
| Ports | 22: USB 2 on 1 to 16, USB 3 on 17 to 22 |
| Interrupt | a message (MSI or MSI-X) |
| DMA faults | 0 |

**The devices:** the stick on port 1, at high speed; `06cb:00bd` on port 3; `04f2:b6be` on port 4 (five interfaces);
`8087:0026` on port 14, of the wireless class. The last three were listed and not served.

**The stick:** 122 880 000 blocks of 512 bytes, an MBR with one FAT32 volume. The first 64 MiB were read in 2028 ms,
33.0 MB/s, without an error. The first 1 MiB, read twice, gave the same checksum.

**Refused:** the other controller, `00:0d.0` (`8086:9a17`), for reason 13: `00:0d.2`, on the same device, is of a kind
that may not be switched off.

**What it does not show.** It is one run, on one machine, with one stick at high speed. Not tried on hardware: USB 3
speeds, hubs, pulling a stick out, writing, the keyboard, contexts of 64 bytes, a controller that firmware still owns.
That no DMA fault was counted does not show that functions of one device cannot reach each other.

### 10.7 The report saved to a marked stick

The kernel `usb-save` (`usb` and `usb-write`, no test) looks as `usb-report` does, and then saves what it said with
Nacre's own drivers: **this kernel writes to a USB stick**. It writes no firmware variable, keeps no trace and does
not restart. `usb-report` is as before and cannot write one; its image checks hold.

**What is written.** One new file, `USBSAVE.TXT` or the next free number, on the one stick that has `NACRE.RPT` in
its root (decision 4), through `REPORT` and `usbfat` (7.5): nothing is replaced, "saved" means flushed and read
back. The look is over, with every controller's driver ended, before anything is written, and it stays read-only:
each stick is read for the mark like the rest (`nacre_report::marked`). Then the root task starts the driver of the
marked stick's controller again, `usbdisk` with the client that may write, and `usbfat`, sends, and ends them all.

**More than one marked stick**, on any controllers: nothing is written, and the last line says to leave one.
`NACRE.RPT` on an EFI system partition alone is never written, and is said.

**A stick that could not be read for the mark** may be a second marked one, so nothing is written and the last line
says that: a read that failed or ran out of time, a driver that did not start or did not answer, a block size that
is not read, a disk that could not be opened, no time left for it. An empty drive and a stick that was taken out do
not count, but one taken out while it is being read does refuse. **Not counted either**, because no stick is seen
there: a controller that is refused or had no time, one whose driver did not start or ended before its list settled,
a port that was still being looked at, a hub port that was given up or is below the fifth hub, a device past the
list's end, a listed device the driver cannot bind. **A marked stick put in after its controller was looked at does
not count and is not written.**

**The same stick.** Between the look and the save the controller's driver is ended, so a stick can be exchanged
unseen. The look keeps of the marked stick its number of blocks, its block size and a digest of its first block and
of the marked volume's boot sector (the volume's serial number is in there; it is only compared, never printed).
The new driver's disk is read again, by the root task with a badge that reads only, deleted before `usbfat` is
started; different or unreadable, nothing is written. Two sticks that are copies in all of these are not told
apart; two new sticks of one make may be byte-equal until one is formatted. The root task's read session stays in
`usbdisk` until it ends; nothing can call on it.

**What the file holds.** The look's own lines, without stage lines, and `report: end`; at most 32 KiB. A line
that does not fit is left out, which the file says and, after `SAVED`, the last line too; room for `report: end`
is kept. **The
controller's details** (xHCI version, ports, slots, scratchpads, context size, Legacy Support, the firmware's
hand-off and its time, message interrupt or timer) are asked of its driver with `ABOUT`, which only the root task's
badge may send: numbers in one message's four words, checked as input from a driver that is not trusted, and said
in the driver's own words (`nacre_usb::about`). **The kernel's lines, and what else the driver says** (why it gave
up, a port it could not list), **are on the screen only**: a program cannot read the kernel's, and nothing was added
to let it. The file says so. It names no serial number, label or file of a stick.

**The end.** The last line begins `SAVED` (with the name), `NOT SAVED` or `NOT CONFIRMED SAVED` (the stick may hold
it: no answer, a stick that failed or was pulled while written, a read-back that differs), with the reason in words;
without an answer it also says that the stick may need a check on another computer, for its driver may have been
ended in the middle of a write.
After it the root task only sleeps, so it stays on the screen; the owner holds the power button. Every wait has a
limit: the look's (10.5), and 200 s for the saving.

**The stick it was started from.** A FAT32 stick the `EFI` folder was copied onto (an MBR partition of type FAT32)
is an ordinary volume to `usbfat`: with `NACRE.RPT` it is written, beside `EFI` and whatever it holds. A stick
written from the image of `laptop-stick.py` has a GPT with an EFI system partition, which is never written: it is
refused as a boot stick. No rule of `usbfat` was changed.

**Building it.** `scripts/laptop-stick.py --usb-save REVISION`; it refuses an image without the writer, or with a
test's writer, sender or stop; the kernel does not build with a feature that makes it fault on purpose.

Boot lines (daily): `x86-usb-save-marked`, `-unmarked`, `-protected`, `-full`, `-pull`, `-two`, `-boot` (the MBR
boot stick, marked), `-boot-esp`, `-shared`, `-refused`, `-two-controllers` (a marked stick on each), `-unread`
(a second stick whose marked volume cannot be read), `-exchanged` (another marked stick, with another volume serial
number, in the port after the look), `-again` (a stick that holds `USBSAVE.TXT` and an older report: both stay, the
new one is `USBSAVE1.TXT`). Each compares every stick and the firmware's variable store
from the kernel's first line to the end: nothing but the new file changes.

**Run on the laptop, 2026-12-27** (`03c7c4a`, one boot). `USBSAVE.TXT` was on the stick afterwards, whole: 2 111 bytes,
to `report: end`. It was written through `00:14.0`, the controller of 10.6, to the stick the laptop was started from.
Read on another computer, the twelve reports the stick already held were unchanged, and that computer's check of the
FAT32 volume found no error. The look read 64 MiB at 32.9 MB/s (10.6: 33.0) with no error and no DMA fault. The last line on the
screen was not recorded, so that it said `SAVED` is not known. This is one stick and one small file.

### 10.8 The NVMe report saved to a marked stick

The kernel `nvme-save` is `usb-save` with the read-only NVMe report before the look (`docs/laptop-measurements.md`,
"The NVMe report stick"), and what it saves is that report, not the look's lines. **One start, no firmware variable, no
restart**: the report stick's firmware variables need free space that the laptop's store may not have.

**Order.** The root task starts the `nvme` driver in its report mode and nothing else, and waits for it to end (a driver
that does not end is ended; one that cannot be stops everything). Only then is a USB controller claimed. The driver is
given the device control, as on the report stick, and no capability of its own for one device: the control covers
every PCI function, so that it claims the NVMe one alone is its code. It has ended before a controller is claimed.
`xhci` is given nothing of the drive; the look and the save are 10.7's, with
every rule of its marked stick. The driver in the image is the read-only one: `scripts/laptop-stick.py --nvme-save`
refuses an image without it, with the writing or zeroing driver, with a gate's window, or without the writer of 10.7.
The kernel does not build with a shell, a test hook, another report or a writing NVMe driver.

**How the lines reach the root task.** A program cannot read the kernel's lines, and in this kernel alone it can read
some: the kernel puts each line of the driver (`nvr: `), and each line about PCI functions and the IOMMU that the report
stick keeps, into a ring of its own (`klog`), and lists it as the boot information's `log`, as a kernel with the shell
lists its whole log. No change of the ABI, and the ring holds those lines and nothing else, but for a mark
(`nvr-lost`) that the kernel puts there when it dropped a byte or cut one of them. The root task makes the text
(`nacre_report::nvme_report`), then deletes its capability to the ring, the driver's image and the marker.

**The file** is `NVMEREP.TXT`, then `NVMEREP1.TXT` and so on: `usbfat` makes 8.3 names only, so not the report stick's
`NVMEREPORT-<rev>.TXT`; the revision is in the first line. It has the lines that `laptop-stick.py` and the before and
after comparison read, and a run number (`run: `, the nanoseconds since the start) that tells two runs of one build
apart. **A report that is not whole has no `report: end`** (lines written over or lost, a byte dropped or a line cut,
no last line of the driver's, a drive not read to the end, more than the file holds): it says `INCOMPLETE` and why, and
`laptop-stick.py` refuses it. A drive that was not handed out is a whole report with no `status: complete`: saved, as it
says why, and refused as a window all the same.

**The end.** The line that begins `nvmesave: SAVED`, `NOT SAVED` or `NOT CONFIRMED SAVED`, with the file name or the
reason in words, is the last line. The report's pages then repeat every 12 s until the power button, each on a cleared
screen with that line at its top. **`SAVED` stands alone only for a report a writing stick can be made from.**
Otherwise the line goes on with `BUT` and what is wrong: the controller was not reset, a partition table's CRC is not
right, a hash line is missing, there is not exactly one Nacre partition, the drive was not read, or the report is not
whole. `laptop-stick.py` on the Mac has the last word: it checks more (the partition's bounds, overlaps, the pool, that the serial number and the namespace could be read).
If the driver cannot be ended, no controller is claimed, nothing is saved, and the pages repeat all the same.

Boot lines (daily): `x86-usb-save-nvme-saved`, `-unmarked`, `-two`, `-protected`, `-full`, `-taken`, `-pull`,
`-no-iommu`, `-laptop` (the marked boot stick on the second controller), `-shared`. Each has a drive laid out as the
laptop's behind a root port, which must not change: its contents, where it holds anything, and the commands it took.

## 11. Borrowed code

| Source | Licence | Use |
|---|---|---|
| OpenBSD `xhci.c` (3 376 lines), `umass.c` (1 837), `uhub.c` (611) [5] | ISC, BSD-2 | **Companion reading**: order of steps, waits, recovery |
| FreeBSD `xhci.c` (4 408), `xhci_pci.c` [6] | BSD-2 | Quirk lists. Its `if_cdce.c` has the 4-clause licence: not used |
| EDK II `XhciDxe` [7] | BSD-2-Patent | What firmware does before us |
| Crate `xhci` 0.9.2 | MIT or Apache-2.0 | Register and TRB types only, 5 dependencies, 30 lines with `unsafe`, last release 2023-07 |
| Crate `crab-usb` 0.12.1 | Apache-2.0 | A whole host stack: 21 600 lines, async, 17 dependencies, 234 lines with `unsafe` |
| Crate `universal_serial_bus_host` 0.2.0 | MIT or Apache-2.0 | Descriptors and enumeration as pure code, no dependencies, no `unsafe`. 43 000 lines, a week old |
| Linux and other GPL drivers | GPL | **Not opened, not used** |

**Our own.** Nacre has no foreign code at run time. The part a crate could take over, register layouts and
descriptors, is about 700 lines and is exactly what must be bounded our way. A BSD driver in C would need its
whole kernel around it. `universal_serial_bus_host` may serve later as a cross-check in host tests.

## 12. Stages

Each is one pull request. Sizes are estimates, code + tests. For comparison: `igb/` is 1 454 + 871 lines, its
program 820.

| | Stage | Lines | Useful by itself |
|---|---|---|---|
| U0 | `fat`: the defect of 7.2 | 20 + 60 | Yes: `esp` uses it |
| U1 | `usb/`: descriptors, requests, filter, binding rule; two fuzz targets | 600 + 600 | A tested parser |
| U2 | `xhci/`, first half: registers, hand-off, reset, rings, commands, ports; the fake; the QEMU harness | 1 000 + 900 | The harness starts QEMU's controller |
| U3 | `xhci/`, second half: contexts, enumeration, transfers, recovery | 900 + 800 | The harness reads a stick's descriptors |
| U4 | Program `xhci`, root's claim, kernel feature `usb`, the device list | 800 + 200 | A boot lists its USB devices |
| U5 | The pipe session, `usbstor/`, `usbdisk` read-only, `blockserve` without a DMA space | 1 100 + 700 | **A stick can be read** |
| U6 | Removal, port off, supervision and restart | 500 + 500 | It survives pulling and killing |
| U7 | `fat` block by block, partition tables, FSInfo, directory growth | 600 + 700 | Real sticks are understood |
| U8 | The `write` feature, `usbfat`, `REPORT` | 500 + 450 | **Reports on a stick**, in QEMU |
| U9 | Hubs, `usbkbd`, `KEYS`, the options | 650 + 550 | A USB keyboard |
| U10 | `usbnic/`, `usbnet` | 700 + 600 | `net` over an adapter |
| | Together | 7 370 + 6 060 | |

- U1, U2 and U7 do not depend on each other. U9 is two pull requests if hubs grow.

**U9 as built, hubs** (2.4). Boot lines `x86-usb-report-hub`, `-hubs`, `-hubpull`, `x86-usb-hub-kill` and
`x86-usb-kbd-hub`; hostile hubs in `xhci/src/hub_tests.rs`. A port is written as its path (`6.1.3`) in every
line. Not tried: a real hub, so no translator, high-speed or USB 3 hub. A slot that cannot be disabled behind
a hub is still counted against the computer's port above it.

**U9 as built, the keyboard part**. Kernel `shell-usb`: the
shell, `xhci` and `usbkbd`, no `usbdisk`; the root task supervises them after
the shell has started. `usb-keyboard=<path>` names a port as the list
prints it, of the computer (`2`) or of a hub (`2.1`), and no other (5.2). `usb=off` leaves the
controller alone. `usbkbd` alone holds the console capability badged for
`KEYS` (`docs/terminal.md`), send only; the root task keeps the original and
releases all keys whenever a driver is gone. The layout is US, the only one
the console has. A named port trusts whatever is plugged into it. The port
number is one of the first confined controller, the only one taken. The root
task supervises from its one thread: in this kernel it has nothing else to
serve. A thread of its own is due once sticks and the shell share a kernel.
- **The laptop** is a stage of its own (10.2), after U8 and after G0 to G3 of the other note: about 200 + 100
  lines, and the owner's time at the machine.
- Left by U4 for later: only the first confined controller is taken (the laptop's stage).
Since stage 3 of `docs/design-one-kernel.md` the kernel is `full`, not `shell-usb`: the
keyboard is beside the disk and the network, and a second copy of the root task's program
supervises it, started before the disk.

## 13. Decisions for the owner

1. **Build USB now, in QEMU?** Recommended: **yes, U0 to U8, then look again.** Cost: about 6 000 + 4 900 lines,
   nine reviews, and nothing on the laptop from it alone.
2. **Several programs?** Recommended: **controller with hubs, one program a class.** Cost: about 600 lines and
   one copy of the data more than one big program.
3. **What is bound without asking?** Recommended: **sticks, read-only.** Keyboards and network adapters only on
   a named port. Cost: a new USB keyboard needs a line in the options first.
4. **When may a stick be written?** Recommended: **only with `NACRE.RPT` in its root**, and only by a build with
   the write feature. Cost: one file to make once on each stick.
5. **Bulk-only transport alone?** Recommended: **yes.** Cost: fast USB disks run slower, and the few that speak
   only UAS do not work.
6. **File names?** Recommended: **8.3 names in a folder**, no long names, no exFAT. Cost: plain names; large new
   sticks must be formatted as FAT32.
7. **Fix the `fat` defect now**, apart from USB? Recommended: **yes** (U0). Cost: one small pull request.
8. **Keyboard before Ethernet?** Recommended: **yes**; hubs come with it. Cost: an adapter for the laptop waits
   longer. If the wired port is not to be made to work, turn them round.
9. **The laptop's controller?** Recommended: **decide the shared-groups note on its own merits first**, then
   allow the exception of 10.2 for reports only. Cost: a confinement that rests on the sibling functions being
   held off.
10. **The laptop's reports until then?** Recommended: **a separate small fix**, not this work. Cost: the
    variables stay in use for some time.

## 14. Unverified

- The laptop's register values beyond those in 10.6: 2.6 has the datasheet's defaults. The second controller was
  not looked up at all.
- Behaviour with 64-byte contexts. QEMU has none, nor has the laptop. QEMU has no scratchpads either, and checks
  little: it resets at once, halted or not.
- Ubuntu's QEMU 10.2 was not run. The adapters' protocols (7.4) are taken over from the network note.
- The time limits of 6.3 without a section number are habit (OpenBSD's constants, our own sums), not
  specification. No slow stick was measured.
- All sizes, boot times and the speed of the extra copy are estimates.
- For U1 the descriptors and requests were checked against USB 2.0 chapter 9, USB 3.2 section 9.6, bulk-only
  1.0, HID 1.11 and CDC 1.2 with ECM 1.2 and NCM 1.0, all from usb.org. The rest of those documents, SCSI and
  UAS were **not** read; what this note says of them is from memory and from the sources in section 11. Of real
  devices only published `lsusb` listings were parsed, turned back into bytes, so lengths and order may differ
  from what the devices send; none was driven.

## 15. Sources

1. Intel, *eXtensible Host Controller Interface for USB*, revision 1.2, May 2019:
   <https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf>
2. `docs/design-shared-groups.md` on branch `shared-groups` (`496cf27`), not merged, not decided.
3. QEMU, `hw/usb/hcd-xhci.c`, `hcd-xhci-pci.c`, `hcd-xhci-nec.c`, `dev-storage.c`, `dev-network.c`, read at
   v10.0.0 for facts only (GPL: no code taken):
   <https://github.com/qemu/qemu/tree/v10.0.0/hw/usb>
4. Intel, *500 Series Chipset Family PCH Datasheet, volume 2* (636174), chapter 19:
   <https://cdrdv2.intel.com/v1/dl/getContent/636174>
5. OpenBSD: <https://github.com/openbsd/src/tree/master/sys/dev/usb>, `sys/dev/pci/xhci_pci.c`
6. FreeBSD 14.2:
   <https://github.com/freebsd/freebsd-src/tree/releng/14.2/sys/dev/usb>
7. EDK II:
   <https://github.com/tianocore/edk2/tree/master/MdeModulePkg/Bus/Pci/XhciDxe>
8. Crates: <https://crates.io/crates/xhci>, <https://crates.io/crates/crab-usb>,
   <https://crates.io/crates/universal_serial_bus_host>
