# A network stack

Status: **proposal**, 2026-12-21. Nothing here is built. Section 10:
**decisions 1 and 2 accepted by the owner, 2026-12-21** (one `net` service
first with a sans-I/O crate; our own `nacre-net`, smoltcp as a host-only test
oracle). Decisions 3 to 7 are still the recommendations; stages N0 and N1 do
not depend on them and have been started. Written against `60b4775` (`master`, after #15). The owner asked:
"let's start the networking stack".

Targets: QEMU first, a `virtio-net-pci` device behind the emulated VT-d on
x86-64 `q35` with UEFI. AArch64 shares everything except the device, which it
cannot be handed yet (section 2.2). Real network chips are a later stage,
named here and not designed (section 9).

Claims about the code cite `file:line` at `60b4775`. Claims about
specifications, QEMU or other projects that were not checked against a
document, a run or the source are marked **(unverified)**. Line counts are
estimates.

## 1. Summary

- **Three programs, not one.** A small driver, `vnet`, owns the virtio-net
  function and nothing else. A stack service, `net`, holds the protocol state
  and the policy. Programs hold **grants**: capabilities that name what they
  may reach. The function can be claimed once a boot
  (`abi/src/lib.rs:462-463`), so the part that owns it should be small and
  should outlive the stack. A stack that crashes is restarted. A driver
  that crashes costs the network until the next boot.
- **The stack is our own crate**, `nacre-net`: `no_std`,
  `#![forbid(unsafe_code)]`, no system calls, no runtime dependency, driven
  sans-I/O (`frames in, time in → frames out, events out`), so all of it runs
  on the host. smoltcp is the **test oracle**, a dev-dependency the host
  harness runs our TCP against. It is not a runtime dependency (decision 2).
- **No ambient network.** A program with no grant cannot reach the stack. A
  grant names a role (connect, listen, UDP, resolve), a remote prefix, port
  ranges and a socket quota. A grant is a badged endpoint capability
  (`docs/ipc.md` 4.2, `DERIVE` with a badge), and the stack keeps the tree
  of grants. Narrowing a grant is one call. Revoking it closes every
  socket made under it.
- **Everything reuses what the block path built**: the virtio transport of
  `nacre-blk`, moved into a `nacre-virtio` crate; DMA windows; the one message
  vector with a polling fallback; the `ring` crate on guarded access between
  the programs; a kernel feature that embeds its own image set, as `block`
  does. **No kernel change** is needed for x86-64 QEMU. Two small library
  changes are: a second buffer pool in `ring`, and the transport moved out
  of `nacre-blk`.
- **Offloads off.** No checksum offload, segmentation or mergeable buffers.
  One RX queue and one TX queue, 256 entries each, with 2 KiB buffers.
- **Tests without a network**: QEMU's user-mode network (slirp) for what the
  guest sees, with a host-side echo server and DNS responder. A packet
  capture (`filter-dump`) proves the egress rules from outside the guest. A
  host harness with a seeded lossy link tests TCP deterministically. Fuzz
  targets cover the frame parsers and the driver's used-ring checks.
  Everything runs on GitHub-hosted runners.

## 2. What exists, and what it means for networking

### 2.1 Built and reusable

| Piece | Where | Use here |
|---|---|---|
| Virtio vendor capabilities reported before the claim (`PCI_INFO` `which` 1 to 4) | `docs/virtio-blk.md` 1, `pci` `virtio` | Find the common, notify and device regions of a virtio-net function and refuse it without spending it |
| Refuse-before-claim, feature negotiation, common-config bring-up | `blk/src/admit.rs:52` (`decide`), `blk/src/regs.rs:61` (`bring_up`), `:129` (`queue_vector`) | The same for virtio-net, generalised from one queue to two (stage N0) |
| Split virtqueue layout, descriptors, notify address | `blk/src/virtio.rs:122-326` | Unchanged; moves to `nacre-virtio` |
| DMA space, windows of ≤ 512 pages, ≤ 64 windows, read-only windows | `docs/iommu.md` 11.4; `abi::dma::WINDOW_PAGES`, `WINDOWS` (`abi/src/lib.rs:668-670`) | Four windows: RX pool (device writes), TX pool (device **reads only**), two queues |
| One message interrupt per function, with remapping; else poll | `abi` `MESSAGE` (`abi/src/lib.rs:550-558`); `user/src/bin/block.rs:377-419` | Both queues on vector 0. Without a message, poll every 1 ms |
| A function behind a root port | `iommu/src/rule.rs` (K1), `docs/design-nvme.md` 12 | Lets QEMU put the NIC behind a `pcie-root-port` later. Not needed for the first line |
| The ring protocol: 64-byte descriptors, buffer pools, doorbell suppression, hostile-peer checks, loom model | `ring/src/lib.rs:1-9`, `ring/src/ring.rs`, `docs/ipc.md` 4.8 | Driver ↔ stack, and stack ↔ each client |
| Guarded copies of memory someone else pays for | `user/src/guarded.rs:1-40` (decision 52) | The stack maps each client's session memory (client-paid) and reads it only through `guarded` |
| Unmap notice on a mapping | `user` `map_with_notice` (`user/src/lib.rs:660`) | Tells the stack that a client ended. The file service needed a token for this (`docs/filesystem-service.md` 4). Here the client pays for the session memory, so the notice does the job |
| Badges on endpoint and notification capabilities | `docs/ipc.md` 4.2, 4.7; `user::derive` (`user/src/lib.rs:741`) | A grant and an exported socket are badged copies of the stack's endpoint. Doorbells are badged signal capabilities |
| A lock between a program's threads | `user/src/sync.rs` | Not used on the data path (section 5.6). Available if the design changes |
| Entropy and the monotonic clock | `user/src/entropy.rs`, `user::clock` (`user/src/lib.rs:583`), `docs/entropy-and-time.md` | TCP initial sequence numbers, ephemeral ports, DHCP `xid`, DNS IDs. TCP timers |
| A kernel that embeds its own program set | `kernel/Cargo.toml:28-34` (`block`), `scripts/test-matrix.py:107-145`, `:665-684` | A `net` feature, a `target/net` directory and its own matrix lines. `boot::MAX_IMAGES` (17) is not raised |
| QEMU with no NIC today | `scripts/run-x86_64.sh:9`, `scripts/test-matrix.py:535` (`-net none`) | The net lines replace `-net none` with one `virtio-net-pci` |

### 2.2 What constrains the design

1. **31 free capability slots a domain** (`abi::SLOTS` = 32,
   `abi/src/lib.rs:31`; `docs/limits.md` 1.2). A socket cannot cost a slot
   in the client or in the stack. Inside a session a socket is a **handle**.
   A socket becomes a capability only to be passed to another program
   (section 6.4). The stack's own slots set its session count (section 7.3).
2. **No `BIND`.** One thread cannot wait for calls and doorbells together
   (`docs/ipc.md` 4.7 names `BIND`, and `abi` has no such call; the file
   service's F-3). So the stack has two threads (section 5.6).
3. **8 DMA spaces in the machine** (`abi::dma::SPACES`, `abi/src/lib.rs:666`)
   and one hand-out of a function a boot. A NIC costs one space.
4. **AArch64 has no PCI functions and no SMMU** (`docs/iommu.md` 12.4,
   11.8). The DMA calls exist, but nothing is handed out. `virtio-mmio` is
   not behind the SMMU (`docs/iommu.md` 6), so the AArch64 device must wait
   for SMMUv3 (decision 6). The stack, the capability model and the
   loopback driver of stage N3 run on both architectures.
5. **The driver gets the whole device control today.** `root` lends
   `CONTROL_SLOT` to `block` or `nvme` (`user/src/bin/root.rs:968-982`), and
   that capability can claim any function. Section 4.1 proposes that the
   root task claim the NIC and hand the driver only that function
   (decision 5).
6. **The laptop's wired NIC cannot be handed out.** The 21A9's Ethernet is
   `00:1f.6`, Intel `8086:15f9`, class `02 00 00`. It is one function of
   the PCH's multi-function device 00:1f, so the rule refuses it
   (`Reason::MultiFunction`, `iommu/tests/rule.rs:243`, `:290`). Wi-Fi
   (`00:14.3`, `8086:43f0`) is refused the same way. Section 9.

### 2.3 What ARCHITECTURE.md already proposes, and where this differs

`ARCHITECTURE.md` section 10 ("Networking. Proposal") has a driver domain
that forwards frames to per-program rings by address, a network capability
that states what a program may reach, and **TCP/IP inside each program as a
library, first implementation smoltcp**. Section 5 argues for that ("Moving
the TCP stack into the program removes both the IPC and the shared attack
surface").

This note asks for a **stack service first** and keeps the library mode
open (decision 1). The crate is sans-I/O, so the same code later runs
inside a program behind a multiplexer. It also asks for **our own crate**,
with smoltcp as the test oracle instead of the first implementation
(decision 2). Both questions are the owner's. The note is written so that
either answer keeps the driver, the grants and the tests.

## 3. Threat model

From `ARCHITECTURE.md` section 3: the attacker controls any domain's code and
**all network traffic**, and in the DMA column a **hostile or buggy
device**. Here:

| Attacker | Can | Must not | How |
|---|---|---|---|
| The network | Send any frame at any rate: malformed, fragmented, spoofed, SYN floods, ARP spoofing, TCP injection guesses | Crash or wedge the stack; take memory beyond stated limits; read one client's data into another's buffer; inject into a connection without guessing a 32-bit sequence number in the window | Copy-then-parse; fuzzed parsers; fixed per-object limits; RFC 6528 ISNs and RFC 5961 checks (5.4); fragments dropped (5.2) |
| The device (or its driver) | Write any bytes into posted RX buffers and the used ring. Lie about lengths and ids. Never complete. Raise interrupts in a storm. Read every TX buffer | Reach memory outside the four windows; make the driver read outside its buffers; make the stack trust a frame | IOMMU windows; TX window read-only to the device; used-ring checks (4.5); per-wake work bound; the stack copies a frame before it parses it |
| A client of the stack | Call with any arguments. Rewrite its ring and pool at any time. Never take completions. Hold a grant and try to widen it | Reach a host, port or role its grant does not name; see another client's traffic; make the stack spend memory it has not paid for, beyond its grant's quota; stall other clients | Grants checked on every socket operation and every outgoing segment; guarded copies; quotas; per-session work bound per wake |
| The stack (compromised) | Everything the stack holds: every client's data in flight, every TX frame | Reach the device registers or DMA space; reach any client memory except session memory | Separate driver domain; the stack holds no device capability |

Not promised, as in `ARCHITECTURE.md` 3: availability against a flood the
link itself cannot carry; confidentiality of traffic from the device, the
driver, the stack or the network (encryption is the program's job, as TLS);
covert channels between colluding clients through shared queues.

The shared stack is **joint attack surface for every client**. A bug in TCP
state handling can affect all sessions. That is the cost decision 1 weighs.

## 4. The driver, `vnet`

### 4.1 Hand-over

Today `root` lends the whole device control (2.2 item 5). Proposed
(decision 5), with no kernel change:

1. `root` scans `PCI_INFO` for vendor `0x1af4`, device `0x1041` (modern
   virtio-net), and asks for `which` 1 to 4. It refuses without claiming a
   function that is `TRUSTED`, that has no common, notify or device region,
   or whose regions do not fit, using `nacre-virtio::decide`. Transitional
   devices (`0x1000`) are refused: the matrix uses `disable-legacy=on`.
2. `root` calls `PCI_CLAIM` and `DEVICE_MEMORY` for the BAR(s) the regions
   name. It starts `vnet` with the function capability, the BAR memory, a
   budget of 64 pages and the four region descriptions in one start
   message.
3. `vnet` maps the BAR and **resets the device first** (writes 0 to
   `device_status` and waits until it reads 0, ≤ 100 ms). The UEFI network
   driver may have left queues at physical addresses, and bus mastering is
   off until `DMA_ATTACH` (`docs/iommu.md` 12.2). It then negotiates
   features (4.2). If `VIRTIO_F_ACCESS_PLATFORM` is missing on a `CONFINED` or
   `WEAKER` device, it sets `FAILED` and ends. That spends the function,
   which is the price of reading the features after the claim
   (`docs/virtio-blk.md` 3 has the same order).
4. `DMA_CREATE`, then `DMA_ATTACH`. `vnet` waits for the stack's `ATTACH`
   (4.4), maps its pools, fills the RX queue and sets `DRIVER_OK`.

With `CONTROL_SLOT` still lent (decision 5 refused), `vnet` does steps 1 to 2
itself, as `block` does.

From N6 the root task keeps the function and BAR capabilities (the driver is
restartable), where this section had it keep none: `docs/restart-n6.md`.

### 4.2 Features

Read from virtio 1.2 section 5.1 when the code is written. Names are given
here so a reader can check them. Bit positions are not copied.

- **Required**: `VERSION_1`; `ACCESS_PLATFORM` unless `TRUSTED` (refused
  anyway).
- **Accepted if offered**: `MAC` (a MAC with the group bit set is refused,
  and without `MAC` the driver makes a random locally administered one from
  entropy); `STATUS` (link state, read by polling the config at 1 Hz, with
  no config interrupt); `MTU`, only to check that it is ≥ 1500. The stack
  uses 1500 whatever the device says.
- **Never negotiated**: `CSUM`, `GUEST_CSUM`, every `GSO`/`TSO`/`UFO`/`ECN`
  bit, `MRG_RXBUF`, `CTRL_VQ` and its sub-features, `MQ`, `RSS`,
  `EVENT_IDX`, `RING_PACKED`, `NOTIFICATION_DATA`. Without `GUEST_CSUM`
  every received frame comes with full checksums, and the stack checks them.
  Without `MRG_RXBUF` one buffer holds one frame.

### 4.3 Queues, buffers, windows

| Thing | Number | Memory | Window, device access |
|---|---|---|---|
| RX virtqueue (queue 0) | 256 entries, or the device's maximum if smaller (power of two) | descriptor table 4 KiB, available 516 B, used 2 052 B: 3 pages | read and write |
| TX virtqueue (queue 1) | 256 | 3 pages | read and write |
| RX pool | 256 buffers × 2 048 B = 512 KiB, 128 pages | the **stack's** budget | **read and write** |
| TX pool | 256 × 2 048 B = 512 KiB | the stack's budget | **read only** |

That makes four windows of 64. The RX and TX pools are memory objects the
stack allocates and passes to `vnet`, which `DMA_MAP`s them. Frames are not
copied between `vnet` and the stack. Each window holds its memory object
(`docs/iommu.md` 11.4), so a stack that ends cannot free a pool under the
device. Its windows go first.

A buffer is 12 bytes of `virtio_net_hdr` (always 12 with `VERSION_1`
**(unverified against 5.1.6)**) followed by at most 1 514 bytes of frame:
no VLAN tag, no jumbo frames. 2 048 leaves room and keeps buffers aligned.

Splitting each virtqueue into a device-read-only part (descriptors,
available ring) and a writable part (used ring) would cost two windows a
queue and protect nothing the IOMMU does not already protect. The driver
never reads back a descriptor or the available ring. So: one object per
queue.

### 4.4 The ring between `vnet` and `net`

The `ring` crate, one ring pair, `vnet` the server. Geometry 512 submit,
512 complete (≥ RX + TX buffers, so `vnet` never waits to post a
completion; header and rings 65 984 B, 17 pages, paid by the stack, which
creates the ring). Opcodes:

| Opcode | Who | Meaning |
|---|---|---|
| `ATTACH` | stack | inline: MAC wanted (0 = the device's), page counts of the two pools. With it, as a call (not on the ring), the two pool capabilities |
| `RX_POST` | stack | pool 0 (RX), offset, length 2 048: the buffer is the device's until `RX_DONE` |
| `TX` | stack | pool 1 (TX), offset, length 12 + frame. The stack wrote the header (all zero). `vnet` does not read the header (N2's one client writes it itself): **N3 must validate it, or write it itself, so that a header the stack writes is the all-zero one `TX_HEADER`; a nonzero `gso_type` or `flags` would ask the device for an offload that was never negotiated** |
| `RX_DONE` | vnet | `offset` is the buffer's start, where its 12-byte header is: the frame is at `offset + 12`. `length` is the frame's bytes after the header (14 to 1 514), not the used length. Dropped for want of ring room it is not sent, and the buffer goes straight back to the device |
| `TX_DONE` | vnet | offset |
| `LINK` | vnet | up or down, MAC, a reset count. The MAC is the one validated at bring-up, never read from the device again. A state, not an event: if the ring has no room, one is owed and sent when there is |

The ring crate has one pool, number 0, today (`ring/src/pool.rs:5-7`: "a
second pool changes only where this looks the region up"). The RX and TX
pools need different device access, so they must be two memory objects.
Stage N0 adds pool 1.

Completions the ring has no room for (`TX_DONE` after a reset, `LINK`,
`GONE`) are kept and sent as room appears; a full ring delays them and
never aborts a recovery. Only an `RX_DONE` is dropped, and its buffer goes
back to the device.

`vnet` checks every descriptor from the stack: the pool exists, the offset
is a multiple of 2 048 inside it, the opcode is one the stack may send, and
the buffer is not already the device's.
It keeps a 256-bit bitmap per pool for that last check. A stack that breaks
this rule is a protocol error: `vnet` resets the device and waits for a new
`ATTACH`.

### 4.5 What `vnet` checks of the device

On every used-ring entry, copied out once:

- `id` < queue size, and that descriptor is outstanding. Otherwise the
  device is broken: reset it (4.7).
- RX `len` ≥ 12 and ≤ 2 048. A frame shorter than 14 + 12 is dropped and
  counted. The header's `gso_type` must be none, and its `flags` are
  ignored (`DATA_VALID` would only mean something under `GUEST_CSUM`).
- At most **64 used entries per queue per wake**. Then `vnet` re-enables
  notifications, checks the ring again and, if there is more, yields with a
  zero-deadline wait (a busy pass yields the same way: it takes a pending
  wake and gives the core up). A device that completes without end cannot
  keep the driver's core.
- 64 consecutive wakes that find nothing to do are an interrupt storm: the
  message stays masked (not acknowledged) and `vnet` polls, 1 ms at first,
  doubling to 64 ms while nothing happens. The first pass that does work
  acknowledges the message again.
- When an RX batch breaks a rule at entry `k`, every buffer of entries `k`
  to the end that was already taken from the device is kept and given again
  after the reset: no RX buffer leaks.
- A device that holds TX buffers for 5 s with the link up is reset (4.7).

The kernel counts DMA faults per function and stops reporting a storm after
1 024 (`docs/iommu.md` 11.6). `vnet` reads `DMA_INFO` once a second. A rising
fault count is logged and, after 1 024, the device is retired.

### 4.6 Interrupts

`MESSAGE(function)` with interrupt remapping. The RX queue's vector is 0;
the TX queue's vector and the config vector are `NO_VECTOR` (`0xffff`). Without a message (`WEAKER`,
`NOT_PERMITTED`) `vnet` polls: it waits on its notification with a 1 ms
deadline. That is the `block.rs:377-419` pattern. TX completions are
suppressed (`VIRTQ_AVAIL_F_NO_INTERRUPT` on the TX queue) and reclaimed
when the driver wakes for RX or for a stack doorbell. RX interrupts stay on.
`EVENT_IDX` is a later tuning.

The BAR is mapped at a fixed address with the queue windows 128 MiB after
it, so a BAR over 128 MiB is refused with a clear error, by the root task
(the hand-over then stops; the function stays claimed and unused) and again
by `vnet` before it maps anything.

`vnet` waits on one notification with badged bits: 0 the device, 1 the
stack's doorbell, 2 the stack's unmap notice (the stack ended).

### 4.7 Reset instead of retire

A block driver retires the device on the first timeout, because nothing
resets a function (`docs/virtio-blk.md` 6). Virtio has its own reset: write 0
to `device_status` and wait for 0. That is not a PCI function-level reset,
and the function stays claimed. So `vnet`:

- resets the device and brings it up again (same windows, same pools) on a
  used-ring violation, a TX stall or a stack protocol error. It reports
  `LINK` with a reset count, and the stack sees a link flap;
- retires it (`GONE` to the stack, no further resets) after 3 resets in
  60 s, or if the reset does not complete within 100 ms;
- on the stack's unmap notice: resets the device (its pools are being
  unmapped, so posted RX buffers are now outside any window, and a DMA to
  them faults and is counted), unmaps the old windows and waits for a new
  `ATTACH`. **A restarted stack gets the same NIC.** That is the reason for
  the separate driver.

(In N3 this is only partly built: ending `net` stops `vnet`, and a `net`
that crashes leaves no NIC owner until reboot. 11.1 says what N3 does.)

Whether QEMU's virtio-net completes a reset at once with
`iommu_platform=on`, and drops its cached ring addresses, is **(unverified)**.
Stage N6 tests it.

## 5. The stack

### 5.1 Own crate or smoltcp

| | Our crate, `nacre-net` | smoltcp, embedded |
|---|---|---|
| Licence | Apache-2.0, as the tree | 0BSD (`Cargo.toml` at `9061cfc`, 2026-12-19, version 0.14.0) |
| Size | estimate 6 000 lines of code, 7 000 of tests (5.3) | 58 308 lines under `src/` at `9061cfc` (counted). `socket/tcp.rs` alone is 10 300, `wire/` 22 625, `iface/` 12 142. Includes IPv6, 6LoWPAN, 802.15.4 and RPL, which we would turn off with features |
| `unsafe` | `forbid(unsafe_code)` | `#![deny(unsafe_code)]` at `src/lib.rs:2`. The `unsafe` is in `phy/sys` (host raw sockets and TAP, 610 lines, not built for us) and `src/rand.rs`, which says `allow(unsafe_code)` and holds none (counted at `9061cfc`) |
| Runtime dependencies | none | `managed`, `byteorder`, `bitflags`, `cfg-if`, `heapless` (`Cargo.toml`). Every crate in our tree today has **no** third-party runtime dependency (each `*/Cargo.toml`). This would be the first. `ARCHITECTURE.md` 14: "Dependencies are few, vendored and audited" |
| `no_std` | yes | yes, with `default-features = false` (`std` is a default feature) |
| Determinism | by construction: time and a key are inputs | time is an input (`Instant`), randomness is a seeded PCG32 (`src/rand.rs`). Deterministic given the seed |
| Initial sequence numbers | RFC 6528: keyed hash of the 4-tuple plus a clock | **the next PCG32 output** (`src/socket/tcp.rs:1161`), from one generator per interface seeded by `Config::random_seed` (`src/iface/interface/mod.rs:227`). DNS source ports come from the same generator (`src/socket/dns.rs:299`). A peer that sees a few ISNs can likely predict the next, which helps blind injection into other connections **(unverified that PCG32's state is recoverable from 32-bit outputs at this cost; likely, since the output function is public and the state 64 bits)**. We would patch it, and carry the patch |
| Fuzzability | our targets from day one | has five `cargo-fuzz` targets (`fuzz/`: packet parser, iface, DHCP header, 802.15.4, 6LoWPAN) |
| Memory | caller-provided, per-grant quotas | caller-provided buffers (`managed`), which fits budgets well |
| Shape for many distrusting clients | grants checked inside the socket table; per-session work bounds | one `SocketSet` and one `Interface`. Policy (grants, quotas, per-client fairness) is a layer we write around it either way |
| Review burden | all ours, all new; TCP is the risk | 58 k lines to read once (or the 20 k we build), then every upgrade |
| Interoperability | unproven until tested | years of use on embedded devices **(unverified how much against real Internet stacks)** |
| Throughput on fast links | unknown | unknown (`ARCHITECTURE.md` 10 says the same) |

**Recommendation: our own crate**, with smoltcp as a dev-dependency of the
host harness only, for differential tests (section 8.2). The reasons, in
order:

1. Goal 2, "a trusted base one person can understand". The stack sits
   between mutually distrusting clients. 6 000 lines written for exactly
   that is less to understand than 20 000 written for a single embedded
   application plus a policy layer around it.
2. The no-third-party-runtime-dependency state of the tree is a property
   worth keeping, and smoltcp would bring five crates.
3. The ISN finding: the first thing we would do with smoltcp is patch its
   security-relevant randomness.
4. Policy belongs inside socket lookup and segment output (grant checks,
   quotas, per-session fairness). Around smoltcp that is a wrapper that
   duplicates its socket table.

Against it: our TCP will be immature, and TCP is where stacks fail. The
mitigation is the test plan: our TCP against smoltcp and against itself,
over a lossy, reordering, duplicating link for thousands of seeds, and
against libslirp's TCP in QEMU. If the owner prefers time-to-network, the
alternative is smoltcp with `default-features = false`, features
`medium-ethernet proto-ipv4 proto-dhcpv4 proto-dns socket-tcp socket-udp
socket-icmp socket-dhcpv4 socket-dns`, vendored, with an RFC 6528 patch.
Stages N4 to N5 shrink to about 1 500 lines of glue, and everything else in
this note stays.

### 5.2 Scope of the first stack

IPv4 only. In order: Ethernet II (no VLAN, no 802.3 length frames),
ARP, IPv4 (no options sent, options received and skipped, **fragments
dropped and counted**: no reassembly, and DNS asks for EDNS0 1 232 bytes so
answers fit), ICMP (echo reply rate-limited, echo request from a client with
the `ping` role, destination-unreachable received and passed to the socket,
none sent except port-unreachable for UDP, rate-limited), UDP, DHCPv4
client, DNS stub (A records, one configured server), TCP (5.4).

Not in the first stack: IPv6, multicast and IGMP, IP forwarding, raw
sockets, a DHCP server, mDNS, TLS.

### 5.3 The crate

`net/` (crate `nacre-net`), host-tested like `nacre-blk` and `nacre-nvme`:

| Module | What | Lines (code + tests) |
|---|---|---|
| `wire` | parse and build: Ethernet, ARP, IPv4, ICMP, UDP, TCP header and options; the Internet checksum. Parsers take `&[u8]` and return a view or an error; nothing panics on any input | 1 200 + 900 |
| `arp` | cache of 64 entries, 60 s life; one frame held per unresolved address; 3 requests 1 s apart; replies accepted only for addresses we asked about or that ask about us; no gratuitous update of a live entry | 300 + 300 |
| `dhcp` | client: DISCOVER, OFFER, REQUEST, ACK, NAK; renew at T1, rebind at T2; `xid` random; retransmit 4, 8, 16, 32 s ± 1 s; keeps subnet, router, up to 3 DNS servers, lease time (minimum 60 s) | 500 + 500 |
| `dns` | stub: A queries, random 16-bit ID and source port, accept only from the server's address and port 53, matching ID and question; name ≤ 253 bytes; compression pointers only backwards, at most 16 followed; cache 64 entries, TTL capped at 1 h; 2 s timeout, 3 tries | 500 + 500 |
| `tcp` | section 5.4 | 2 500 + 3 500 |
| `udp`, `icmp` | sockets, port-unreachable, echo | 300 + 300 |
| `grant` | the grant tree and the checks (section 6) | 400 + 600 |
| `stack` | the sans-I/O core: `Stack::poll(now) -> Next`, `receive(frame)`, `transmit() -> Option<frame>`, session operations in, events out; the timer wheel; quotas | 600 + 600 |
| `siphash` | SipHash-2-4 for ISNs, ports and the ARP and DNS caches' hashing | 60 + 40 |
| **Total** | | **≈ 6 400 + 7 200** |

Rules: `#![no_std]`, `#![forbid(unsafe_code)]`, `alloc` only at creation
(every table sized from the stated limits when the stack starts, no
allocation per packet), no `static`, no panics reachable from input. The
last rule is checked by the fuzz targets and a `clippy` deny list:
`indexing_slicing`, `unwrap_used` and `expect_used` on this crate only. No
`unsafe` means `scripts/unsafe-lines.py` and the `SAFETY`-comment lint have
nothing to count here. They measure the kernel (`scripts/unsafe-lines.py`
docstring), and `user` programs are checked by the `clippy` step
(`.github/workflows/ci.yml` "Programs, both targets").

Randomness and time are inputs. `Stack::new(key: [u8; 32], limits, mac)`,
and `now` is passed to every call. The program gets the key from
`entropy::fill` (not `fill_weak`) and refuses to start until the generator
is seeded (`docs/entropy-and-time.md` 6).

### 5.4 TCP

Decision 3 sets the scope. Recommended first scope:

- Active and passive open, data both ways, orderly close (FIN), RST. All of
  RFC 9293's states, including simultaneous open and close.
- Options: MSS (sent as 1 460, received and honoured, minimum 536); window
  scale (shift 3, so up to 512 KiB of window). **No** timestamps, **no**
  SACK in the first scope. Both are parsed and ignored.
- RTO per RFC 6298 (initial 1 s, minimum 200 ms **(chosen; RFC says 1 s)**,
  maximum 60 s, Karn's rule). Congestion control: NewReno (RFC 5681, 6582).
  Initial window 10 segments (RFC 6928).
- Delayed ACK: every second full segment or 40 ms. Nagle on, with a
  per-socket `NODELAY` flag. Zero-window probes, persist timer.
- Security: ISNs per RFC 6528 (SipHash of the 4-tuple and the key, plus a
  4 µs clock); ephemeral ports per RFC 6056 algorithm 3, range 49 152 to
  65 535; RFC 5961 (challenge ACK for in-window RST and SYN; ACK
  acceptability), challenge ACKs limited to 100/s. URG is treated as
  ordinary data (RFC 6093).
- Listener backlog from the grant (default 16, at most 128). Half-open
  connections count against the listener's backlog **and** its grant's
  socket quota. When full, new SYNs are dropped. SYN cookies are a later
  stage.
- TIME-WAIT 60 s (2 × MSL of 30 s), counted against the session's sockets.
  A new connection may reuse a TIME-WAIT 4-tuple whose ISN would be higher
  (the usual rule). If the quota is exhausted by TIME-WAIT, the oldest is
  dropped and counted.
- Keep-alive: off. A client may ask for it later.

**As built (stage N5, host part: `net/src/tcp/`).** The module is sans I/O;
its header comment is the reference. The shape:

- `Socket<'a>` is one connection over a receive slice and a send slice the
  caller lends (the window is the free space of the receive ring; at most
  4 out-of-order blocks are held). The caller feeds `process(now, src, dst,
  tcp_bytes) -> Verdict` and drains `poll_transmit(now, buf) -> Option<len>`
  until `None`; `poll_at()` says when to call again. `buf.len()` bounds the
  segment, so it carries the MTU. Time is a `u64` millisecond tick (values
  above 2^62 are clamped).
- `Listener<'a>` is a port and a backlog slice (`SynSlot`s). A SYN takes a
  slot, the SYN-ACK is retransmitted at 1, 2, 4, 8, 16 s, a completed
  handshake waits 60 s for `accept()` and then `Socket::accept` takes it
  over. It is the only state an unsolicited segment can create; a SYN with no
  free slot is dropped and counted. `reply_reset` answers a segment for no
  connection from the segment alone; the stack rate limits those.
- ISNs are SipHash-2-4 of the four-tuple under a 128-bit `IsnKey` plus the
  clock in 4 µs units (`tcp::isn`); the stack derives the key from its 32
  bytes.

Differences from the text above: window scale is the smallest shift that fits
the receive ring (at most 14), not a fixed 3; challenge ACKs are limited to
100/s **per socket**, not stack-wide (the stack may add a global limit);
keep-alive exists, off unless configured; ephemeral port choice (RFC 6056),
the per-grant quotas, the TIME-WAIT quota and the 128 backlog cap belong to
the stack (N3), which owns the socket table; TIME-WAIT is reused for a SYN
whose number is above the old connection's (RFC 6191, without timestamps).
The listener's backlog evicts its oldest half-open slot for a new SYN and
gives up half-open slots after 3 SYN-ACKs when more than half full (SYN cookies
remain a gap); a data segment ahead of `accept` is reported
(`Verdict::AcceptFirst`), not kept. ACKs to unacceptable segments are limited
to 100/s per socket too. **A stack-wide challenge-ACK limit (N3) must be
randomised or stay per socket**: a fixed global counter is the CVE-2016-5696
side channel. **The N3 ISN key must be fresh from the entropy source at every
boot.** A SYN above `rcv_nxt` in TIME-WAIT closes the socket (RFC 6191 without
timestamps), so a spoofed one ends TIME-WAIT early; documented in the module
header. A segment's data is copied into the socket's receive ring, not into
client-posted buffers: N3 lends session memory as the ring. Not built: SACK,
timestamps, SYN cookies, ECN, restart after idle, path MTU discovery. A
completed handshake's data is handed back with `AcceptFirst` (see above);
an out-of-order FIN is remembered as a sequence number.

### 5.5 Memory and back-pressure

The rule of `docs/limits.md`: everything is in pages a budget paid for, and
every limit is stated.

| What | Paid by | Size | Limit, and who sets it |
|---|---|---|---|
| RX and TX pools, driver ring | stack | 1 MiB + 68 KiB | fixed at start (section 4.3) |
| Socket table (TCB ≤ 512 B, UDP ≤ 128 B) | stack | 256 sockets: 128 KiB | the root grant's quota (`sockets = 256` at start); each grant's quota is carved from its parent's, as budgets are split |
| ARP, DNS caches, DHCP | stack | < 16 KiB | fixed (5.3) |
| Session memory: ring (64/64 descriptors, 3 pages) and the client's pool | **client** | pool 16 KiB to 2 MiB, default 256 KiB | the client chooses; the stack only maps it |
| TCP send data | **client** | in the client's pool until ACKed | the client's pool |
| TCP receive data, out-of-order data, UDP datagrams | **client** | placed directly into receive buffers the client posted | the client's posted buffers |

The data path costs the stack no memory per byte:

- **Send.** `SEND(handle, offset, length)` names bytes in the client's pool.
  The stack copies (guarded) from there into a TX buffer each time it
  transmits a segment, retransmissions included, and completes the `SEND`
  only when all of it is acknowledged. A client that rewrites its buffer
  before the completion corrupts only its own stream. The checksum is
  computed on the copy.
- **Receive.** `RECV(handle, offset, length)` posts a buffer. The TCP
  receive window is the sum of posted buffer space, capped at 512 KiB.
  In-order data is copied into the oldest posted buffer, which completes
  when full or at a PSH or FIN. Out-of-order data within the window is
  copied into its place in the posted buffers, tracked by an assembler of
  at most 4 holes, and beyond 4 it is dropped. **No posted buffers: window
  0.** That is TCP's own back-pressure, end to end, with no buffering in
  the stack. UDP with no posted buffer drops the datagram and counts it.
- **Frames.** An RX frame is copied out of the RX pool (≤ 1 514 B) into
  stack memory before it is parsed (`docs/ipc.md` 4.8: a consumer that parses
  and then acts must copy first). The RX buffer goes straight back to
  `vnet`. With 256 RX buffers and the stack not keeping up, the device
  drops. That is the back-pressure from the network: counted, nothing grows.
- **Fairness.** On each wake the stack serves at most 64 frames from the
  driver, then at most 16 descriptors from each session in turn. One
  session cannot starve another, and a flood from the network cannot
  starve the sessions completely.

### 5.6 Threads

There is no `BIND` (2.2 item 2). All protocol state belongs to one thread,
which keeps the stack deterministic and the crate single-threaded:

- **Data thread.** `WAIT` on one notification, with a deadline set by the
  next timer. Bits: 0 the driver ring, 1 to 10 the sessions' doorbells, 11
  to 20 the sessions' unmap notices, 62 the control mailbox, 63 the
  driver's unmap notice.
- **Control thread.** `RECEIVE` on the stack's endpoint. A call (grant and
  socket control, section 6.3) is copied into a one-entry mailbox, bit 62 is
  signalled, the thread waits on its own notification for the answer, and
  `REPLY`s. It never touches stack state.

With `BIND` (`docs/queue.md` 18), the control thread goes away.

### 5.7 Speculation and trust groups

`docs/speculation.md` 3: a server used by several groups is in a group of
its own. `net` is in its own group, and `vnet` is in another (it serves one
client, the stack, but holds a device). Each doorbell to `net` from a
client on the same core is a group switch. The rings exist so that under
load no doorbell is rung (`docs/ipc.md` 4.8). The shared stack holds every
client's plaintext in transit, so a speculative leak from it exposes all
clients. In library mode (decision 1) only the multiplexer would hold
others' frames, and only headers would be parsed there. That is the
isolation argument for library mode, and it waits for the barriers to
exist (`ARCHITECTURE.md` 2, conflict rule 2: "not yet code").

## 6. The interface to programs

### 6.1 Grants

A **grant** is a node in a tree the stack keeps. A program holds it as a
**badged copy of the stack's endpoint**: badge = grant index (top 5 bits,
32 nodes) ‖ generation (low 59 bits), never 0. Only the stack holds the unbadged endpoint,
so only the stack mints grants (`docs/ipc.md` 4.4 table: "setting a badge
needs an unbadged source"). A grant states:

| Field | Meaning | Narrowing |
|---|---|---|
| `roles` | subset of `connect`, `listen`, `udp`, `ping`, `resolve` | subset |
| `remote` | IPv4 prefix (address, length) a socket may talk to; `0.0.0.0/0` is anywhere | longer prefix inside |
| `remote_ports` | inclusive range | sub-range |
| `local_ports` | range a socket may bind (listen, or a UDP local port); ephemeral ports are always allowed for `connect` | sub-range |
| `sockets` | quota of sockets open at once under this node and its children (TIME-WAIT included) | ≤ the parent's unallocated quota, taken from it |
| `backlog` | maximum listener backlog | ≤ |
| `rate` | later stage: packets/s and bytes/s token bucket | ≤ |

There are no privileged ports. A port belongs to whoever binds it first
within a grant that names it. To give port 80 to one program alone, give
no other program a grant whose `local_ports` covers 80.

`resolve` lets a program ask the stub resolver. A name it resolves does not
widen `remote`: connecting to the answer still needs the address in the
grant. A grant by host name is open question 2.

### 6.2 Where grants come from

At start the stack gives the root task one grant: everything, with the
whole socket quota. The root task, or any holder, derives narrower grants
and passes them to the programs it starts, as it passes any capability. A
program that holds no grant cannot reach the stack. It holds no endpoint of
it, and nothing else in the system sends frames. **No ambient network.**

Examples:

- An HTTPS client of one host: `{connect, 93.184.215.14/32, ports 443–443,
  sockets 4}`, plus `resolve` if it is to look the name up.
- A server on port 8080 for anyone: `{listen, 0.0.0.0/0, local 8080–8080,
  sockets 64, backlog 32}`.
- One UDP flow: not a grant. The parent opens the UDP socket, connects it
  to `(host, port)` and **exports** it (6.4). The child holds a socket that
  can talk to that one peer and cannot open anything else.

### 6.3 Calls

On a grant (a `CALL` on the badged endpoint; label = operation; the
stack finds the node by badge and refuses a stale generation with
`REVOKED`):

| Call | Words | Moves | Answer |
|---|---|---|---|
| `INFO` | — | — | the fields of 6.1, and the quota in use |
| `DERIVE` | packed narrower fields | — | a new badged endpoint (a child node), moved to the caller |
| `REVOKE` | child index | — | closes the child and everything under it: grants, sessions' sockets (RST for TCP), listeners. Its quota returns to the caller |
| `OPEN` | pool pages, ring geometry | the session memory (client-paid), a signal capability for the client's doorbell | a signal capability for the stack's doorbell (badged with the session's bit) and a session number |
| `CLOSE` | session | — | — |

Inside a session, on the ring (descriptor opcode; `inline[0]` is the grant
badge for opening operations, which the stack checks against the
session's grants):

`CONNECT(grant, addr, port) → handle`, `LISTEN(grant, port, backlog) →
handle`, `ACCEPT(listener) → handle, peer`, `UDP(grant, local port or 0,
connected peer or none) → handle`, `SEND`, `SENDTO`, `RECV`, `SHUTDOWN`,
`CLOSE`, `RESOLVE(name in pool) → addresses`, `PING(addr, id)`. Every
operation that makes a socket checks the grant. Every segment and datagram
the stack sends is checked again against the socket's grant at output: one
function, `grant::permits(&node, &flow)`, host-tested exhaustively on
prefix and range edges, like the NVMe gate (`docs/design-nvme.md` 5.2). An
accepted connection whose peer is outside the listener's `remote` gets an
RST and is never seen by the client.

A session may use several grants (a program may hold more than one), up to
8 per session, registered by `ADD_GRANT` (a `CALL` with the badge).

### 6.4 A socket as a capability

`EXPORT(handle)` on the ring answers with a slot index the client then
collects in a `CALL` (`TAKE`): a badged endpoint whose badge names the
socket. Any program that holds it can `IMPORT` it into its own session. The
socket then moves there, and the exporter's handle is closed. The
generation in the badge makes a stale copy useless. Kernel `REVOKE` of a
copy someone derived works as usual. The socket's grant node stays its
parent, so revoking the grant still closes it.

### 6.5 Isolation between clients

- Sessions share no memory. Each session's memory is the client's, mapped
  by the stack alone.
- A handle is an index into the session's own table. A handle from one
  session means nothing in another.
- Demultiplexing is by 4-tuple to a socket, and through the socket to its
  session's memory. A bug here leaks data across clients. So the demux
  function is small, separate and property-tested ("a frame for flow F
  writes only into F's session").
- Quotas are per grant. Work per wake is bounded per session (5.5). A client
  that never takes completions fills only its own ring. Its sockets'
  windows close.
- The stack's unmap notice for a session (the client ended or took its
  memory back) closes the session within one wake: RST on its TCP
  connections, its quota returned. Guarded copies that fault close the
  session the same way (`user/src/guarded.rs`, rules 1 to 3).

### 6.6 Library mode, later

`ARCHITECTURE.md` 10's model (decision 1): the stack becomes a
**multiplexer** that keeps ARP, DHCP, ICMP, the grant tree, port
allocation and the egress check. A client in library mode runs
`nacre-net`'s TCP and UDP in its own domain and gets a flow ring of raw
frames for its sockets only. The multiplexer checks every outgoing frame
against the grant (source address, ports, remote) with the same
`grant::permits`. It parses headers only, not TCP state. That moves TCP
bugs and TCP memory into each client and leaves a small shared part. It
costs a frame-level ring per client and an egress parser. It is a stage
after N6 if the owner wants it.

## 7. Programs, slots, budgets

### 7.1 `vnet`

Slots: budget, function, BAR memory, message interrupt, notification, DMA
space, 2 queue memories, the ring memory and two pools (stack-paid), the
stack's doorbell signal: 12. Budget 64 pages plus the queues.

### 7.2 `net`

Slots: budget, endpoint (unbadged), clock, entropy, 2 notifications (data,
control answer), reply object, driver ring memory, 2 pools, driver doorbell
signal: 11. Each session: its memory and the client's doorbell signal: 2.
**At most 10 sessions** until capability spaces (`docs/limits.md` 5) remove
the 31-slot limit. Budget 1 024 pages (pools 256, ring 17, sockets 32, heap
512, tables).

### 7.3 Clients

A client spends 3 slots: the session memory, its notification and the
stack's doorbell signal. It also holds its grant(s), and exported sockets
are slots while held. The `user::net` library wraps the ring:
`Session::open(grant, pages)`, `connect`, `listen`, `send`, `recv`, and so
on, blocking or polled.

## 8. Testing without a real network

### 8.1 What runs where

| What | Where | When |
|---|---|---|
| `cargo test -p nacre-net -p nacre-virtio`, the TCP lossy-link suite with a fixed seed list | `ci.yml`, GitHub-hosted | every push |
| `clippy` with the safety lint, and `nacre-net`'s deny list | `ci.yml` "Host crates" | every push |
| Fuzz targets `net_frame`, `net_tcp`, `net_dhcp`, `net_dns`, `vnet_used`, 5 min each | `nightly.yml`, GitHub-hosted | nightly |
| TCP lossy-link suite with 100 000 random seeds | `nightly.yml`, GitHub-hosted | nightly |
| QEMU net lines (8.3) | `ci.yml` job `matrix`, manual, GitHub-hosted, and by hand on the Mac | before merging net changes |
| Real hardware | the laptop, by hand | stage N8 only |

No paid runners. QEMU's user network needs QEMU built with libslirp. Ubuntu's
`qemu-system-x86` package is **(unverified)** to include it, and so is
Homebrew's `qemu`. `scripts/test-matrix.py` checks for `-netdev user` and
says so, as it does for firmware.

### 8.2 Host harness

- **A link.** `net/tests/link.rs`: two `Stack`s, a simulated clock, and a
  link with a seeded PRNG for loss (0 to 20%), duplication (0 to 5%),
  reordering (within 8 frames), delay (0 to 200 ms) and corruption (one
  bit, 0 to 1%: the checksum must catch it). Nothing reads the real clock or
  OS randomness, so a failing seed reproduces exactly.
- **Properties** (proptest, already a dev-dependency of five crates):
  every byte sent arrives in order, once, intact, or the connection fails
  with an error both ends report; no panic; memory use stays inside the
  stated limits; after close, both ends reach CLOSED or TIME-WAIT within
  bounded simulated time; the receive window never exceeds posted
  buffers; no frame leaves for a flow its grant does not permit (random
  grants and random operations).
- **Differential.** The same link, our TCP against **smoltcp's** (dev-dependency,
  `default-features = false`, host only): both directions, with loss. A
  difference in delivered bytes is a bug in one of them. This is where
  smoltcp earns its place without becoming a runtime dependency.
- **Wire round trips.** Build → parse → build is identity, for every header
  kind. Checksums are checked against RFC 1071 examples.
- **Hostile inputs.** For each parser, a table of known-bad frames:
  truncated headers, IHL < 5, total length past the frame, TCP data offset
  < 5, option lengths of 0 and 1, DNS pointer loops, a DHCP option overflow.
- **Grant checks.** `permits` over every prefix length 0 to 32 and port
  edges 0, 1, 65 534 and 65 535. `DERIVE` never widens. `REVOKE` closes the
  subtree. Stale generations are refused.

### 8.3 In QEMU (x86-64, `q35`, `intel-iommu,intremap=on`)

The kernel is built with the feature `net`, embedding `root`, `vnet`, `net`,
`netcheck` (the test client) and `netintruder`. Device:

    -netdev user,id=n0,hostfwd=tcp:127.0.0.1:<P>-10.0.2.15:7
    -device virtio-net-pci,netdev=n0,addr=0x12,disable-legacy=on,iommu_platform=on,romfile=
    -object filter-dump,id=d0,netdev=n0,file=<log>.pcap

`romfile=` keeps the iPXE option ROM away, so OVMF does not drive the NIC
before Nacre does **(unverified that OVMF then leaves it alone)**.
`filter-dump` records every frame the guest sends and receives. The script
reads the pcap with a 60-line Python reader (no new dependency) and checks
from **outside** the guest what left it.

Slirp's addresses: guest 10.0.2.15, gateway and host 10.0.2.2, DNS 10.0.2.3
**(QEMU's documented defaults)**. Connections to 10.0.2.2 reach the host's
loopback. The script starts, on the host, a TCP echo server and a DNS
responder on ports it chooses, and passes the ports to the guest in the
test build.

| Line | Checks |
|---|---|
| `x86-virtio-net-q35` | `vnet` brings the device up `CONFINED`; ARP for 10.0.2.2 answered; DHCP lease 10.0.2.15; ICMP echo to 10.0.2.2 answered **(unverified that slirp answers it)**; UDP to the host's DNS responder; TCP: connect to the host echo server, 1 MiB both ways, hash checked; listen on port 7, the script connects through `hostfwd` and echoes 1 MiB; pcap: every frame is well-formed, checksums right, source MAC and address ours |
| `x86-virtio-net-intruder` | `netintruder` with a grant `{connect, 10.0.2.2/32, port P}`: connecting to port P+1, to 10.0.2.3, listening, UDP and resolving are each refused; a derived grant cannot widen; after its parent revokes, its live connection gets RST. **pcap: no frame towards anything but 10.0.2.2:P from its flows.** A program with no grant has no way to call |
| `x86-virtio-net-restart` | `net` is ended mid-transfer and started again; `vnet` resets the device, and the new `net` gets a lease and completes a transfer. The old client's session is gone, and the client sees `GONE` |
| `x86-virtio-net-poll` | `intremap=off`: `WEAKER`, no message, polling at 1 ms; the same transfer |
| `x86-net-loop`, `arm-virt-net-loop` | No NIC. `vnet` is replaced by `wire`, a 150-line program that serves the driver ring and reflects frames to a second `net` instance. Two stacks on one machine exercise sessions, grants and TCP on **both architectures** |

What QEMU cannot show: a real NIC's behaviour, loss and reordering
(slirp's link is perfect; that is what 8.2 is for), real interrupt
moderation, speed.

## 9. Real hardware (later, not designed)

The laptop's wired NIC is the Intel I219 at `00:1f.6` (`8086:15f9`, from
the hardware report that `iommu/tests/rule.rs:243` reproduces). It is
refused today as one function of a multi-function device. Handing it out
needs a rule for root-complex integrated functions of the PCH: ACS or an
Intel-specific quirk, as Linux has **(unverified which)**. That is a kernel
decision of the same weight as K1 in `docs/design-nvme.md`, and it needs
its own note, plus an e1000e-class driver note.

The first real-hardware test is to be **receive-only** and written to the
USB stick, as the NVMe report stick is (`docs/design-nvme.md` 14). It
brings the NIC up with transmit disabled by construction (no TX descriptor
constructor in that build, the NVMe gate's pattern), reads the MAC and the
link state, counts broadcast frames for 30 s, and writes a report. Nothing
is sent onto the owner's network until a later decision.

## 10. Decisions for the owner

1. **Stack service or library per program.** (a) One `net` service (this
   note); (b) library in each program behind a multiplexer
   (`ARCHITECTURE.md` 10); (c) (a) first, with the crate sans-I/O so (b) is a
   later stage. *Recommend (c).* (a) is simpler to build and test (one TCP
   timer loop, one ring per client, programs that do not carry a stack).
   (b) is better for isolation, goal 1, and needs the egress multiplexer,
   which is (a)'s grant check without TCP. If accepted, `ARCHITECTURE.md` 10's
   "TCP/IP runs inside each program as a library" changes to "later".
2. **Own stack or smoltcp.** *Recommend our own `nacre-net`*, smoltcp as a
   host-only differential oracle (5.1). If smoltcp: vendored, features
   trimmed, ISN patched, and accept the first third-party runtime
   dependencies in the tree.
3. **TCP scope.** (a) UDP, DHCP and DNS only at first; (b) client only;
   (c) client and server, MSS and window scale, NewReno, no SACK or
   timestamps (5.4); (d) (c) plus SACK, timestamps, CUBIC and SYN cookies.
   *Recommend (c)*, with (d)'s parts as measured needs appear.
4. **Capability model.** Grants as badged endpoints with the tree in the
   stack (6.1 to 6.4). The alternative, kernel-checked network objects as
   with block ranges (`RANGE_*`, `abi` 57 to 59), would put protocol
   knowledge (addresses, ports) into the kernel. *Recommend the stack-side
   tree.* Also: no privileged ports (6.1), and `resolve` does not widen
   `remote`.
5. **Hand-over.** The root task claims the NIC and gives `vnet` only the
   function and its BAR (4.1), instead of lending `CONTROL_SLOT`. *Recommend
   yes.* It is a root-task change only, and the same change would suit
   `block` and `nvme` later.
6. **AArch64.** (a) Wait for SMMUv3 and PCI on AArch64
   (`docs/iommu.md` 8, step 6); (b) a trusted `virtio-mmio` path. *Recommend
   (a).* Until then AArch64 runs the loopback line (8.3) and every host test.
   (b) would add a second DMA path without confinement only for QEMU.
7. **Offloads.** None at first (4.2). *Recommend:* keep none until a
   measurement on hardware shows checksum work in the profile.

## 11. Stages

Lines are code + tests, estimates. Every stage adds a test and a CI line.

| Stage | What | Lines | Test | CI addition | Depends on |
|---|---|---|---|---|---|
| N0 | `nacre-virtio` crate: transport, admission and split queue moved out of `nacre-blk` (now N queues); `ring` pool 1 | 300 + 250 | existing `nacre-blk` tests unchanged and `x86-virtio-blk-q35` green; new ring tests for pool 1 (bounds, wrong pool), loom model unchanged | `cargo test -p nacre-virtio`; add it to the `clippy` list | — |
| N1 | `nacre-net` `wire`, `arp`, ICMP, UDP, checksums | 1 800 + 1 500 | round trips, hostile tables, proptest | `cargo test -p nacre-net`; fuzz target `net_frame` in `nightly.yml` | — |
| N2 | `vnet` program and `nacre-virtio::net` (features, header, used-ring checks, reset); kernel feature `net`; root hand-over (decision 5) | 700 + 600 | host: fake device for used-ring violations and reset; QEMU `x86-virtio-net-q35` with a static 10.0.2.15: ARP for 10.0.2.2 answered, a UDP datagram to the host received by the script, pcap checked | `clippy` for `--features net`; fuzz `vnet_used`; matrix line (manual) | N0 |
| N3 | `net` service: data and control threads, driver ring, sessions, grants (6.1 to 6.5), UDP and ICMP sockets, `user::net`; `wire` loopback driver | 1 800 + 1 600 | host grant tests; `x86-net-loop`, `arm-virt-net-loop`: UDP echo between two sessions, the intruder cases that need no NIC | matrix lines (manual); `netintruder` | N1, N2 (for the ring shapes) |
| N4 | DHCP client, DNS stub | 1 000 + 1 000 | host: scripted servers, hostile answers; QEMU: lease from slirp, name from the script's responder | fuzz `net_dhcp`, `net_dns` | N3 |
| N5 | TCP (decision 3) | 2 500 + 3 500 | host: lossy link, self and smoltcp differential, properties; QEMU: echo both ways, 1 MiB, `x86-virtio-net-intruder` | fuzz `net_tcp`; nightly 100 000 seeds | N1 (host part); N3 (QEMU part) |
| N6 | Restart, polling, measurements: `x86-virtio-net-restart`, `-poll`; throughput and p99 latency against the host echo, reported (not gated) | 300 + 400 | the two lines; numbers in this note | matrix lines (manual) | N5 |
| N7 | Library mode, rate limits, SYN cookies, IPv6, as decided | — | — | — | N6 |
| N8 | Real hardware: rule for PCH functions (own note), I219 driver (own note), receive-only report stick | — | the report from the laptop | the report stick's CI job, as `nvme-report` | owner |

**In parallel, by separate agents** (each in its own worktree):

- N0 and N1 have nothing in common, so they start at once.
- N5's host part (TCP in the crate, the lossy link, the smoltcp
  differential) needs only N1's `wire`. It can run beside N2 to N4.
- DHCP and DNS (N4's crate part) need only `wire`. They can run beside N2.
- The test-matrix work (slirp lines, pcap reader, host echo and DNS
  servers) can start after N0 against a stub guest.
- The fuzz targets are written with each module, by whoever writes it.

Critical path: N0 → N2 → N3 → (N5 QEMU part) → N6, about 5 000 + 4 500
lines. The total is about 8 400 code + 8 850 tests before N7.

### 11.1 N3 as built

What stage N3 delivered, and where it differs from sections 4 to 7. The
differences are the smallest safe readings of the stage text.

- **Code.** `nacre_net::{grant, proto, stack}` (the grant tree, the client
  protocol's decoder, and the whole service as one sans-I/O `Stack`: sessions,
  grants, UDP, ICMP echo, ARP holds, egress checks); `user::net` (client
  library); `net` (the service program) and `netcheck` (its test client);
  `vnet` now serves a stack (`ATTACH`, below). Kernel feature `net-service`
  embeds `vnet`, `net`, `netcheck`. Matrix line `x86-net-service-q35`
  (about 4 s); fuzz target `net_proto`.
- **Address.** Static: `net`'s argument carries the IPv4 address and gateway
  (prefix 24); root passes slirp's 10.0.2.15 and 10.0.2.2. DHCP and DNS are
  N4 (11.2).
- **One thread.** `net` is one data thread. The control endpoint is polled
  with a zero-deadline `receive` once per pass, so a control call waits at
  most one idle tick (2 ms). Two threads (5.6) come when something needs
  them (N5's timers, N6's `poll`).
- **Grants.** Badges are `index << 59 | generation` (5 index bits, 59
  generation bits); the root grant is badge 1. A node whose generation
  would pass 2^59-1 is retired and never made again, so a stale badge can
  never name a later grant. Each grant's endpoints are made from a
  capability of that grant alone, which `net` revokes in the kernel on
  `REVOKE`: a copy a holder kept dies with the grant. Every node costs its
  parent at least one unit of quota (a grant with no sockets is still a
  node), and a grant may have as many sessions open as it has sockets, at
  least one; a session ends when the grant it was opened under is revoked.
  A session is opened is opened with `OPEN` through any grant endpoint (the caller
  lends memory and a signal) and may hold several grants (`ADD_GRANT`); ring
  requests name the grant they use. The session number is guessable, so
  `CLOSE` and `ADD_GRANT` also take a 64-bit token (SipHash of a secret and
  the session) returned by `OPEN`. `STOP` needs a capability with a badge of
  its own (`STOP_BADGE`, 2), which only `root` keeps; no grant is that
  badge, the root grant included.
- **Secrets.** The stack's 32 bytes (ISN key, token and ephemeral-port
  secret) come from `entropy::fill`, every start, never `fill_weak`. If the
  generator is not seeded `net` prints why and does not start: there is no
  weaker mode. The challenge-ACK limit is per socket in `nacre_net::tcp`;
  the service has no TCP until N5, which decides whether to add a global
  randomised limit (open question; decided in 11.3).
- **TX header.** The stack writes the zero header itself and `net` checks it
  again with `tx_header_valid` before a buffer goes to the ring; `vnet`
  does not read it.
- **`vnet` and the stack.** In service mode `vnet` waits for one `ATTACH`
  (badge `0x6e657401`, ring and two pools and a signal for the stack), maps
  the ring with an unmap notice, and runs until that notice. When the stack
  revokes its memory (`net` does this on `STOP`) `vnet` resets the device and
  ends. A ring access that faults first is read as the same event if the
  notice follows within 200 ms. Re-`ATTACH` after a stack restart, `GONE`
  generation by `vnet` and the restart handshake are N6.
- **Loopback.** There is no separate `wire` driver: a frame the stack
  addresses to its own MAC is handed back to `Stack::receive_local` by `net`
  (it needs no TX buffer). `receive`, the wire's door, drops any frame whose
  Ethernet source is our MAC or a group address or whose IP source is our
  address, so the network cannot pose as a local client. No reply goes to a
  group MAC and no ICMP error to a frame that arrived as link-layer
  broadcast (RFC 1122 3.2.2). One session may hold 2 frames waiting for ARP,
  1 ping and 4 queued frames of the shared tables. The lines
  `x86-net-loop` and `arm-virt-net-loop` are not made; `netcheck` runs two
  sessions over the stack's own address on the NIC machine instead.
- **Limits.** 10 sessions, 8 grants and 8 sockets per session, 4 receives
  posted per socket, 32 completions queued per client before the session ends,
  16 echo replies and 16 port-unreachables per second.
- **Not exercised in QEMU.** The refusal to start with an unseeded kernel
  generator: QEMU's guest is always seeded by the time `net` runs, so only
  the code path is read, not run. A test needs a kernel build that reports
  the generator unseeded.
- **Not built.** The `netintruder` program, `arm-virt-net-loop`, a session
  cap tied to the 31-slot limit beyond a free-slot check, a vnet crash
  detector other than `GONE`.

#### Review of N3: answers to its open questions

An independent review of the N3 service (hostile clients, hostile network,
hostile vnet) found B1/B2 and S1 to S10, all fixed in the same change as
this text (tests: `net/tests/review.rs`, `virtio/tests/net.rs`, the
`net_proto` fuzz target, `netcheck`). Its four open questions, answered:

1. **The 2 ms control wait** is fine for N3, but it is 500 wake-ups a
   second when idle. Before real hardware or N5's timers, move control to a
   thread of its own (or a `BIND` on the notification) so the data thread
   sleeps until something happens.
2. **The challenge-ACK limit** stays per socket. A global one may be added
   only as a high, randomised backstop, never a low deterministic one that
   an off-path sender could use to exhaust the limit for others.
3. **Shared doorbell bits are fine** (one bit per session on `net`'s
   notification), but unmap notices need a probe per session so one
   session's notice is never read as another's; S1 (sessions end with their
   grant) came first. The session doorbell signal capabilities are not
   revoked in the kernel on a kill: that needs one more capability slot per
   session, and `net` has 64 slots in all (the per-grant endpoints use up to
   31). Left for when the slot budget is raised.
4. **Keep both** `STOP` (with its own badge) and the end of the domain as
   the guaranteed way to stop the service.

### 11.2 N4 as built

DHCP and DNS wired into the `net` service. The client and the resolver
(`nacre_net::{dhcp, dns, arp_cache}`) were already merged and fuzzed; this
stage is the glue, all of it in `nacre_net::stack` so that it is host-tested
(`net/tests/service_dhcp.rs`, 23 tests) and `net` only drives it.

- **Address.** `Stack::new_dhcp` starts with no address and runs the client
  itself: DISCOVER, REQUEST, bound; renew at T1 by unicast (to the MAC the
  ACK came from, or ARP's), rebind at T2 by broadcast, and on expiry or a NAK
  the address is gone and DHCP starts over. `net` gets DHCP when its argument
  is 0 (root passes 0 in the `net-dhcp` kernel, whose marker image `dhcp`
  says so); a static address still works and has no DHCP and no resolver.
  The stack draws the client's and the resolver's randomness from its own
  keyed generator (`hash`), so nothing new is asked of `net`.
- **No address.** Nothing but DHCP leaves, and DHCP answers are accepted
  only from the wire's door (`receive`, never `receive_local`), to the
  limited broadcast or to us, from port 67 and a host address, to port 68
  (which no socket may bind while DHCP runs). ARP and ICMP are not answered
  and sends, pings and names are refused with the new `NoLease` (13). A
  link that goes down and comes back starts DHCP over (the network may be
  another). While the link is down `next_deadline` does not report timers
  that need a send, so the service does not spin.
- **A new lease** with another address (or prefix or router) ends what was
  made for the old one: frames held for ARP and pings end with `NoLease`, the
  queue of frames is dropped, the ARP cache starts empty. A lease with
  another resolver ends every name in flight as `Timeout` and empties every
  cache; a renewal that changes nothing changes nothing.
- **Names.** `RESOLVE` (6): the name is in the pool (1 to 253 bytes), the
  grant (`inline[0]`) must be one the session holds and allow `resolve`; the
  grant's `remote` does not apply (6.1). The answer carries the number of
  addresses (`handle`), up to four (`a`, `b`, `proto::pack_addrs`) and the
  TTL (`length`). New statuses: `NoName` (14, NXDOMAIN or no A record),
  `DnsFailed` (15, SERVFAIL, truncated) and `Timeout` (9, three tries two
  seconds apart). The query leaves from a random ephemeral port that no
  socket may take while it is in flight, to the first resolver of the
  lease, after the ARP cache knows the way to it (so ARP does not use up a
  try), and is checked against the grant's liveness again when it leaves.
  Revoking the grant, ending the session or the device going away ends it.
- **Per-session accounting.** Open question 4 is decided as the lean: one
  resolver (and cache of 8 names) per session, two queries in flight per
  session, nothing shared, so one session cannot learn from timing what
  another resolved. The cache dies with the session (a new session in the
  same place starts empty). The session itself is charged to the grant it
  was opened under as before, and ends with it. `Resolver` became generic
  over its sizes (`Resolver<CACHE, PENDING>`, defaults unchanged) to keep
  ten of them small, and gained `cancel`.
- **`LEASE`** (7): the address, prefix, router, first two resolvers and
  seconds of lease left (`u32::MAX` for a static address). The grant must be
  one the session holds and must allow something (a grant of no roles gets
  `Denied`). With no lease the answer is `NoLease`, or `Down` if the link is
  down. Remaining time is counted from when the stack applied the lease,
  not from the exchange's start (a few milliseconds).
- **Client library.** `Session::resolve(grant, name)`, `Session::lease(grant)`.
- **Test.** `x86-net-dhcp-q35` (about 4 s): QEMU's user network gives
  10.0.2.15/24, router 10.0.2.2, resolver 10.0.2.3, 86 400 s; `netcheck`
  (argument 1) waits for the lease, checks it, the refusals above, resolves
  `localhost` and `example.com` and then runs the N3 checks on the leased
  address. The capture must show DISCOVER/REQUEST from 0.0.0.0 to the
  broadcast, the replies, and a query from an ephemeral port to 10.0.2.3:53
  with its answer. **What the resolver says is the host's:** slirp forwards
  to the host's resolver, so the line requires that it *answered* (an
  address, NXDOMAIN or SERVFAIL; a timeout fails) and only reports whether
  names had addresses. An offline runner passes with "no name had an
  address". A scripted responder for names is not possible: the resolver's
  address and port are fixed by the lease.
- **Fuzz.** No new parser, so no new target: `net_proto` grew `RESOLVE` and
  `LEASE`, a DHCP start (first byte's low bit), canned DHCP and DNS replies
  when a record asks for them, and the properties that every DNS query is
  permitted by a live grant with `resolve` and DHCP sends only 68 to 67.
- **Deferred.** (1) No address conflict detection: ARP's conflict report is
  counted (`arp_conflicts`) but no probe is sent before use and no
  DECLINE after (RFC 2131 3.1.5, RFC 5227). (2) A link that flaps loses the
  address and asks again (no DNAv4 / INIT-REBOOT). (3) A renewal's unicast
  goes to the server's MAC as last seen, or ARP's, else the broadcast MAC.
  (4) Only the first DHCP resolver is used (no fallback to the second, no
  per-server health). (5) No TCP fallback for truncated answers, no AAAA,
  no search list, no `/etc/hosts` equivalent. (6) A name is not bound to a
  grant (open question 1). (7) The lease is printed on the console and not
  pushed to clients: they ask with `LEASE`. (8) Unsolicited ARP
  announcement on bind. (9) The unseeded-generator path and a real
  hostile DHCP server on the wire are only host-tested.

### 11.3 N5 as built

TCP (`nacre_net::tcp`, merged in N5's host part) exposed through the `net`
service. Where this text and sections 5.4 to 6.5 differ, this text is what is
built. The stage's tests: `net/tests/service_tcp.rs` (27 tests: two stacks on a
simulated wire with ARP, loopback inside one stack, hostile segments, limits,
revoke, session end, `gone`), `net/tests/proto.rs`, the `net_proto` fuzz
target and the matrix line `x86-net-tcp-q35` (about 4 s).

- **Code.** `nacre_net::stack::stream` (the sockets behind sessions, grants
  and badges; part of `Stack`, sans I/O); `proto` (opcodes, statuses);
  `user::net` (`connect`, `listen`, `accept`, `send`, `read`, `read_exact`,
  `shutdown`); `net` (the calls and the delivery of stream data); `netcheck`
  (argument 2). Kernel feature `net-tcp` (the `net-service` kernel plus a
  marker image `tcp`), matrix line `x86-net-tcp-q35`.
- **Calls** (`CONNECT` 8, `LISTEN` 9, `ACCEPT` 10, `SEND` 11, `SHUTDOWN` 12;
  `RECV` and `CLOSE` serve both kinds of socket; every `inline[0]` that names
  a grant is a badge the session holds, as before):
  - `CONNECT(grant, peer)` completes when the connection is up or has failed:
    `Refused` (a RST answered the SYN), `Timeout`, `Unreachable` (ARP found no
    way, now or after its retries), `Denied`, `Quota`, `Full` (the pool),
    `Closed` (the client closed the handle meanwhile). The answer's `handle`
    is the socket, `a` the local port.
  - `LISTEN(grant, port, backlog)`: `port` must be in the grant's
    `local_ports`, `backlog` (0: 16) at most the grant's. `InUse` for a port
    another listener, or a connection that did not come from a listener, has.
  - `ACCEPT(listener)`: up to 4 outstanding per listener; the answer carries
    the new socket, the peer and the local port. A completed handshake the
    session cannot take (limits, pool) is answered `Quota` or `Full` and the
    peer gets a RST; it is not left to wait.
  - `SEND(handle, offset, length)`: 1 to 2 048 bytes copied into the socket's
    send ring; the completion's `length` is what was taken (possibly less),
    `Full` with 0 when the ring has no room, `Reset`/`Refused`/`Timeout`/
    `Closed` once the connection has ended. There is no "writable"
    notification; `user::net::Session::send` retries every millisecond.
  - `RECV(handle, offset, length)` on a TCP handle: completes with 1 to
    `length` bytes when data is queued; `length` 0 with `Ok` is the peer's end
    of stream (and every later `RECV` says it again); `Reset`, `Refused` or
    `Timeout` when the connection failed (data queued before that comes
    first). At most 4 posted per socket. `net` pulls the data once a pass
    (`Stack::tcp_delivery`) and copies it into the client's pool with a
    guarded write.
  - `SHUTDOWN(handle, 1)`: our FIN after the data sent; the read side stays
    open. Only the write side can be shut. `CLOSE` closes the handle at
    once (below).
- **Statuses.** `Reset` (16) and `Refused` (17) are new.
- **Memory.** The stack owns all of it (one allocation `net` makes at start
  and leaks, lent to the stack once with `enable_tcp`): 16 sockets of a
  16 KiB receive and a 16 KiB send ring (512 KiB) and 4 listener backlogs of
  32, 16, 8 and 8 slots. `net`'s TCP buffers are **not** in the client's pool
  (5.5 had them there): `crate::tcp` takes plain slices and a client may unmap
  its pool at any moment, so a client's pool is never lent as a ring; `SEND`
  and `RECV` copy by guarded copies like the datagram calls. The window is at
  most 16 KiB (shift 0), so a bulk transfer is bounded by 16 KiB per round
  trip.
- **Charges and limits.** A socket (a connection of any state, TIME-WAIT
  included, or a listener) is one unit of the quota of the grant the request
  named, as a UDP socket is (the session itself is charged to the grant it
  was opened under, as before; the sockets are not). Also: at most 4
  connections (orphans and TIME-WAITs included) and 2 listeners per session,
  16 connections and 4 listeners in the stack, 8 handles per session shared
  with UDP. A request that finds the pool or the quota full drops the oldest
  TIME-WAIT of the same grant (or of anyone, for the pool) and counts it
  (`tcp_time_wait_evicted`); a session at its own limit drops its own oldest
  TIME-WAIT; never a live connection. TIME-WAIT sockets are capped at 8 in
  all. Half-open connections live in the listener's backlog slice (not the
  quota; the doc's "count against the grant's quota" is deferred).
- **Ports.** An ephemeral port (49 152 to 65 535, random from the keyed
  generator; RFC 6056's algorithm 3 is not used) is never one that any TCP
  socket, in any state, or any listener has, and on a loopback connection
  never the peer's own port. A port is therefore not reused while its old
  connection drains. A listener's port is `InUse` while another listener, or a
  connection not made by a listener, has it.
- **Two doors.** TCP segments come in through `receive` (wire) or
  `receive_local` (loopback) and the check that decides which frames each
  accepts (`receive_from`: a wire frame whose Ethernet or IP source is ours is
  dropped and counted `rx_spoofed`, before TCP sees it) is the one N3 built;
  the `net_proto` fuzz target and `service_tcp.rs` assert it for TCP. A
  segment for our address from a broadcast or group MAC is dropped.
- **Teardown.** `CLOSE` frees the handle at once; the connection drains as an
  orphan (FIN; a FIN-WAIT, CLOSING or LAST-ACK orphan is reset after 60 s,
  `tcp_orphans_reset`). Closing a socket with unread data resets (RFC 1122
  4.2.2.13). `REVOKE` of a grant, the end of a session and `CLOSE` of a session
  reset (RST) the synchronised connections under them, drop the others
  silently, close listeners, and return posted buffers and accepts as
  `Revoked` (revoke) or drop them (session end); the quota returns at once.
  `gone()` and a change of address end everything silently (a RST from a
  vanished address is meaningless): completions `Gone` and `NoLease`.
- **Egress.** Every segment is checked at output with `grant::permits` (a
  `CONNECT` flow with an ephemeral local port, or a `LISTEN` flow with the
  listener's port for an accepted connection) and the socket's grant must be
  live. A SYN to a listener whose grant does not allow the peer is answered
  with a RST and never occupies a backlog slot or reaches the client.
- **Open items of 11.1 and 11.2, decided.**
  - *Challenge ACKs:* per socket 100/s (in `crate::tcp`), plus a stack-wide
    backstop that is high and random: each second the stack draws a limit
    from 1 000 to 1 999 and, once that many challenge ACKs have been queued
    in the second, shuts every socket's gate (`Socket::set_challenge_gate`)
    until the next window. Nobody can predict the limit, and one socket
    cannot spend it all (it is capped at 100 a second). Counted:
    `tcp_challenge_gated`. Not tested to the limit (16 sockets at 100/s reach
    at most 1 600, so only a part of the draws can trip it); the tests cover
    the per-socket cap.
  - *ISNs:* `Socket::connect` and the listener use `tcp::isn` with the
    stack's 16-byte key from the seeded generator (`entropy::fill`, every
    boot, no weaker mode), the four-tuple and the clock. `service_tcp.rs`
    tests that the key and the connection change the number; the matrix
    line only checks that the SYN's number is not small (a counter from
    zero), and says nothing about quality.
  - *TIME-WAIT and port reuse:* the limits above. A new SYN for a TIME-WAIT
    four-tuple is RFC 6191's rule in `crate::tcp` (without timestamps), which
    the stack leaves as it is.
  - *RSTs for segments to no connection:* 100 a second (`tcp_rst_limited`),
    none to a RST, a group MAC or a source that is not a host.
- **Differences from 5.4 and 6.3, on purpose.** Backlog slices are fixed
  sizes (the smallest of 8, 16 and 32 that holds the request), so a backlog
  above 32 is `Denied` though the grant may allow 128. Window scale is 0.
  `SEND` does not wait for the ACK before completing (it completes when the
  bytes are in the send ring). No `EXPORT` or `IMPORT` of a socket (6.4).
  TCP ephemeral ports are not `Local::Ephemeral`-checked against the
  grant's `local_ports` (they are always allowed, as for UDP).
- **Not exercised.** The challenge-ACK backstop at its limit. A real hostile
  peer on the wire: the matrix line runs against slirp's TCP, so loss,
  retransmission and RSTs never cross its wire; only the host harness has hostile segments. Loopback between two
  sessions is in `x86-net-tcp-q35`, not the arm line (there is none).
  The 16 KiB window means no throughput claim: nothing is measured (N6).
- **Changes after the review of N5 (PR #25).** (1) A socket whose next hop
  ARP is still resolving sends nothing and its timers wait (its deadline
  is left out of `next_deadline`); a socket with no way at all
  (`Unreachable`) runs its timers with what it sends dropped, so
  retransmission and its retry budget end it, and the service does not
  spin on an overdue deadline. (2) A SYN-ACK goes to the SYN's Ethernet
  source (the last 8 SYN sources are remembered), never through ARP: a
  spoofed SYN cannot start requests or evict cache entries. Listener
  replies and socket output take turns first. (3) The reset limit for
  segments to no connection is drawn at random for each second (100 to
  199), so replies do not reveal whether a connection exists. (4) A socket
  that owes a RST (close with unread data, orphan timeout) keeps it
  through the end of its session. (5) Closing a listener resets the
  handshakes nobody accepted. (6) `tcp_deliver_with` takes stream data out of
  a socket only after `net` has copied it into the client's pool; a failed
  copy completes the receive `Invalid` and the data stays for the next
  `RECV`. (7) Delivery rotates its starting socket. (8) A new lease with the
  same address (new gateway or prefix) keeps the connections.
- **Every accepted request is answered** (2026-12-24; was deferred item 0). A
  session may be owed at most `OWED_PER_SESSION` (51, `EVENTS / SESSIONS`)
  answers: requests outstanding and answers not yet taken out of the stack,
  together. A request past that is refused as `Full`, so the queue cannot
  overflow and one session cannot use another's places. What a session's limits
  let it have outstanding (41) is below it, checked at compile time, so a
  session is refused for this only with answers waiting to be taken: in `net`,
  which takes them every pass, only one near every limit at once.
  Receives posted while a `CONNECT` was under way were dropped without an
  answer when it failed; they now come back with the connect's status. The
  property test `every_accepted_request_is_answered_exactly_once` holds that,
  and `completions_nobody_takes_are_never_lost` that the queue cannot overflow.
- **Without a link.** Nothing that would end a send held for ARP, a name or a
  `CONNECT` under way can happen without a link, so after 3 s of it
  (`LINK_GRACE_MS`) they end as `Down`, as new requests do at once. Connections
  that are up stay (with DHCP until the link returns, which starts it over,
  11.2). `next_deadline` no longer reports ARP's timer then (`net`
  went round without sleeping).
- **The client library** (`user::net`) kept answers to other requests in 8
  places and dropped one more without a word; the answers of closed sockets
  filled them for good. It now keeps only what can still be asked for, the one
  `RECV` and one `ACCEPT` a handle may have outstanding, in a place each
  (`nacre_net::client::Answers`). Each `RECV` outstanding has its own 2 KiB of
  the pool (all used to share one buffer, so one socket could be handed
  another's bytes); a pool with no room for another refuses it as `Full`. A
  socket made by an answer nobody can take (an `ACCEPT` on a listener since
  closed, a request given up) is closed. That names it by its handle, a bare
  number: if the service ended the socket in between and gave the number out
  again, the wrong one is closed. A generation in the handle would rule it out
  (a change of the protocol, not made).
- **Deferred.** (1) A "writable" notification and a `SEND` that waits for
  space or for the ACK instead of a client's retry. (2) Buffers sized per
  request from the client's budget, and a window scale (bulk throughput).
  (3) Half-open connections counted against the grant's quota, and a
  per-session limit on them (a SYN flood is bounded by the listener's
  slice only). (4) SYN cookies, SACK, timestamps (still `crate::tcp`'s
  gaps). (5) `EXPORT`/`IMPORT` of sockets, `SHUTDOWN` of the read side,
  `NODELAY`/keep-alive options on the ring, a per-socket MSS. (6) TCP
  timers do not run while the link is down (no sends, so `poll` leaves them),
  so a TIME-WAIT does not expire until the link returns. (7) The stack-wide
  backstop's test at the limit, and a fuzz target that reaches accepted
  connections more often (the coverage-guided run decides). (8) The stack's use of
  `Verdict::AcceptFirst` (data that arrives ahead of `accept`) has no service
  test of its own; `crate::tcp` tests the verdict. (9) RFC 6056 algorithm 3 for ephemeral ports (per-destination
  offsets); random picks are used. (10) The `net` stack was ~93 KiB and is
  built by value before it moves to the heap, so the program's stack grew
  (root gives `net` 192 pages): building it in place would be better.
  (11) Two threads (11.1 review, answer 1) are still not done; the
  data thread polls every 2 ms when idle.

## 12. Open questions

1. **A grant by host name.** "This program may reach `example.org`" needs
   the stack to bind resolved addresses to the grant (and to re-resolve).
   Not designed. For now grants are by address.
2. **Session count.** 10 sessions, from the slot arithmetic of 7.2, until
   capability spaces. Is that enough for the first uses?
3. **Rate limits in the grant** (6.1 `rate`): which unit, and whether they
   belong in N3 or N7.
4. **Who gets the DHCP-learned DNS server's answers.** *Decided in N4
   (11.2):* a cache per session, no sharing.
5. **The function spent on a missing `ACCESS_PLATFORM`.** The feature bits
   can only be read after the claim (4.1 step 3). Should `PCI_INFO` report
   virtio device features before the claim (a kernel change)?

## 13. What is unproven

- Everything about smoltcp is from its source at `9061cfc` (2026-12-19).
  The ISN predictability is an argument from the code, not a demonstrated
  attack.
- That QEMU's `virtio-net-pci` with `iommu_platform=on` does all its DMA
  through the emulated VT-d, and that a virtio reset clears its ring state.
  The `block` path shows this for `virtio-blk-pci` only.
- That slirp answers ICMP echo to 10.0.2.2, forwards UDP to the host's
  loopback, and is present in the runners' QEMU and in Homebrew's.
- That OVMF leaves the NIC alone with `romfile=`.
- The virtio-net header length and feature names, until checked against
  virtio 1.2 section 5.1.
- Every line count and every budget size. The 200 ms minimum RTO and the
  1 ms poll were chosen, not measured.
- That one data thread can keep up with a gigabit link. Nothing is
  measured, and `ARCHITECTURE.md` 15's TCP target ("within 20% of Linux") is
  far off.
- The laptop: whether the PCH's GbE can be confined at all, and with what
  rule.
