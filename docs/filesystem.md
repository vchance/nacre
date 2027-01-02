# The file system: a versioned, verified, capability-named store

Status: **accepted**, 2026-12-18. Second revision, 2026-12-16. Stages F0 and F1 are
built (section 24.1): the format note and the core crate `fs`, on the host
only. Stage F3, the file service on a pool in memory, is written in the
smaller form the owner settled after the hostile read
(`docs/review-filesystem-f3.md`). Its machine test passed on `e493254`
(GitHub Actions run 49991334200) and on `7e9a64b` (run 50039155469). Its
protocol is `docs/filesystem-service.md`, accepted 2026-12-17, **which
replaces sections 11, 12.1 to 12.3 and the F3 row of section 24 here for
that stage**. Where this note and that one differ, that one is what F3
builds. Nothing else is built.

**Name.** The owner named the file system **Pearl**, 2026-12-21: what a
nacre-lined shell makes. "A Pearl volume" is one formatted pool; the
partition that holds it is a "Nacre pool partition" (type GUID in
`docs/design-files-on-disk.md`). The crates (`fs`, `files`, `store`) and the
partition type are unchanged. The label and the root record say `PearlLB` and
`PearlRT` since format version 3; a tree node still says `NCRN`.
The owner accepted this note on 2026-12-18 (section 27). The hostile-read
requirement is withdrawn (12x, 2026-12-18).

The owner decided the note's five questions on 2026-12-16
(`docs/review-2026-12-15.md` 12k; section 26.1 here). Three went as
recommended. Two went against the recommendation, and this revision is
written for them: **full `mmap` semantics** (section 12.4, redesigned) and
**real data "when it seems to work"** (section 23, rewritten). A decision
settles a question; it does not accept the note.

Owner's brief: "I want to build something that is devoid from history. Using
all modern designs and capabilities. Maybe that includes version tracking,
etc." So this note does not start from POSIX, ext4, FAT or NTFS. It starts
from what storage devices, workloads and security need now, and from what
Nacre is: a capability microkernel for real machines, drivers in user space
only, the `user` library as the stable interface
(`docs/review-2026-12-15.md` 12a, 12b).

How to read it:

- Every design statement is a proposal. Each decision is a block marked
  **D1** to **D20** with the options, the choice, its cost, and what would
  change the choice.
- Numbers marked *estimate* are derived, not measured. Every number in
  section 21 is a target.
- Facts about other systems carry a source in section 25. A source marked
  **[read]** was fetched and read on 2026-12-15 or 16 (often only its
  abstract or one page; the entry says which). A source marked **[memory]**
  was not read for this note and the claim is from memory; treat it as
  **(unverified)**.
- Statements about this kernel were checked against `master` at `6015293`
  (ABI 3.2) for the first revision and at `4a2aa73` (ABI 3.3: the IOMMU's
  stage 1 built, the queue note revised and re-read) for the second, by
  reading the notes named, not the code.

Words used: a **pool** is one store on one or more devices. A **volume** is a
tree of files and directories inside a pool, with its own history, keys,
quota and policy. An **object** is a file or a directory. A **chunk** is a
piece of a file's data, stored, hashed and encrypted as one unit. A
**checkpoint** is the moment the pool's new state is made durable; a
**commit** is one volume's state at a checkpoint. A **handle** names an open
object inside one client's session; a **grant** is the service's record of
what a handle or a capability may do.

## 1. The design in one page

```
 programs ── handles, transactions ──▶ FILE SERVICE (one per pool)
    ▲  rings + buffer pools              the `fs` core crate: trees, history,
    │  (docs/ipc.md 4.8), client pays    hashes, keys, allocation
    │                                         │ rings + pools the driver
 capabilities travel by IPC                   │ maps for DMA
                                              ▼
 key service ◀── unwrap keys ──        BLOCK SERVICE (one per controller)
 (holds top keys; passphrase, TPM)      read, write, flush, discard: knows
                                        nothing about files
                                              │ registers, interrupt, DMA
                                              ▼  space (docs/iommu.md)
                                           the device
```

1. **The driver is a block driver.** It moves numbered blocks and reports
   what the device can do. The file system is a separate service above it
   (section 4). This is the answer to the owner's earlier question.
2. **One shape on disk: a copy-on-write tree whose every pointer carries the
   hash of what it points to** (BLAKE3, 256 bits). Nothing is overwritten in
   place. A 512-byte root record names the top of everything. Reading
   verifies every block against its parent before a byte leaves the service
   (sections 5, 8).
3. **History is the primitive.** Every checkpoint leaves a commit: a root
   that stays readable. A snapshot is a name for a commit; a branch is a new
   volume that starts at one. Retention policy decides which commits are
   kept. "As of commit C" and "as of time T" are ordinary read-only opens
   (section 6).
4. **Transactions are the primitive, not `fsync`.** A program groups any
   number of changes to any number of objects in a volume; they all happen
   or none do. After a crash the pool is the state after some prefix of the
   committed transactions, in commit order, and contains every transaction
   acknowledged as durable. There is nothing else to know (section 10).
5. **Names are capabilities.** A program holds handles to directories and
   files. A directory handle reaches what is below it and nothing else:
   there is no root, no absolute path, no `..`, no user id. Handles can be
   weakened (read-only, append-only, list-only, time-bounded, a fixed
   version), passed to another program, and revoked (section 11).
6. **Encrypted by default, with keys that are capabilities.** Each object
   has a random key, wrapped by its volume's key, which a key service
   unwraps. Integrity comes from the hash tree, authenticated at its root.
   Destroying an object's key makes every kept version of it unreadable at
   once (sections 7, 9).
7. **Deletion is honest.** Deleting removes a name from the head; the data
   lives until retention drops it. `purge` destroys the key now. Neither can
   promise that flash has physically forgotten (section 7).
8. **Version order never depends on the wall clock.** Commits are ordered by
   a sequence number. Time is recorded as the monotonic clock and a boot
   identifier, with the wall-clock time as an annotation that can be absent
   or corrected (section 14).
9. **A pure Rust core that never does I/O itself.** The `fs` crate is a
   state machine: it is handed completed block reads and writes and emits
   new ones. That makes every crash point, write order and device fault
   reproducible on the host, before any kernel work (sections 22, 24).
10. **Files can be mapped, with full `mmap` semantics** (owner's
    decision): shared writable mappings coherent with reads and writes,
    private copy-on-write mappings, and read-only mappings of any version.
    The file service's cache is the mapped memory and the service is the
    only pager; the kernel gains a small mechanism (a region whose faults
    go to the service) and no page cache. Mapped writes are outside
    transactions. Not needed before stage F3 (section 12.4).
11. **It will hold real data when it seems to work** (owner's decision),
    not when it has passed a gate. A fresh file system is far more likely
    to lose data than ZFS or ext4. Section 23 states that risk once, lists
    the hardening that would reduce it, and names what is provided
    whatever is done: a format version number, a read-only mode, a
    salvage tool and a warning at first mount.

## 2. What Nacre requires of it

From the kernel's notes. These shape the design more than any other file
system does.

| Fact | Source | Consequence here |
|---|---|---|
| No ambient authority: no users, no root, no global namespace | `ARCHITECTURE.md` 2, 6 | No owner, group or mode bits in the core. Access is holding a handle |
| Drivers are user programs; DMA only behind an IOMMU or as named trusted-DMA devices | 12a.10, `docs/iommu.md`, `docs/devices.md` 5 | A block service per controller. The file service never holds a device |
| Bulk data moves in shared rings and buffer pools; the kernel does not read payloads | `ARCHITECTURE.md` 9, `docs/ipc.md` 4.8 | The file protocol and the block protocol are ring protocols |
| Shared memory is hostile: copy out, then validate | `docs/ipc.md` 4.8 | The service reads a client's buffer exactly once, into private memory, before hashing |
| The client pays for a session's memory | `docs/ipc.md` 4.9, 4.14 | Buffer pools and the private pages of a private mapping come from the client's budget. Shared mapped pages are the service's cache (12.4.11) |
| Every page is paid for by one budget; no overcommit, no swap, no demand paging by the kernel; mapping is eager | `ARCHITECTURE.md` 2, 7, `docs/limits.md` 3 | Caches have fixed budgets. Mapped files are served from the file service's own memory, so the first three hold; "mapping is eager" needs an exception (section 12.4) |
| A page fault is delivered to a fault endpoint, not served by the kernel; the handler may map the page and resume the thread | `ARCHITECTURE.md` 7, `docs/faults.md` 3 | Paging a file in on demand needs a user-level pager: the file service. The endpoint is per thread and set by the thread's maker, so the service needs a way to be the handler for one address range only (12.4.4) |
| The kernel queue batches kernel operations; it carries no payload. One queue a thread, entered only by its maker (12c.4). Accepted 2026-12-18, not built | `docs/queue.md` 1, 6.2, 11, 20, 29 | Both services use it to batch `SIGNAL` and `INTERRUPT_ACK` in one `ENTER` (in line, stage Q1) and a watchdog `TIMEOUT` (parked, stage Q3). A block service still blocks in the synchronous `WAIT` on the notification its interrupt signals: a queue may not park a request there (rule P8, decision 12i.3). Data stays on rings |
| The generator refuses when unseeded; the wall clock may be absent, may step, and "confirmed" is weak | `docs/entropy-and-time.md` 6, 7; 12f, 12g.5 | No key or nonce from weak bytes. Ordering never uses the wall clock |
| Trust groups; caches and timing between groups are not promised closed | `docs/speculation.md`, `ARCHITECTURE.md` 3 | A shared file cache is a timing channel between clients. Stated, not solved (section 18) |
| CPU time is a reservation; a shared server needs budgets and donation before it takes untrusted callers | 12a.6, `docs/realtime.md` | File I/O carries no real-time promise. Per-session throttling is the service's job |
| First goal: a self-hosting slice on one PC and one Arm board, signed boot from disk | 12b.1 | Boot from the store is a stage of the plan (section 17) |
| UEFI boots from a FAT partition | `ARCHITECTURE.md` 12 | The ESP stays FAT. It holds the boot image and nothing else |

A correction to the brief this note was written from: `docs/queue.md` is the
queue for *kernel operations*. Its section 1 says it "carries no payload
data (rings do)". The I/O interface of a file service and a block driver is
the ring protocol of `docs/ipc.md` 4.8; the kernel queue is what makes their
wake-ups and interrupt acknowledgements cheap. Nothing in this design
requires the queue; where it is used, stage Q1 (the in-line queue) is
enough, except for the watchdog timeout.

## 3. What others do, and what the research says

### 3.1 Designs

| System | Shape | Taken | Not taken |
|---|---|---|---|
| **ZFS** | Copy-on-write tree of block pointers; each pointer holds the child's checksum, so the tree verifies itself; transaction groups; an intent log for synchronous writes; snapshots by birth time and dead lists; mirrors and RAID-Z heal from good copies [M1]. Default checksum is fletcher4; sha256 and blake3 are options [R1] | Hash in the parent pointer. Group commit. Birth sequence in the pointer and dead lists, with no reference counts. Self-healing. A ring of root records | The intent log at first. Parity RAID. Deduplication. A pointer that names a physical address, so data cannot be moved without rewriting history [M1] |
| **Btrfs** | Copy-on-write B-trees keyed by (object, type, offset); reference-counted extents with back references; a chunk layer mapping logical addresses to devices; data checksums in a separate tree; a log tree for `fsync` [M2]. RAID 5/6 is "unstable", zoned mode "mostly OK" [R2] | One keyed B-tree for all metadata. The chunk layer (our segments, section 5.4) | Reference-counted extents and back references. The log tree. Parity RAID |
| **bcachefs** | B-trees with log-structured nodes and a journal; snapshots as ids in keys [M3]. Whole-file-system encryption with ChaCha20/Poly1305, "only the superblock is stored unencrypted", a chain of trust to the superblock; its note records a nonce-reuse hazard after crashes [R3]. Removed from the mainline Linux kernel in 6.18 after years of work [R4] | A stream cipher with a nonce per written block, possible because nothing is overwritten. The warning about nonces | Snapshot ids in keys. The journal at first |
| **APFS** | Copy-on-write metadata, file clones, read-only snapshots, per-file keys [R5]. Checksums cover metadata, not user data, as of the 2016 review [R6] | Per-object keys. Cheap clones as a later feature | No data checksums |
| **Fxfs** (Fuchsia) | A user-space Rust file system: object stores whose metadata is LSM trees, a logical journal for transactions, reference-counted extents, copy-on-write data [R7]. Per-file keys, wrapped by a separate crypto service; AES-XTS for data; object count, allocated extents and volume names stay visible; secure erase "is not planned", and "the only practical solution is to roll the wrapping keys (which should not be stored on flash)" [R8] | A separate key service. Per-object wrapped keys. The honest statement about erase. Proof that a serious user-space file system on a capability system is practical | LSM trees (D3). AES-XTS |
| **HAMMER2** | Copy-on-write radix trees, 128-byte block references with up to 512 bits of check code, writable snapshots, a free map with no reference counts and a "bulkfree" scan, up to four volume headers, "this is NOT an fsck" recovery [R9] | No reference counts. Several root copies. Rebuilding the free map from reachability, as a recovery tool | The scan as the normal way to free |
| **WAFL** | Copy-on-write with consistency points and cheap snapshots; later, virtual block numbers so data can move under a volume [M4] | An address indirection between the tree and the device (section 5.4) | |
| **LFS, F2FS** | Write everything as a log; clean segments to reclaim space. F2FS is built for flash and uses append-only logging [R10]; its node address table stops one update from rewriting a path to the root [M5] | Sequential allocation inside open segments | Cleaning as the normal path on ordinary devices |
| **XFS** | Extent B-trees, a journal, reflink with reference counts, and a reverse map from blocks to owners used by online check and repair; its test plan corrupts every field of every metadata record [R11] | Field-by-field corruption testing of the format | Overwrite in place |
| **BetrFS, Bε-trees** | A write-optimised index in a kernel file system: fast small writes and metadata updates; deletes, renames and large sequential writes needed more work [R12] | Batching changes in memory before they reach the tree | Message buffers inside nodes (a later format version could add them) |
| **git; Perkeep, restic, Borg, Kopia, casync; IPFS, Iroh** | Content-addressed: an object's name is its hash; trees of hashes; history as a chain of commits [M6]. restic: files never modified, named by SHA-256, content-defined chunks of 512 KiB to 8 MiB, AES-256-CTR with Poly1305, and a threat model that lists what a reader of the storage learns [R13] | History as a chain of roots with hashed identity. Diff by skipping equal subtrees. A written list of what leaks | Addressing by content on the read path (D1). Content-defined chunking |
| **Dolt, Prolly trees** | A B-tree whose node boundaries are chosen by hashing the content, so the tree depends only on the data ("history independence"); diff cost "scales with the size of the differences"; random writes cost slightly more than a B-tree [R14] | The diff property, which a copy-on-write tree with hashes also has within one history | History independence (D3) |
| **Tux3, NILFS2** | Versioned or log-structured Linux file systems with continuous snapshots [M7] | Continuous checkpoints as history | |

### 3.2 Interfaces

| System | Shape | Taken | Not taken |
|---|---|---|---|
| **WASI filesystem** | No global namespace: every call takes a directory handle and a path "looked up relative to the given handle, and sandboxed to be resolved within that directory"; credits CloudABI and Capsicum [R15] | Exactly this, as the only way to name anything. It also means WASI maps on with no translation of authority | Its POSIX-shaped operations as the core |
| **Capsicum, CloudABI** | File descriptors as capabilities with rights; lookups relative to a directory descriptor [R16, title only; M8] | Rights on handles | A capability mode added to a system with ambient authority |
| **Fuchsia** | Directories are capabilities routed between components; a component's namespace is built by its parent [M9] | The namespace as a table of handles given at spawn | |
| **Plan 9** | Per-process namespaces assembled from file servers [M10] | Per-program namespaces | "Everything is a file" (WASI's note argues it conflicts with least authority [R15]) |
| **Genode, seL4** | File-system sessions to user-space servers; Genode's block encrypter (CBE, now "tresor") is a separate component with keys held apart [R17]. Cogent produced verified file-system code for seL4-style systems [R18] | Keys held apart from the store | |
| **io_uring, NVMe** | Submission and completion rings | Already Nacre's ring protocol | |

### 3.3 What the research says

- **Application crash safety on POSIX is folklore.** A study of eleven
  widely used systems (databases, key-value stores, version control) found
  60 crash vulnerabilities, because correctness "depends heavily" on
  file-system behaviours that differ between six Linux file systems [R19].
  The cure is an interface that says what survives: section 10.
- **The bugs are in the `fsync` path.** In five years of Linux crash bugs,
  most reproduce with three or fewer operations and all follow
  `fsync`-related calls; the same tools found ten new bugs in mature file
  systems, seven present since 2014 [R20]. This is why the first stages have
  no intent log (D7), and why bounded exhaustive crash testing is cheap and
  effective (section 22).
- **A failed write must not be hidden.** On ext4, XFS and Btrfs, after a
  failed `fsync` "pages are always marked clean"; none of five major
  applications handled it correctly [R21]. Here a failed checkpoint fails
  the volume (section 10.4).
- **Disks return wrong data without saying so.** Over 41 months and 1.53
  million drives, more than 400,000 checksum mismatches; nearline drives an
  order of magnitude worse than enterprise ones [R22]. A hash in the parent
  catches bit rot, misdirected writes and lost writes [M1].
- **Redundancy is not enough unless it is used.** Eight distributed stores
  "do not consistently use redundancy to recover from file-system faults"
  [R23]. Section 8 says what is done with each failed read.
- **Ordering by flush is expensive.** A cache-barrier command and an
  order-preserving block layer gave large speed-ups by avoiding flushes
  [R24]. Nacre's block interface promises no ordering at all (section 4.3);
  the cost of flushes is spread by group commit.
- **Stacked logs fight.** A log-structured file system on a log-structured
  flash layer randomises the workload and runs two uncoordinated garbage
  collectors [R25]. So: no cleaning on ordinary flash (section 5.4).
- **Atomic writes are arriving.** Linux gained `RWF_ATOMIC` for torn-write
  protection, using what NVMe and SCSI devices offer; databases want it to
  drop double writes [R26]. This design needs no atomicity from the device
  (section 5.5); the block interface reports it for later use.
- **Erasing a file on flash by overwriting does not work reliably**, and
  built-in erase commands are not always implemented correctly [M11; the
  conference page was read, the findings are from memory].
- **Verification.** FSCQ proved a file system crash-safe in Coq [M12].
  Yggdrasil defined *crash refinement* (every disk state the implementation
  can leave, crashes included, is one the specification allows) and checked
  it automatically for a small journaling file system [R27]. A verified
  Bε-tree key-value store reached query speed similar to unverified ones
  with a large proof effort [R28]. SquirrelFS made the Rust compiler check
  the order of updates with typestate, for persistent memory [R29]. Amazon's
  S3 storage node used executable reference models and property tests in
  place of proof, and "prevented 16 issues from reaching production",
  crash-consistency and concurrency faults among them [R30]. The last is
  the method one person can afford (section 22).
- **Persistent memory.** Intel ended Optane in 2022 [M13]. Byte-addressable
  persistent storage is not designed for here.

## 4. Services, and the block interface

### 4.1 Who does what

**D1 (structure).** *Options:* (a) one storage server holding driver and
file system; (b) a block service per controller and a file service per pool;
(c) also split the file service into cache, allocator and name servers.
*Choice:* (b), with a small key service beside it. *Cost:* one more hop for
every block, and two protocols to keep stable. *Why:* the driver is the
part that touches hardware and differs per device; the file system is the
part that must never be wrong. A driver fault then cannot read or change
file data it has not been handed, and on an encrypted volume it sees only
ciphertext. *Would change it:* a measured cost of the hop above about 10% on
the target benchmark (`ARCHITECTURE.md` 2, conflict rule 5, would still
prefer the split).

| Service | Holds | Trusted for |
|---|---|---|
| **Block service** (one per controller) | The PCI function (`PCI_CLAIM`), its registers (`DEVICE_MEMORY` of a BAR), its interrupt and one DMA space (`docs/iommu.md` 11.4) | Availability only. Not integrity (the hash tree catches it). Not secrecy on encrypted volumes. *Unless* its device is `TRUSTED` (trusted-DMA): then it is in the trusted base (`docs/devices.md` 5). The kernel's mark (`CONFINED`, `WEAKER`, `TRUSTED`) is passed up in `INFO` |
| **File service** (one per pool) | Block-range capabilities for its pool's partitions; unwrapped keys of unlocked volumes; the caches | Everything about its own pool; nothing about any other pool |
| **Key service** | The keys that unwrap volume keys | Secrecy of locked volumes |
| **Storage manager** (part of the root task at first) | Whole-device block capabilities; the partition table reader; the manifest of who gets which root handle | Handing out the right things |

One file service **per pool** is a security decision. Mounting a file system
is parsing data an attacker may have written (a found USB stick). In a
monolithic kernel that parser runs with all authority. Here the instance for
a removable device holds one block capability and its clients' sessions, and
a fault in it ends there.

### 4.2 What the block service offers

A session is a ring pair and buffer pools (`docs/ipc.md` 4.8, 4.9). The pool
memory is allocated from the file service's budget; the block service is
given a capability to it and maps it for the device (`DMA_MAP`,
`docs/iommu.md` 11.4, built for Intel VT-d as ABI 3.3), so the device reads
and writes the shared pool directly and the block service copies nothing.

As built, DMA has a shape the protocol must fit:

- **A window is one whole memory object of at most 512 pages (2 MiB), and
  a DMA space has at most 64 windows.** That is at most 128 MiB a
  controller, less what the driver maps for its own queues. So the pool
  is a set of memory objects of at most 2 MiB each, a request's buffer
  lies inside one of them (the largest transfer is 2 MiB, which holds the
  largest chunk), and windows are made once, when the session is set up,
  not per request. `DMA_MAP` and `DMA_UNMAP` are holds of the world lock
  with a wait for the IOMMU inside them (`docs/realtime.md` 7), which is
  one more reason.
- **The pool is an I/O pool, not the cache.** The caches are never DMA
  windows: 128 MiB would not hold them, and the device must see only
  ciphertext buffers the file service has finished with, never a page a
  client can write (12.4.6).
- **A window goes with the memory capability it was made through.** If
  the file service deletes or revokes the capability it gave, or ends,
  the kernel unmaps the window and waits for the IOMMU before the memory
  is reused. A device cannot write into memory the file service has
  freed.
- **One device a space, and a function is handed out once a boot**
  (`quality::SPENT` afterwards), since nothing resets a device yet. A
  block service that ends cannot be given its device again before a
  reboot (section 17.4).
- **Not every controller is handed out.** Stage 1 hands out only a
  function on a root bus that is function 0 of a single-function device,
  under a unit with no firmware-reserved region (`docs/iommu.md` 11.4,
  12.2). That covers virtio-blk-pci under QEMU. A drive behind a bridge
  or a root port, as NVMe drives on real machines are **(typical;
  unverified per machine)**, waits for a later IOMMU stage, and AArch64
  has the calls and no functions (12.4 there). A function is named
  trusted-DMA only where the machine has no `DMAR` table at all.
- **A trusted-DMA device has no translation** and the kernel pins
  nothing for it (`DMA_PHYSICAL`): the driver must keep the memory while
  its device may use it. For such a device the pool is allocated by the
  storage manager, from a budget that outlives both services, and lent
  to both.

`INFO` answers, once and again after a change:

| Field | Why the file service needs it |
|---|---|
| Logical and physical block size (512, 4096, larger) | All addresses are in 4 KiB units; a device with larger logical blocks is refused |
| Capacity, largest transfer, optimal transfer size | Sizing writes |
| Queue depth: requests the device takes at once, and the number of queues | Back-pressure; one ring per I/O thread |
| Volatile write cache present; `FLUSH` supported; `FUA` supported | The commit protocol (section 5.5). A device with a volatile cache and no flush is opened read-only |
| Power-fail atomic write size | Reported, not relied on |
| Discard: supported, granularity, whether discarded blocks read as zero | Telling flash what is free |
| Zoned: no, or zone size, zone capacity, open and active zone limits | Sequential-only devices (section 5.4) |
| Read-only, removable, rotational | Policy |
| Identity: model, serial, a stable id | Assembling a pool from the right devices |
| The kernel's DMA mark for the device: `CONFINED`, `WEAKER` (no interrupt remapping) or `TRUSTED` (`abi::dma::quality`, from `DMA_INFO`) | The weaker-isolation marks must reach the holder (12e.3) |

Requests:

| Request | Meaning |
|---|---|
| `READ (block, count, buffer)` | |
| `WRITE (block, count, buffer, FUA?)` | With `FUA`, durable when it completes |
| `FLUSH` | Every write that **completed before this request was submitted** is durable when it completes successfully, subject to what a failed flush gave up (4.3, rule 6) |
| `DISCARD (range)`, `WRITE_ZEROES (range)` | |
| `ZONE_APPEND (zone, buffer)` → block; `ZONE_REPORT`, `ZONE_RESET`, `ZONE_FINISH` | Zoned devices only |
| `EVENTS` | Removal, capacity change, error and wear counters |
| `SANITIZE` | Whole-device erase; a separate capability, never given to the file service by default |

These map directly onto virtio-blk, whose specification defines the same
durability rule ("a write becomes stable once it is completed and" a flush
sent after it completes, or `FUA` was set, or the cache is write-through),
feature bits for flush, discard, write-zeroes, topology, multi-queue, zoned
and secure erase, and request types to match [R31]; and onto NVMe [M14].

### 4.3 The contract, which is short

1. **No ordering.** The block service may run requests in flight in any
   order. The only way to order two writes is to wait for the first to
   complete. The only way to make them durable is `FLUSH` after completion,
   or `FUA`.
2. **After power loss**, any write not covered by a completed flush may be
   absent, present, or torn; the blocks it targeted may hold anything. The
   file service also assumes that blocks *near* an interrupted write may be
   damaged on some flash [M15], and catches that by hash.
3. Two writes in flight to overlapping blocks are undefined. The file
   service never issues them.
4. A completed request reports success, a medium error with the failing
   block, a timeout, or that the device is gone.
5. A block capability names a range and rights. `derive` narrows the range
   or drops write. Bounds are enforced by the block service.
6. **What the promise needs of a drive, after a failure.** A flush that
   succeeds (or a write with `FUA`) is true for everything written **since the
   last flush that failed**. It says nothing of what was written before that
   one: the drive may have given it up and may go on showing it to reads.
   Giving writes up is reported as a failure, at least once, to the client
   that wrote them. What was once stable stays stable.
7. **A failure is every sharer's.** A `FLUSH` covers the whole drive,
   whatever range a client holds. So when a `FLUSH` fails, or a `WRITE` or
   `WRITEV` that the drive was given is not reported done, every *other*
   client that has completed writes not yet covered by a successful `FLUSH`
   has its next `FLUSH` answered with a failure, once. Its writes may be
   lost although reads still show them and the drive would take its flush.
   The client that had the failure is not told again, and a client with no
   uncovered writes is not disturbed. There is no `FUA` to treat alike: no
   service here takes one.

   The block service keeps this by badge (`nacre_blk::Unflushed`), so it
   outlasts a session that the same client opens again; `RELEASE`, the
   supervisor's word that the client is dead, ends it. The status is the one
   a failed flush has, `MEDIUM` at block 0, and the drive is not asked. The
   storage manager is one client of the block service with two of its own,
   and keeps the same record between those two (its failed flush is
   `INVALID`, as before).

   What this does not cover:
   - a new driver instance knows nothing of the last one. A client whose
     driver was replaced must take everything after its last successful
     `FLUSH` as unknown (`docs/design-restart.md` 5.4);
   - a client that dies before it was told takes the knowledge with it: its
     successor, where it has a new badge (a new instance of the file
     service), reads what the drive then shows. The stick's writer badge and
     the storage manager's two clients are not new each time: where no
     `RELEASE` came between, a successor is answered what its predecessor was
     owed, which errs on the safe side.

   A client that keeps hitting a bad block can bring another client's pool to
   read-only until a restart, each failed write failing that pool's next
   flush. This is accepted: nobody can tell from outside which writes the
   drive gave up with the one that failed.

   What the drive answers is the failure's status, not the request's: a write
   or a flush that the drive failed, with whatever status, is `MEDIUM` (a
   write-protect status is `READ_ONLY`). `INVALID` is what a client takes for
   a replaced driver, so it is kept for what the driver refused itself.

   The record holds 16 clients. Past that, a failure leaves writers that
   nobody can name, and from then on a client that is not in the record is
   failed once when it is met, and every time if there is no place for it.

Nothing in it mentions files, pools, checksums or keys. A FAT reader for the
ESP, a raw image writer and this file system use the same interface.

**Partitions.** The block service exposes whole devices. A GPT reader, a
host-fuzzed library, runs in the storage manager, which derives one range
capability per partition. The driver stays free of parsers.

### 4.4 What a device may do that the design must survive

| Reality | Handling |
|---|---|
| Flash rewrites and moves data under a translation layer; small random writes amplify | Nothing overwritten in place; allocation is sequential in open segments; freed space is discarded in whole ranges |
| A consumer drive may acknowledge a flush it has not done **(known to happen; no source read)** | Cannot be fully defended. Mitigations: the last several roots stay intact and their blocks are not reused for a set number of checkpoints, so recovery can step back; a host tool tests a device by cutting power (section 22) |
| Zoned devices (NVMe ZNS, SMR disks): zones "must be written sequentially"; zone append lets the device choose the place; limits on open and active zones [R32] | Designed for, not built: section 5.4 |
| Sector sizes of 512 or 4096; larger atomic units on some NVMe | 4 KiB is the store's unit |
| Persistent memory | Out of scope |
| A device disappears (USB) | The pool suspends; section 17.3 |

## 5. The on-disk model

### 5.1 The unit, and how it is found

**D2 (addressing).** *Options:*

- (a) **Content-addressed**: a block's name is its hash; pointers are
  hashes; an index maps hash to place (git, restic, Perkeep, IPFS).
- (b) **Located and verified**: a pointer holds an address *and* the hash of
  the target (ZFS, HAMMER2).
- (c) Located only, with checksums kept elsewhere or not at all (ext4, XFS,
  APFS for data).

*Choice:* (b). *Why not (a):* every read would go through a hash-to-place
index, a large mutable structure with no locality, which is the well-known
cost of ZFS deduplication tables; garbage collection replaces freeing;
large files that change in the middle (databases, disk images) fit badly;
and equal blocks having equal names leaks which data is the same once
encryption is on (ZFS documents this for dedup [R33], and content-defined
chunking has its own published fingerprinting attacks [M16]). *What (b)
keeps of (a):* the tree is a Merkle tree, so a root hash names an exact
state; two versions are compared by skipping subtrees whose pointers are
equal; a signed manifest can name the system volume by one hash, which is
the "read-only, content-addressed store, verified by hash on read" that
`ARCHITECTURE.md` 10 asked for, as a use of this store and not a second
one. *Cost:* no deduplication; identical data written twice is stored
twice. *Would change it:* syncing between machines becoming the main
workload. Then a hash-to-place index is added as a secondary index over
the same blocks; the format reserves a table for it.

**D3 (the tree).** *Options:* (a) a copy-on-write B+tree of keyed items
(Btrfs); (b) LSM trees with a journal (Fxfs); (c) a Bε-tree (BetrFS);
(d) a Prolly tree (Dolt). *Choice:* (a): one node format, one parser, one
set of invariants to test and fuzz. *Why not the others:* an LSM needs
compaction, a journal and space management for layers, three more things
that must be crash-safe; Bε-tree buffers speed small writes that group
commit already batches in memory; a Prolly tree's history independence
matters when two machines build trees separately and compare them, which
this design does not do, and it costs more per write [R14]. *Cost:* a
change to one item rewrites its path to the root at the next checkpoint
(the "wandering tree"), about four 16 KiB nodes for a volume of a billion
items (*estimate*). Group commit shares those rewrites among all changes
in the checkpoint. *Would change it:* measured write amplification above
the targets of section 21 on small-file workloads.

### 5.2 What is in the tree

Every volume is one tree of items sorted by key:

```
key = (object id: u64, kind: u8, rest)

 kind RECORD            → size, link count, kind (file | directory),
                          created-at and changed-at sequence numbers,
                          chunk size, key id, flags
 kind ATTR,  name       → bytes (small)
 kind ENTRY, name       → object id, kind          (directories only)
 kind CHUNK, offset     → pointer                  (files only)
 kind INLINE            → the whole content of a small file
```

- **Object ids** are 64-bit, per volume, never reused, so an id means the
  same object in every commit.
- **A directory is a sorted map** from name to object. Listing is a range
  scan in name order, resumable from the last name seen, with no hash table
  and no fixed-size slots. Names are valid UTF-8, at most 255 bytes, no `/`
  or NUL, compared byte for byte. The store does not normalise or fold
  case: Unicode's tables change between versions and a format must not.
- **A file is a sorted map** from offset to chunk. A missing chunk reads as
  zeros, so sparse files need nothing special, and punching a hole is
  deleting items.

A **pointer** is 88 bytes (`docs/filesystem-format.md` 3):

```
 virtual address (8) | stored length (4) | logical length (4) |
 BLAKE3 of the stored bytes (32) | birth sequence (8) |
 nonce (24) | compression, kind, flags (8)
```

Nodes are 16 KiB, so an interior node holds about 180 pointers
(*estimate*).

**D4 (hash).** *Options:* a fast non-cryptographic checksum (crc32c,
xxh3, fletcher4), SHA-256, BLAKE3, or a choice per pool. *Choice:* BLAKE3,
256 bits, always. A cryptographic hash is what turns "detects accidents"
into "detects tampering, given an authenticated root" (section 9), and
BLAKE3 is fast in software on both targets and has a `no_std` Rust
implementation [M17]. One algorithm means one code path. *Cost:* CPU on
every read and write (targets in section 21), and 32 bytes a pointer.
*Would change it:* the Arm board failing its throughput target. The
format carries an algorithm id so a second one can be added; it is not
offered as a tuning knob.

### 5.3 Files: large, small, sparse

**D5 (data unit).** *Options:* fixed 4 KiB blocks; extents of any length
with one checksum; variable chunks cut by content; fixed-size chunks with
a per-file size. *Choice:* each file has a chunk size, a power of two from
4 KiB to 1 MiB, default 128 KiB, set at creation (small for a database
file, large for media). Each chunk is compressed (later), encrypted and
hashed on its own and has its own pointer. The last chunk is short.
*Cost:* reading one byte reads and verifies one chunk; metadata is about
0.07% of data at 128 KiB (*estimate*: 88 bytes a chunk, plus interior
nodes). *Why not content-cut chunks:* they exist to find shared data for
deduplication, which D2 gave up. *Would change it:* nothing foreseen;
this is ZFS's record size, which has held up [M1].

- **Small files** up to about 2 KiB are stored inline in the tree, in the
  leaf beside their record: one read gets name, attributes and content.
  Inline content is encrypted under the object's key like any chunk.
- **Large files** are limited by the 64-bit offset. A 1 TiB file at 128
  KiB chunks has about 8 million pointers, about 750 MiB of tree
  (*estimate*); at 1 MiB chunks an eighth of that.
- **Overwriting the middle of a file** writes new chunks elsewhere and
  changes pointers. With history kept, the old chunks stay until retention
  drops them. A file rewritten at random therefore fragments and holds
  space; such files belong in a volume whose policy keeps no history
  (section 6.3).
- **Attributes** are a small sorted map per object: names are namespaced
  strings (`posix.mode`, `user.…`), values at most 4 KiB. The core gives
  no attribute a meaning.
- **Not there:** access times; owner, group and mode; device nodes,
  sockets and pipes; symbolic links (section 11.4).

### 5.4 Addresses, segments, devices

A pointer's address is **virtual**. The virtual address space is cut into
fixed-size **segments** (64 MiB, *to be measured*), and a small table maps
each segment to one or more places on devices:

```
 pointer ──▶ virtual address = segment number, offset
                  │
            segment table (in memory; a few bytes per 64 MiB)
                  │
                  ▼
     device A, block n      [and device B, block m for a mirror]
```

**D6 (indirection).** *Options:* (a) physical addresses in pointers (ZFS,
HAMMER2); (b) a map entry per block or extent (WAFL's virtual block
numbers); (c) a map per segment (Btrfs chunks). *Choice:* (c). *Why:* with
(a), moving any block changes its parent, and so every root that ever
reached it, which with kept history is every commit: ZFS has never been
able to move data for that reason [M1]. With (c) a whole segment can be
copied to another place and the table changed, with no tree touched:
that gives removing or replacing a device, mirrors chosen per segment,
and repair of a damaged copy by rewriting it elsewhere. The table is
small enough to hold in memory, so the indirection costs no I/O. *Cost:*
one table, found from the root record through a short list of bootstrap
segments; and (c) cannot compact a half-empty segment, which (b) could.
*Would change it:* zoned devices becoming a target. A zone cannot have
its holes reused, so cleaning must copy live data to new offsets; a
relocated segment then carries a short list of moved runs. The pointer
format does not change.

**Free space** is a table of free ranges in the pool tree. Allocation is
sequential inside a few open segments (one per I/O thread and kind of
data), which is what flash and zones like. On ordinary devices freed
ranges are reused in place and discarded in batches; there is no cleaner.

**Redundancy.** Per segment: one copy, two copies on one device (for
metadata on a single-device pool), or mirrored across devices. Metadata
always has two copies. **No parity RAID** (section 19).

### 5.5 The root, and making a checkpoint durable

```
 device:  | label | root ring A | ......... segments ......... | root ring B |

 root record (512 bytes, one sector): sequence number, pointer to the pool
 tree, write epoch, format version and feature flags, its own hash, and a
 MAC under the pool key
```

Each ring has 64 slots, written in turn, so the newest valid record is
never the one being overwritten. **A slot is one 4 KiB block** with the
record in its first 512 bytes (corrected by the format note,
`docs/filesystem-format.md` 12.1: with eight records to a block, a torn
write of the newest on a device with 4 KiB logical blocks would take the
seven before it, in both rings at once). The **pool tree** holds the pool-wide
tables: volumes, commits, pins, the dead table, free space, segments,
keys, boots (section 14).

A checkpoint:

1. Write every new chunk and node, in any order, as fast as the device
   takes them.
2. `FLUSH`.
3. Write the root record to the next slot of every ring (`FUA` where the
   device has it; otherwise write, then `FLUSH`).

Opening a pool: read every slot of every ring, take the record with the
highest sequence number whose hash, MAC and pool-tree root verify. There is
**no log to replay and no check to run**; opening costs the same after a
crash as after a clean stop. If the newest root's tree is damaged, the
previous one is tried, and so on, **for reading**. An open for writing
that finds only an older root readable refuses, and writes on from it
only when a person says so through the host tool or the salvage tool:
going on gives up every checkpoint after that root (owner's decision,
12o.1; `docs/filesystem-format.md` 7 has the rule and the one write the
override makes).

**A freed block is not reused until the checkpoint that freed it is
durable, plus a reuse delay** (default 3 checkpoints), so that the last
few roots stay whole even on a device that flushed late. The root an opening
reads may be in the drive's cache only, so nothing that waits is reused until
this instance has made sure of that root, by a second copy of it that it wrote
and had flushed (the take-over, `docs/filesystem-format.md` 7.3 and 8). Under rules 2 and 6 of 4.3, nothing the
newest root on the medium names is then written over, however many roots in a
row were lost before it.

The design needs nothing of the device but that a completed flush means
durable. It needs no ordering and no atomic write: a torn root record
fails its hash and the slot before it is used.

**D7 (commit protocol).** *Options:* (a) as above, group commit only;
(b) add an intent log so one small durable transaction costs one small
write (ZFS's ZIL, Btrfs's log tree, Fxfs's journal). *Choice:* (a) for
stages F1 to F5. *Cost:* a durable commit costs the changed tree paths, a
flush and the root writes: at least two device round trips. A program
that makes many separate durable commits a second (a database without
its own batching) is slow; commits that arrive together share one
checkpoint. *Why:* the log is a second recovery path that must agree with
the first in every case, and it is where mature file systems still have
bugs [R20]. *Would change it:* the durable-commit latency target of
section 21 missed on a real workload. Then a logical intent log is added
as a format feature, with replay tested by the same crash harness.

## 6. Versions and history

### 6.1 The model

**D8 (history).** *Options:* (a) no versions; snapshots on request (ZFS,
Btrfs, APFS); (b) every checkpoint is a kept commit, thinned by policy
(NILFS2-like, HAMMER-like); (c) every transaction is a commit (git-like);
(d) versions per file. *Choice:* (b), per volume. *Why:* with
copy-on-write the old root already exists at every checkpoint; keeping it
costs the space of what changed and one small record. (c) would make
every small write a root write. (d) cannot give a consistent view of
several files at one moment, which is the point of a snapshot; per-file
history falls out of (b) anyway. *Cost:* deleted and overwritten data
holds space until retention drops it; freeing is by dead lists
(section 6.4), the part of the design most able to lose data silently.
*Would change it:* nothing now: decided as chosen (owner, 12k.1).

- There is **one sequence number per pool**, increased at every
  checkpoint. It orders everything.
- A **commit** is `(volume, sequence number)` → the volume tree's root
  pointer, the parent commit's id (two for a recorded merge), the boot
  identifier and monotonic time, and an optional note from the committer.
  Its **id** is the hash of that record, so ids chain like git's: a
  commit id fixes the volume's whole content and the history behind it.
- A **pin** is a name for a commit that retention will not drop (a
  snapshot). Making one is one small item: constant time.
- A **branch** is a new volume whose first commit's parent is a commit of
  another volume. It shares every block with it, costs one item to make,
  and is writable. A branch pins the commit it started from.
- **The head** is the newest commit plus the changes not yet checkpointed.

### 6.2 Asking for the past

- `open_at (directory handle, commit)` gives a read-only handle to the
  same directory as it was at that commit. `commit` is an id, a sequence
  number, a pin's name, or a time (section 14 says what a time means).
  Needs the `HISTORY` right.
- `versions (file handle)` lists the commits at which that object changed.
  Each object record holds the sequence number of its last change, so the
  walk is one lookup per version, newest first.
- `diff (commit A, commit B, under this directory)` streams the changed
  objects and ranges. Subtrees whose pointers are equal are skipped, so
  the cost follows the size of the difference.
- `watch (directory handle)` signals when a commit changes something
  below it; the program then asks for the diff since the commit it last
  saw. This is the change-notification interface, and it cannot drop
  events, because it is derived from history instead of queued.
- `restore` is a transaction that copies an old commit's content into
  the head. **It writes the data again.** The first two revisions said it
  shares the old chunks; the format note (`docs/filesystem-format.md` 9)
  shows that is wrong: the dead-list rule of 6.4 rests on a block being
  reached by one unbroken line of commits, and a pointer copied back into
  the head after its block was listed dead would be freed under the head
  when the old commits go. Sharing needs the count for shared chunks that
  D9 reserves for file clones. Not in F1.

**Merge is not in the core.** The core gives `diff`, shared chunks, and
"commit this transaction only if the head is still commit C". A merge
tool for some kind of content is a program that uses them and decides
what a conflict is. The commit record can hold a second parent so a merge
can be recorded.

### 6.3 Retention and space

A volume's policy says which commits are kept. Default (owner's to
change):

| Age | Kept |
|---|---|
| under 1 hour | every checkpoint (at most one every 5 seconds) |
| under 2 days | one an hour |
| under 30 days | one a day |
| older | one a week, for a year |
| pinned | until unpinned |

- **History never causes a write to fail while unpinned history could be
  dropped.** When a volume nears its quota, the oldest unpinned commits go
  first. Only the head plus pinned commits can fill a volume.
  *Decided since (owner, `docs/review-2026-12-15.md` 12p to 12r), and built
  in the core:* versions go oldest first with no protected recent window,
  never the current one, never a pinned commit and never one that alone
  holds a version of a file marked "never purge"; when nothing may be
  dropped the write fails. Dropping by age happens only while the wall
  clock is reported as confirmed and is not behind the newest commit's
  stamp, and one pass takes at most a set share of the history. A file can
  also be marked "no history" by itself, without a volume of its own. The
  exact rules are `docs/filesystem-format.md` 5.1, 6.1 and 8. The "at most
  one every 5 seconds" of the table is not a rule of the core; the file
  service keeps a gap between checkpoints (`docs/filesystem-service.md` 6).
- A volume reports three numbers: bytes the head uses, bytes only history
  uses, bytes only pins hold. A program can ask what dropping a given
  commit would free.
- A policy of **no history** keeps only the reuse delay. It is for build
  output, caches and database files. Such data gets its own volume; making
  a volume is cheap.

### 6.4 Freeing with history kept: dead lists, no reference counts

**D9 (space tracking).** *Options:* (a) a reference count per extent with
back references (Btrfs, XFS reflink, Fxfs's allocator); (b) birth
sequence numbers and dead lists (ZFS); (c) no tracking, and a scan of all
live trees to find free space (HAMMER2's bulkfree); (d) a snapshot id in
every key (bcachefs). *Choice:* (b), with (c) as the checker and the
repair tool. *Why:* history here is a line of commits per volume, which
is the case (b) handles exactly, with no counter to get wrong on every
write.

The rule. Every pointer records the sequence number at which its block
was born, *b*. When a volume replaces or deletes that block at sequence
number *k*:

- if no kept commit of the volume lies in `[b, k)`, the block is free;
- otherwise an entry `(k, b, address, length)` goes into the volume's
  dead table.

When retention drops commit *r*, whose kept neighbours are *p* before and
*n* after, the entries with `p < b ≤ r < k ≤ n` are freed: those are
exactly the blocks only *r* held. The table is keyed by *k*, so this is a
bounded range scan.

Branches follow ZFS's rule: a block born before the branch point belongs
to the commit the branch started from, which is pinned while the branch
exists. A branch that deletes inherited data frees nothing until the
branch or its origin goes.

*Cost and risk:* an error here frees a block that a kept commit still
uses; the block is later overwritten, and the loss is noticed only when
that old version is read. Defences: the test oracle walks every kept
root and checks that reachable and free never overlap and together cover
the pool (section 22); the offline checker does the same on a real pool;
scrub reads every kept commit (section 8). *Would change it:* file
clones (two files sharing chunks) becoming a wanted feature. That needs a
count for shared chunks only, as ZFS added later [M1]; a pointer flag is
reserved, and it is not built in any planned stage.

## 7. Deletion and erase: the honest answer

Keeping history and erasing data pull against each other. What each
operation does and does not do:

| Operation | Does | Does not |
|---|---|---|
| `remove` (a name) | Removes the entry from the head. The object goes with its last name. A program that still has it open is told so: its next read or write answers "removed", and history keeps the old version (owner, 12t; this row first said the object lived until the last open handle was closed, which the core never did: review F-14) | Free space now, or make the data unreadable: every kept commit still holds it, readable by a holder of `HISTORY` |
| Retention dropping a commit | Frees the blocks only that commit held, and discards them (TRIM) | Promise the flash has erased them |
| `purge` (an object; needs `ADMIN`) | Destroys the object's key (section 9). Every version of its content, in every kept commit, becomes unreadable at once, in constant time. Its blocks are freed as commits expire | Remove its **name, size and attributes** from old commits; they stay until those commits are dropped. `purge` can also drop the commits, at the price of the rest of their history |
| Destroying a volume | Destroys the volume key and frees everything | |
| Destroying the pool key, then `SANITIZE` | The strongest erase there is | |

Three limits no file system can remove, stated so nobody relies on more:

1. **Flash keeps old copies.** A discarded or overwritten block may stay
   in the device's spare area until its erase block is recycled, and
   overwriting a file does not reliably remove it [M11]. So "erased" here
   always means *the key is gone*, and the question becomes whether the
   key is gone.
2. **The destroyed key was itself stored on flash**, wrapped by the
   volume key. An attacker who later gets the volume key (a passphrase)
   *and* recovers the old wrapped key from the flash's spare area can
   read purged data. Closing this needs a top key held off the flash and
   rolled at each purge, in a TPM or secure element; Fuchsia's Fxfs
   design says the same [R8]. Until Nacre has measured boot and a TPM
   driver (`ARCHITECTURE.md` 12, item 4), `purge` is "unreadable through
   this system, and to anyone without both the passphrase and a flash
   laboratory".
3. **Unencrypted volumes have no `purge`.** Erasing from them means
   dropping every commit that holds the data.

**D10 (erase).** *Options:* (a) a key per volume only; erase by waiting
for retention or destroying the volume; (b) a random key per object, in a
table outside history, destroyed by `purge`; (c) rewrite history to cut
an object out, as git's filter tools do. *Choice:* (b). *Cost:* about 64
bytes of key table per object (*estimate*) and a table lookup on open;
the key table is the one place where history is deliberately not kept,
so it needs its own care. *Why not (c):* every kept commit's root and id
would change, and every pin and stored commit id with them. Decided
as chosen (owner, 12k.2), built in stage F2.

## 8. Integrity and self-healing

- **Every read is verified.** The hash of the stored bytes is compared
  with the parent's pointer before decryption and before anything is
  returned. This catches bit rot, a block written to the wrong place, a
  write the device dropped, and a stale block, since the parent names the
  new content [M1].
- **On a mismatch or a device error:** read the other copy if the segment
  has one; if it is good, return it, rewrite the bad copy, and count the
  event. If there is no good copy, the read fails with `CORRUPT`, naming
  the object, the range and the commits affected. The service never
  returns bytes that failed their hash, except through a salvage call
  that needs `ADMIN` and says what it is.
- **Metadata always has two copies**, so one bad sector cannot take a
  directory with it. On a one-device pool both are on that device, which
  does not survive the device's death and may not survive a drive that
  stores identical blocks once **(unverified that current drives do)**.
- **Scrub** walks every kept root and verifies every block once, slowly,
  in the background, resumable, and reports what it found and repaired.
  Without it, a bad block in an old version is found only when someone
  needs that version.
- **Memory is not covered.** A bit flipped in RAM before the hash is
  computed is stored faithfully. The target PC and the Pi have no ECC
  memory **(typical; not checked per machine)**. A later option: a client
  may send the hash of what it meant to write, and the service refuses a
  mismatch.

**D11 (redundancy).** *Options:* none; duplicated metadata; mirrors;
parity or erasure coding. *Choice:* duplicated metadata always, mirrored
segments by pool policy, nothing else. *Cost:* without a mirror, data
corruption is detected and not repaired. *Why no parity:* an update that
touches data and parity is not atomic without more machinery (the "write
hole"), and Btrfs still lists RAID 5/6 as unstable [R2]. *Would change
it:* a multi-disk machine becoming a target.

## 9. Encryption and keys

### 9.1 What protects what

```
 unlock key (never stored: from a passphrase by Argon2id, from a TPM,
     │       or a recovery key)                     ── held by KEY SERVICE
     ▼ unwraps
 volume key (random, 256 bits; several wrapped copies = several ways in)
     │ encrypts the volume's tree nodes; wraps object keys;
     │ authenticates the volume's head commit      ── in the FILE SERVICE
     ▼ unwraps                                        while unlocked
 object key (random, one per object; in the pool's key table)
     │
     ▼ encrypts that object's chunks and inline content
```

- **Secrecy:** XChaCha20, a 24-byte nonce stored in each pointer. Because
  no block is ever overwritten in place, each write has its own nonce and
  a stream cipher is safe; the tweakable modes used by overwrite-in-place
  systems (AES-XTS in Fxfs and fscrypt [R8, R34]) are not needed, and
  they give no integrity. ChaCha20 needs no AES instructions, which the
  Raspberry Pi 4's CPU lacks **(unverified, from memory)**.
- **Integrity:** the hash tree, over ciphertext, up to the volume's
  commit record, which carries a MAC under the volume key; the root
  record carries a MAC under the pool key. Unlocking a volume and
  checking one MAC authenticates everything below it. There is no
  per-block authentication tag, because the parent's hash already is one.
  Scrub, repair, mirroring and moving segments all work on locked
  volumes, since they need only hashes.
- **The nonce** is 8 random bytes drawn when the pool is opened for
  writing, the pool's write epoch (a counter made durable before any
  other write of that opening), and a counter. Uniqueness therefore does
  not rest on any one of: the generator, the epoch write, or the pool not
  having been copied. bcachefs's note describes the crash case this
  guards against [R3].
- **Entropy:** keys and the per-open random come from
  `user::entropy::fill`, which never accepts weak output. If the
  generator answers `NOT_READY`, encrypted volumes open **read-only** and
  nothing is created in them (`docs/entropy-and-time.md` 6; decision
  12f.1). Whether a saved seed may be credited is the owner's policy for
  the root task, not this service's.
- **Keys in memory** are wiped with writes the compiler cannot remove
  when a volume is locked or the service ends (the practice of 12g.3).

**D12 (cipher and integrity).** *Options:* AES-XTS, no integrity
(fscrypt, Fxfs data, APFS **(unverified)**); an AEAD per block (ZFS's
AES-GCM [R1], bcachefs's ChaCha20/Poly1305 [R3]); a stream cipher under a
Merkle tree with an authenticated root. *Choice:* the last. *Cost:* the
construction is this note's own assembly of standard parts, and
**it must be reviewed by a cryptographer before any key that matters is
used with it**; the nonce rule in particular. *Would change it:* that
review preferring a nonce-misuse-resistant AEAD.

### 9.2 Keys and capabilities

- A **key capability** is an endpoint of the key service that will unwrap
  one volume key. The file service is given it when the volume is
  unlocked; it never sees a passphrase or a TPM. Locking a volume revokes
  every grant on it, unmaps every mapping of it, and wipes its keys.
- Holding a handle to an unlocked volume is the authority to read it.
  There is no second check and no "the key is loaded, so every program
  can read" state, which fscrypt's documentation lists as a limit of
  key-based access [R34].
- Per-subtree keys are volumes: a volume can be linked into a directory
  of another (section 11.4), and each has its own key and lock state.
- **Volumes are encrypted unless made otherwise.** A system volume whose
  content is public may be made clear; it is still verified by hash.

### 9.3 What an attacker holding the disk learns

| | This design | ZFS | fscrypt | bcachefs | Fxfs |
|---|---|---|---|---|---|
| File contents | no | no | no | no | no |
| Names, directory shape, attributes | no | no (but dataset and snapshot names: yes) [R33] | names no; "file sizes, permissions, timestamps, and xattrs" yes [R34] | no | no |
| File sizes | Only the sizes of stored chunks, not which file | yes, and holes [R33] | yes | no **(unverified)** | no; the set of allocated extents yes [R8] |
| Number of objects, volumes, commits | yes | partly | yes | superblock and node headers are clear [R3] | object count and volume names yes [R8] |
| Which blocks changed between two looks at the disk | yes | yes | yes | yes | yes |
| That two blocks hold the same data | no (no dedup) | yes if dedup is on [R33] | no | no | no |
| Tampering is detected | yes, at unlock and on read | data yes (AEAD) | **no**: "authenticated encryption modes are not currently supported" [R34] | yes [R3] | not specified [R8] |
| Replacing the whole disk with an older copy of itself | **not detected** | not detected | not detected | not addressed [R3] | not addressed |

The last row needs a counter the attacker cannot rewind (a TPM). It is out
of scope until measured boot exists. Compression, when added, will leak
how well data compresses; it will be off for encrypted volumes unless
asked for.

## 10. Transactions and the crash model

### 10.1 The interface

```
 t = begin (volume)             a private view starting at the head
 … create, write, rename, remove, set attributes, on any objects …
 commit (t, ATOMIC | DURABLE)   → the commit it landed in, or CONFLICT
 abort (t)
```

- Inside a transaction a program sees its own changes; nobody else does
  until commit.
- Commit is all or nothing, across any number of objects in one volume.
- A single operation outside a transaction is a transaction of one.
- Replacing a file safely is: write the new content, link it under the
  name, commit. There is no temporary file, no rename trick and no sync
  of a parent directory.

### 10.2 What a program may assume after a crash

These five statements are the whole contract for everything done by
request. A sixth, weaker, covers stores made through a shared writable
mapping (12.4.7).

1. **Prefix.** The pool is the state after the first *n* committed
   transactions, in commit order, for some *n*. If a transaction is
   present, every one committed before it, in any volume of the pool, is
   present.
2. **Atomic.** No transaction is ever half present.
3. **Durable means durable.** A commit acknowledged `DURABLE` is among
   the *n*. A commit acknowledged `ATOMIC` may be lost if the crash comes
   within the checkpoint interval (5 seconds by default), and only as
   part of losing everything after it.
4. **No wrong data.** A read returns what was written or an error
   (section 8), never other bytes, and never zeros in place of data.
5. **Failure is loud.** Section 10.4.

6. **Mapped writes are outside transactions.** Each chunk of a file
   written through a shared mapping holds, whole, what was in memory
   when a surviving checkpoint or an `MSYNC` read it. No order between a
   mapped store and anything else is kept, except by `MSYNC`, which
   commits the chunks it names as one transaction (12.4.7).

Statement 1 is what POSIX file systems do not give and applications have
been shown to need [R19]: no appearing-empty file, no rename without its
data, no later write surviving an earlier one.

### 10.3 Concurrent transactions

**D13 (isolation).** *Options:* one writer at a time; locks held across
the transaction; optimistic, checked at commit. *Choice:* optimistic. A
transaction reads from the head as it was at `begin`. At commit, each
item it wrote (an object record, a directory entry, a chunk, an
attribute) must be unchanged since then, or the commit fails with
`CONFLICT` and the program retries. Operations that commute do not
conflict: appends to a file, extending it, adding different names to a
directory. A flag asks for the items *read* to be checked too
(serialisable). *Cost:* a program must be written to retry; a long
transaction against a busy object may starve. *Why not locks:* a client
that stops while holding a lock would hold up the others, and the service
would need a timeout policy for every lock. *Would change it:* a workload
of long transactions on one hot object.

As built in F1 (`docs/filesystem-format.md` 12.8) this is narrower: every
write to a file changes its record, so **two transactions that write the
same file conflict**, appends and different chunks included, and what a
transaction read is always checked. Adding different names to one
directory does commute.

Bulk data does not wait for commit. Chunks of a large write go to disk as
they arrive, to space that belongs to no root yet; only the pointers wait.
A transaction's size is bounded by its metadata, and an aborted or
crashed one leaves nothing reachable.

### 10.4 When the device fails a write

A failed write is retried elsewhere (another range; on a mirror, the
other device). If a checkpoint cannot be made durable:

- the commits waiting on it get an error, not success;
- the volume, or the pool, becomes **failed**: every handle answers
  `FAILED` until it is reopened, and reopening is crash recovery to the
  last durable root;
- nothing in memory is quietly marked clean and carried on with, which is
  what the studied Linux file systems do [R21].

So a program sees a device failure exactly as it sees a crash, and needs
one recovery path.

## 11. Naming and access control

*For stage F3 this section is replaced by `docs/filesystem-service.md`
(sections 3 to 5): grants are rights on the root folder carried in a badge,
passing a grant to another program is left out, and the owner's decisions
12s and 12t say what a handle shows of the past and what a removed file
answers. What follows is the design those stages grow into.*

### 11.1 Handles and grants

- A client talks to the file service through a **session**: rings and
  buffer pools it pays for (`docs/ipc.md` 4.9). Inside a session, open
  objects are small numbers (**handles**), valid only there.
- Every handle has a **grant** in the service: the object or subtree, the
  rights, the limits, and the grant it was derived from. Grants form a
  tree.
- A program gets its first handles from whoever started it: a table of
  named directory handles, built by the parent from the manifest. That
  table is the program's whole view of storage.

Rights:

| Right | Allows |
|---|---|
| `READ` | Read content and attributes |
| `WRITE` | Change content, truncate, set attributes |
| `APPEND` | Add to the end of a file only. Without `WRITE`: no overwrite, no truncate |
| `LOOKUP` | Open a name below a directory, if you know it |
| `LIST` | Enumerate a directory |
| `CREATE`, `REMOVE` | Add and remove entries |
| `HISTORY` | Open older commits, list versions, diff |
| `MAP` | Map file content into memory (section 12.4): read-only, or private. A shared writable mapping needs `WRITE` as well. `EXECUTE` to map a fixed version executable |
| `GRANT` | Derive a weaker handle and pass it to another program |
| `ADMIN` | Retention, pins, quota, `purge`, lock, salvage reads |

Limits on a grant: a deadline; a fixed commit (a handle to a directory
*as of commit C* is immutable and can be shared freely); a cap on bytes
written.

### 11.2 Sharing, attenuation, revocation

- **Attenuate:** `derive (handle, fewer rights, limits)` gives a new
  handle whose grant is a child of the first. Rights only shrink.
- **Share:** `export (handle)` gives a kernel capability: an endpoint of
  the file service badged for that grant. It travels by IPC like any
  capability. The receiver calls it to attach the grant to its own
  session and gets a handle. Needs `GRANT`.
- **Revoke:** `revoke (handle)` kills every grant derived from it, in
  every session: their handles answer `GONE`, their mappings are unmapped
  (the kernel shoots down the translations), their open transactions
  abort. The kernel's own `REVOKE` on the exported capability stops
  further attaching. Revocation is the service's grant tree first; the
  kernel's derivation tree only mirrors it for capabilities still in
  transit.
- **Time-bounded:** the deadline is on the monotonic clock and ends with
  the boot. Grants are not stored on disk, so nothing outlives a restart
  except what the manifest hands out again. A wall-clock expiry is not
  offered: the wall clock can be absent or stepped, and a security bound
  must not depend on it.
- **Append-only that means it:** a log writer holding `APPEND` alone
  cannot change what it wrote. With history kept and no `ADMIN`, it
  cannot make earlier records unreachable either.

The same holds against a program gone bad with full `WRITE` (ransomware,
or `remove` on the wrong directory): without `ADMIN` it cannot touch
history, and the owner opens the directory as of an earlier commit.

### 11.3 Paths without ambient authority

- `open (directory handle, "a/b/c")` walks **downward** from the handle,
  in the service, in one request. There is no `..`, no leading `/`, no
  symbolic link to follow, so a path can never leave the subtree its
  handle names. This is the WASI rule [R15] with the escape cases
  removed instead of checked.
- A program's "file system" is the table of handles it was given, with
  names: `data`, `config`, `tmp`. The `user` library resolves
  `data/x/y` to a handle and a relative path. Two programs can have
  different tables; nothing is global. This is Plan 9's per-process
  namespace [M10] and Fuchsia's component namespace [M9] without a kernel
  role.
- A "current directory" is a handle the library keeps. A parent
  directory is a handle the program was given or kept; the service will
  not produce one from a child.

### 11.4 Links

- A file may have several names in one volume (a link count in its
  record). A directory has one parent, so the tree stays a tree.
- A directory entry may name another **volume**: this is how a volume
  with its own key, quota and policy appears inside a tree. Crossing it
  needs the target to be unlocked.
- **No symbolic links in the core.** A symbolic link is a path string
  that takes its meaning from whoever follows it, which is ambient
  authority in small. A compatibility layer may store one as a file with
  an attribute and resolve it inside its own handles (section 16).

**D14 (naming).** *Options:* path strings checked against a policy;
handles with relative paths; handles only, one component at a time.
*Choice:* handles with downward relative paths. *Cost:* software that
expects absolute paths, `..` and symbolic links needs the layer of
section 16. *Would change it:* nothing; this is `ARCHITECTURE.md` goal 1.

## 12. The interface

*For stage F3, 12.1 to 12.3 are replaced by `docs/filesystem-service.md`:
every request is a call, there are no rings or doorbells, the service pays
for each session's buffer, and there is no `MAP`, `DIFF` or `WATCH`.*

### 12.1 Shape

- **Control** (open a session, export, attach, lock) is `CALL` on an
  endpoint.
- **Everything else** is requests on the session's submission ring and
  answers on its completion ring, each a 64-byte descriptor with a tag
  the client chose (`docs/ipc.md` 4.8). It is asynchronous and batched by
  construction: a client queues any number of requests, rings the
  doorbell once if the service sleeps, and collects completions in any
  order. Under load neither side makes a system call.
- **Data** travels in the session's buffer pools. A read is decrypted
  from the service's private buffer into the client's pool: one pass. A
  write is read from the client's pool exactly once, encrypting into a
  private buffer, and the hash is taken over that private copy; so a
  client that changes its buffer during the write changes only what it
  wrote, never what the hash covers.
- Client memory is never mapped for the device. Device DMA reaches only
  the pool shared by the file service and the block service.
- The `user` library offers: blocking calls (`read`, `write`, `open`,
  `list`) for simple programs; a transaction builder; and the raw ring
  for runtimes. As with the kernel, **the library is the stable
  interface, not the descriptor layout** (12a.2).

### 12.2 Requests (first set)

`OPEN`, `OPEN_AT`, `CREATE`, `LINK`, `REMOVE`, `RENAME`, `LIST`, `STAT`,
`READ`, `WRITE`, `APPEND`, `TRUNCATE`, `PUNCH`, `GET_ATTR`, `SET_ATTR`,
`BEGIN`, `COMMIT`, `ABORT`, `DERIVE`, `REVOKE`, `CLOSE`, `VERSIONS`,
`DIFF`, `WATCH`, `PIN`, `SYNC` (wait until a given commit is durable).
`ADMIN` requests: policy, quota, `PURGE`, `SCRUB`, `USAGE`. Mapping adds
`MAP`, `UNMAP`, `MSYNC`, `WRITE_BACK`, `ADVISE` and `MAP_STAT` (12.4.10);
of these F3 has `MAP` of a fixed version, eager, and `UNMAP`.

### 12.3 Limits a client can cost the service

A session's memory is the client's. What the service keeps per session
(the handle table, open transactions, pending completions) is charged to
the budget the client moved at open, and bounded by sizes agreed then; a
request beyond them answers `FULL`. A client dying removes its session's
memory under the service. The ring library's guarded copies are to handle
that (`docs/ipc.md` 4.15), and **they are built in part**: ABI 3.6 has
unmap notices and `RECOVER`, and the `user` library has guarded copy
routines (`user::guarded`), and the `ring` crate's own accesses to its
region go through them (`docs/ipc.md` decision 52). A fault in one is
`ProtocolError::Lost`. The file service still does not use the ring
(corrected 2026-12-16; `docs/review-filesystem-f3.md`, finding F-1, and
`docs/filesystem-service.md`).

### 12.4 Memory-mapped files: the full semantics, and what they cost

**Decided (owner, 2026-12-16, `docs/review-2026-12-15.md` 12k.4): full
`mmap` semantics.** Shared writable mappings of files, coherent with
`READ` and `WRITE` and with every other mapping of the same file, and
private copy-on-write mappings. The first revision of this note
recommended against it (read-only maps of a fixed version, and private
copies written back by a transaction). This section designs the owner's
choice. Its risks are in 12.4.12, and 12.4.14 says what is recommended if
the choice is looked at again.

Nothing in this section is needed before stage F3, and stages F1 and F2
do not change (12.4.13). The kernel work is specified here as
*requirements*; its design belongs in a kernel note of its own
(`docs/pager.md`, accepted 2026-12-18). The first stage (M1) is built as ABI 4.0; M2 and M3 are not.
As built, the pager is not in the file service: the test client runs its
own, filling a page it got from the service's session buffer
(`docs/filesystem-service.md`, "Demand mapping over the session buffer").
The one cache and the service-side pager of 12.4.2 remain the design.

#### 12.4.1 What a mapped file is elsewhere

| System | How | What it shows |
|---|---|---|
| **Linux, FreeBSD** | The page cache is in the kernel and is the file: a fault brings a page in, hardware or write faults mark it dirty, a kernel thread writes dirty pages back in no defined order and evicts under pressure. A shared mapping's changes "are carried through to the underlying file", and only `msync` gives control over when [R39]. Access past the end of the file raises `SIGBUS` [R39]. FreeBSD does the same with a VM object per vnode [M18] | The semantics asked for. Coherence is free because there is one cache and the kernel owns it. Nothing about it is transactional |
| **Mach, XNU, Hurd** | *External pagers*: a memory object is backed by a user task; the kernel asks it for data (`memory_object_data_request`) and the task supplies it (`memory_object_data_supply`). The known hazard: threads "may become blocked for data supplied by another user task, which does not respond promptly" [R42, search summaries only] | The kernel keeps the cache and asks a server for the content. The kernel then depends on the server to free memory, and needs a trusted default pager to fall back on |
| **Zircon (Fuchsia), Fxfs** | A *pager* object makes VMOs whose pages a user process supplies. Requests arrive as port packets: `ZX_PAGER_VMO_READ` "when an application accesses a non-resident page", answered by `zx_pager_supply_pages()`; with `ZX_VMO_TRAP_DIRTY`, `ZX_PAGER_VMO_DIRTY` when it "writes to a resident clean page" [R36]. Dirty tracking for mappings is by write faults: "writable mappings start off with the write permission removed". The trap exists for copy-on-write file systems, where "every modification requires new space to be allocated on disk". Write-back is `WRITEBACK_BEGIN` and `WRITEBACK_END` around the file system's own I/O; "dirty pages cannot be evicted and will contribute to memory pressure" [R37]. A failed request gives the faulting thread "a fatal page fault exception"; if the pager is destroyed, accesses that need it fail [R36]. Before this existed, mutable file systems cached files in anonymous memory "held in memory in their entirety" [R37] | The nearest relative: a user-space, copy-on-write, Rust file system as pager. The kernel still owns the pages, their states (dirty, clean, awaiting clean) and eviction. The pages read gave no timeout for a pager that does not answer |
| **L4, seL4, Genode** | The kernel has no page cache at all. A fault is a message to a user-level pager, which maps a page it holds and resumes the thread [M19]. In Genode a *managed dataspace* is a region whose content a server fills on demand: core blocks the faulting thread and notifies the server, which resolves the fault "by attaching a dataspace with real backing store at the fault address" [R38] | The shape taken here. The cache is the server's memory; the kernel moves no data and chooses no victim |
| **Btrfs, ZFS, APFS** | Copy-on-write stores under a mutable page cache. The cache page is changed in place; write-back allocates new blocks and repoints. A checksummed store needs the page not to change while it is hashed and written: Btrfs's direct I/O produced checksum mismatches when a program changed its buffer mid-write, and since Linux 6.14 falls back to buffered I/O for checksummed files [R40, search summaries only]. ZFS has long kept mapped files in both its own cache and the page cache [M20] | The page cache holds the mutable head; the store stays immutable. The snapshot of a page for write-back must be taken once and hashed as taken |
| **Redox** | Not researched | |

What research says it costs, from a paper read for this revision [R35]:

- **Transactional safety.** "The OS can flush a dirty page to secondary
  storage at any time, irrespective of whether the writing transaction
  has committed." Databases built on `mmap` add a write-ahead log, a
  private copy, or shadow pages to get it back.
- **I/O stalls.** "Accessing *any* page could result in an unexpected
  I/O stall because the DBMS cannot know whether the page is in memory."
- **Errors.** "Any code that interacts with mmap-backed memory can now
  produce a `SIGBUS`", and a page-level checksum cannot be checked once
  on read, since the page may have been evicted and reloaded.
- **Speed.** Three bottlenecks: "page table contention", "single-threaded
  page eviction" and "TLB shootdowns". On a 100 GB cache over fast flash,
  random reads fell to about half of direct I/O once eviction began, and
  a sequential scan over ten drives was about 20 times slower.
- Its advice: do not use `mmap` if you need transactional updates,
  cannot block on a fault, care about error handling, or need throughput
  on fast devices; maybe, if the working set fits in memory and the
  workload is read-only.

A second line of work made `msync` atomic across failures, so that a
mapped file is always the state of its last successful `msync`, and
measured it against a database's own transactions [R41, abstract only].
A copy-on-write store can give that nearly for nothing (12.4.7), and it
answers the first cost above.

Every one of the four costs is larger on a microkernel: a fault is
several messages instead of one trap, and each change to a page table
is a call. They are counted in 12.4.5 and 12.4.12.

#### 12.4.2 The shape: one cache, and the file service is the only pager

**D15 (mapping), revised.** *Options:* (a) no mapping; (b) read-only maps
of a fixed version, plus private copies with explicit write-back (the
first revision's choice and still this note's recommendation, 12.4.14);
(c) the kernel keeps a page cache and asks the file service for content,
as Mach and Zircon do; (d) the file service's cache *is* the mapped
memory, and the kernel only lets the service put its own pages into a
client's address range and take them out, as L4 and Genode do. *Choice:*
(d), by the owner's decision for full semantics and this note's choice of
how. *Why not (c):* a kernel page cache needs kernel-owned pages that
nobody's budget pays for, kernel dirty and eviction state, a policy for
memory pressure, and a kernel that waits on a user server to get memory
back. All four are against `ARCHITECTURE.md` 7 and its non-goal "swap,
overcommit, and demand paging by the kernel". With (d) that non-goal
holds as written: the kernel never reads a device, never allocates or
frees a page because of a fault, never tracks which pages are dirty and
never chooses a victim. What changes in `ARCHITECTURE.md` 7 is one
sentence, "mapping is eager", which gains an exception. *Cost:* the
kernel work of 12.4.4; the per-fault cost of 12.4.5; the cache's shape
is fixed by this choice from F3 on. *Would change it:* measurement
showing that the service cannot serve faults fast enough for the
self-hosting goal, which would argue for less mapping, not for (c).

The simplifications that make it tractable, each a limit on what "full"
means:

1. **One pager per file: the file service of its pool.** A shared
   writable mapping is of the head of one file, in one volume, through
   that pool's service. Every mapping, `READ` and `WRITE` of that file
   goes through the same cache pages, so **coherence is the service's
   own cache coherence** and needs no protocol between parties. There is
   nothing to keep coherent across pools, across a branch and its
   origin, or between a head and a fixed version: those are different
   objects.
2. **The mapped pages are the service's memory.** A client gets entries
   in its page tables, not a capability to the cache. It cannot pass the
   pages on, map them for a device, or keep them when the service takes
   them back.
3. **The kernel has no memory pressure.** The cache is a memory object
   of fixed size, paid for in full by the service's budget when it
   starts (D16). "Eviction" is the service reusing one of its own pages
   after unmapping it. The kernel never asks for memory back, so it
   never waits for a pager.
4. **Page-in, eviction and write-back are by chunk.** A chunk (D5) is
   read, verified and decrypted as a unit, so it is cached whole or not
   at all. A chunk is at most 256 pages, which fits one hold of the
   kernel's 512-page bound.
5. **A mapping never extends a file.** Size changes by `TRUNCATE` or
   `WRITE`, as in POSIX.
6. **Fixed-version maps stay as they were**, and stay the fast path for
   loading programs: `MAP` of a handle at a commit, with `EAGER`, gives
   a read-only memory object mapped at once, with no fault ever. It
   needs no kernel change and is all that F3 offers.
7. **File services are the only pagers at first.** The kernel mechanism
   is general; nothing else is to use it until it has been measured.

#### 12.4.3 Kinds of mapping

`MAP (handle, range, kind, flags)` on the session ring; the answer names
the address range inside the session's region (12.4.4) that now stands
for that range of the file.

| Kind | Content | Writes | Needs |
|---|---|---|---|
| `VERSION` | The file as of the handle's commit. Never changes | Never. The region's ceiling is read-only (or read and execute), so the kernel refuses a writable entry whatever the service does | `MAP`; `EXECUTE` to run it. `EAGER`: F3, no kernel change. On demand: FM1 |
| `PRIVATE` | The head when each chunk is first touched; from then on that chunk is the mapper's own. As in POSIX, whether a later change to the file shows in a chunk not yet touched is unspecified [R39] | Go to private pages the client pays for. Never reach the file. `WRITE_BACK (map, range)` sends changed ranges as a transaction, which is the first revision's "`msync` made explicit and atomic" | `MAP`. FM1 |
| `SHARED` | The head, always: what any mapper or any `WRITE` last stored | Go to the shared cache page and from there to the file (12.4.6). Read-only if the handle lacks `WRITE` | `MAP`, and `WRITE` to write. FM2 |

Flags: `EAGER` (map everything now; refuse if it does not fit),
`LOCK` (keep resident; counted against the session's reservation,
12.4.11), `HOLD` (write back only at `MSYNC`; 12.4.7, FM3), `EXECUTE`.

A `SHARED` map of a handle at a fixed commit is a `VERSION` map. A
handle limited to `APPEND` cannot be mapped writable.

#### 12.4.4 What the kernel must provide

**D19 (the kernel's part).** *Options:* (a) nothing new: the service
holds each client's domain capability and uses `MAP_INTO` from a fault
handler, which `docs/faults.md` 3 already allows; (b) a pager object
and paged memory objects in the kernel (Zircon's shape); (c) a
**region**: a range of one domain's addresses that a capability lets
its holder fill from memory the holder owns, with faults in the range
sent to that holder. *Choice:* (c). *Why not (a):* a domain capability
lets the service map anywhere in its client and end it; the thread's
fault endpoint belongs to whoever made the thread; and `MAP_INTO` maps a
whole object with a record each, which at one page a fault is a record
a page. *Why not (b):* 12.4.2. *Cost:* five calls, one object kind, a
branch in the fault path, a timer use; about 1,400 to 1,700 lines of
kernel and `core` with 1,900 to 2,300 of tests (*estimates*, 12.4.13).
*Would change it:* the pager note finding that a region cannot be torn
down within the bounds of `docs/realtime.md` section 7.

Requirements, with provisional names. The pager note may change every
name and argument; it may not weaken a bound.

| Piece | What it does | Paid by | Bound of one hold |
|---|---|---|---|
| **Region object.** `REGION_CREATE (domain, address, pages, ceiling, deadline)` | Reserves a range of the domain's addresses. Nothing is mapped. `ceiling` is the most any entry in it may allow: read; read and write; read and execute. `deadline` is the longest a thread of the domain waits on a fault in it. Made by the client (or its parent), never by the pager | The domain's budget: one mapping record (`docs/limits.md` 4.2). Page tables are counted against the domain as they are now (4.3) | Constant. The range is aligned so that "empty" is read from table entries, at most 2,048 |
| `REGION_ATTACH (region, source, memory, endpoint, badge)` | The holder of a region capability with the `PAGE` right names up to **two** memory objects it holds (source 0 and 1) and the endpoint its faults go to. The region's record is linked on each object's ring of mappings, so the object's end finds it without a search. A domain has at most 128 attached regions, and all domains together 1,024: `FULL` beyond either (owner, 2026-12-19; `docs/pager.md` section 2) | Nothing new | Constant |
| `REGION_MAP (region, page, source, object page, count, access)` | Writes entries for `count` pages of a source object at a place in the region. `access` within the ceiling. May replace an entry or raise its access. This is `MAP_INTO`'s page loop with a region in place of a domain capability and no record per call | At most 3 page-table frames, from the region's domain; `NO_MEMORY` if it cannot pay | At most 512 pages; stepped beyond, the caller preemptible between holds. A shootdown only when an entry was replaced |
| `REGION_UNMAP (region, page, count)` | Clears entries | | At most 512 present pages or 2,048 entries read, one shootdown |
| `REGION_PROTECT (region, page, count)` | Removes write from entries, leaving them readable | | As `REGION_UNMAP` |
| **Fault routing** | A memory fault at an address inside a region of the thread's domain goes to the region's endpoint, not the thread's fault endpoint. The message is the fault message of `docs/faults.md` 8 with a new kind, the region's badge, the page's offset in the region and the access. No instruction pointer and no register is sent | The thread itself is the queue entry, as now. No allocation | The existing fault hold. Finding the region: at most three frames of the domain's index of regions read, whatever their number, which only the budget bounds (64 a domain in one frame until 2026-12-19; owner decision) |
| **The answer** | `REPLY` label 1 resumes and retries the access, as now. A new label **fails** the fault with a cause word: the kernel then raises an ordinary memory fault for the thread, carrying the cause, to the thread's own fault endpoint; a `RECOVER` range (`docs/ipc.md` 4.15; built, ABI 3.6) applies, to the failed fault and not before the pager was asked (owner, 12u.3; `docs/ipc.md` decision 51) | | The existing reply hold |
| **The deadline** | When a thread stops on a region fault the kernel arms the thread's one timer entry for the region's deadline. If it falls due first, the kernel unbinds the reply object and fails the fault itself, cause `PAGER_TIMEOUT`. The pager's late reply answers `GONE` | The thread's existing timer entry | "Deadlines falling due" is unchanged: one entry a thread |
| **Teardown** | The region's capability going (client `DELETE`, `REVOKE`, the domain's end): its range is unmapped in the steps that unmap a mapping now, and the pager's capability is dead. A source object going (the pager's budget destroyed): every region on its ring is unmapped in the same steps by the `DESTROY`, and detached. The endpoint going: the region has no pager. In the last two cases a later fault fails with cause `PAGER_GONE` | | 512 pages or 2,048 entries a hold, as `docs/realtime.md` section 7 has for a mapping |
| **The kernel never waits for a pager** | A call that makes the kernel touch program memory (queue completions, the buffer-filling entropy call and the write-to-user primitive of 12f.3) at a region address with no entry answers as it does for any unmapped address. It is not turned into a fault message | | None added |
| Later, by measurement (M3): `REGION_AGE` | Reads and clears the hardware accessed and dirty bits of a range, so the service can choose victims and skip write faults | | 512 pages |

What the kernel does **not** get: a page cache, a page state, a list of
dirty pages, a victim policy, a per-page record, a per-page reference
count (an object's frames are freed only when the object ends, and its
regions are unmapped first, which is the rule mappings have now), a
worker thread, or any knowledge of files.

**How it meets the other notes.**

- `docs/queue.md`. `REGION_MAP`, `REGION_UNMAP` and `REGION_PROTECT`
  are operations of the same kind as `MAP` (row 2 of its 6.2: in line if
  one hold finishes it, steps left otherwise). Batched in one `ENTER`, a
  write-back pass that protects the pages of many chunks is one trap.
  They are not in the queue note; the pager note adds them, and they
  need stage Q1 only. Fault messages do not arrive through the queue:
  by its 6.2, `RECEIVE` is never a queued operation.
- `docs/ipc.md`. Faults arrive on an endpoint; doorbells arrive on a
  notification. A service with one thread must wait for both in one
  place, which is `BIND` (4.4; stage QB of the queue note, not built,
  its lock protocol still to be settled, 12j.6). Without `BIND` the
  service needs a second thread only to receive faults. Each fault in
  flight holds one of the service's reply objects, so the service
  makes a fixed number (64, *to be measured*) and further faulting
  threads wait on the endpoint, inside their deadline. A fault message
  carries the faulting thread's scheduling context exactly as a `CALL`
  does once donation is built (`docs/realtime.md` 9).
- `docs/limits.md`. No page is paid for by more than one budget and none
  by nobody: 12.4.11.
- `docs/realtime.md` section 7. No hold is added that is longer than
  the rows there. What is added is how *often* those holds happen:
  12.4.12.
- `docs/speculation.md`. A page mapped into two trust groups is data
  both were given. The fault itself is a sharper timing channel than a
  timed `READ` (section 18).

**What stays in user space,** which is nearly everything: the cache and
its index; which chunk a fault needs and what to read ahead; the list,
per mapped file, of the maps that cover each range (the reverse map,
per file as Linux's is, not per page); clean, dirty and being-written
states; the choice of victim; write-back; space reservation;
reservations of cache memory; every error.

#### 12.4.5 A fault, step by step

At session open the client's library reserves address space and makes
up to three regions (ceilings: read; read and write; read and execute),
of a size it chooses (64 GiB each costs nothing until used), and sends
`PAGE` capabilities for them. The service attaches its cache object as
source 0 and, for private pages, a memory object allocated from the
budget the client moved at open as source 1. One region record per
ceiling per session: maps are ranges the library hands out inside them.

1. A thread touches a page with no entry. The kernel stops it, arms its
   deadline and queues the fault on the service's endpoint.
2. The service finds the map by badge and offset, then the chunk. If
   the chunk is cached: step 4.
3. Otherwise it takes free cache pages (evicting if it must, 12.4.6),
   reads the chunk through the block service, verifies its hash,
   decrypts into the cache pages. Other sessions are served meanwhile.
   Bytes of the last page past the end of the file are zero [R39].
4. `REGION_MAP` for the whole chunk, read-only, and for chunks read
   ahead; then `REPLY`. A hole maps one shared page of zeros.
5. The thread retries the access.

A **write** to a page mapped read-only in a `SHARED` map faults the
same way: step 2 becomes "reserve space, mark the chunk dirty"
(12.4.6), step 4 raises the chunk's entries to writable. In a `PRIVATE`
map the service copies the chunk into pages of source 1 and maps those
writable in its place.

Cost of a fault on a cached chunk (*estimate, by counting; nothing
measured*): three kernel entries (the fault, `REGION_MAP`, a
`REPLY_RECEIVE`) and two changes of address space, against one trap on
Linux. As built, the fault, its reply (`docs/ipc.md` 4.13) and the map
each take the world lock exclusively: **three exclusive holds a fault.**
At the kernel's targets that is of the order of 2 to 5 µs a fault where
Linux takes well under 1 µs **(both unverified)**. Mapping a whole chunk
and reading ahead divide it by the pages gained: at the default chunk
of 128 KiB, one fault brings 32 pages.

#### 12.4.6 Writes, and a mutable cache over an immutable store

**D20 (dirty tracking, and the snapshot).** *Options for knowing what
was written:* (a) write faults: a clean chunk is mapped read-only, the
first write faults, the service marks it dirty and makes it writable;
(b) hardware dirty bits read by a kernel call; (c) the client says
(`msync` with ranges, nothing else written back). *Choice:* (a), with
(b) as a later saving. *Why:* (a) needs no kernel state and it is the
moment a copy-on-write store must act anyway: every dirty chunk needs
new space, and the place to refuse for lack of it is the first write,
not a write-back minutes later. This is Zircon's `TRAP_DIRTY`, made for
the same reason [R37]. *Cost:* one fault per chunk per checkpoint
interval for a page written continuously. *Would change it:* that cost
measured as too high for a real program; then `REGION_AGE` and a dirty
allowance per map.

A cached chunk is in one of these states:

| State | Is | Mapped |
|---|---|---|
| **Clean** | The verified, decrypted image of one stored chunk, named by that chunk's pointer, not by (file, offset). The head, every commit and every branch that point at the chunk share it | Read-only, in `VERSION`, `SHARED` and untouched `PRIVATE` maps alike |
| **Dirty** | The head's content for (file, offset), newer than the store | Writable in `SHARED` maps with `WRITE`; read-only in the others |
| **Being written** | Dirty, and the write-back pass is reading it | Read-only everywhere, for the time the pass takes to read it |

**The first write to a clean chunk** (the write fault, or a `WRITE`
request to a mapped file):

1. Reserve space for it against the volume's quota: the chunk and the
   worst-case tree path. If there is none the fault fails with
   `NO_SPACE`; a `WRITE` request answers `NO_SPACE`.
2. If anything else needs the clean image (a `VERSION` map, a pin, a
   `PRIVATE` map that has not copied it), **the head moves, not the
   version**: copy the chunk to fresh cache pages, make the copy the
   dirty head, `REGION_UNMAP` the old pages from every `SHARED` map of
   this range (they fault and get the copy), leave the others alone. If
   nothing else needs it, it changes state in place.
3. Map it writable for the faulting map. Other `SHARED` maps take their
   own write fault when they write.

This is the whole of "the page cache holds mutable pages while the
store is immutable": the store's chunk is never touched; the cache
holds the next version of it until a checkpoint gives it an address.
And it is why **a mapping as of commit C stays what it was**: the page
it maps is clean by definition, a clean page is never writable anywhere
and never written by the service, and the step above takes the head
away from it before the first byte changes. The model test of section
22 checks exactly this property.

**Write-back,** at each checkpoint, for each dirty chunk not on `HOLD`:

1. `REGION_PROTECT` its pages in every map that has them writable.
   From here a write faults, and the fault is held.
2. Encrypt from the cache pages into a private I/O buffer, in one pass,
   reading each byte once; hash the ciphertext (section 12.1's rule for
   any write: the hash covers the private copy, so nothing a client
   does to the shared page can make the stored chunk fail its own
   hash, which is the fault Btrfs had [R40]). Bytes of the last page
   past the end of the file are written as zeros [R39].
3. Release the held faults: the chunk is dirty again if any arrived,
   and that is the next checkpoint's work. Writers were stopped for the
   length of one encryption pass over one chunk, at most about 2 ms for
   1 MiB at the target of section 21 (*estimate*), **not** for the
   device write. Linux holds a page stable for the whole write on
   devices that need it [M18]; here the private copy makes that
   unnecessary.
4. The chunk's new pointer goes into the checkpoint's tree with the
   rest. When the checkpoint is durable, a chunk not written since is
   clean under its new name.

If the checkpoint cannot be made durable, section 10.4 applies
unchanged: the volume fails, every map of it is unmapped, and a later
fault fails with `FAILED`. Nothing is marked clean and carried on with.

**Eviction.** A clean chunk with no `LOCK` is evicted by
`REGION_UNMAP` from every map and reuse of its pages. A dirty chunk
cannot be evicted until a checkpoint has written it, so dirty chunks
are limited: a share of the cache (a quarter, *to be measured*), and
past it a write fault is held until write-back frees room, inside the
fault's deadline. Without `REGION_AGE` the service cannot see which
mapped pages are in use; it samples by unmapping clean chunks and
counting the faults that come back, as systems without reference bits
did [M18].

**Chunk size.** One changed byte rewrites its chunk: 32 times the page
at the default 128 KiB, 256 times at 1 MiB. A file meant to be written
through a mapping wants a chunk of 4 to 16 KiB (D5 already says "small
for a database file"); the service does not change a file's chunk size
behind it. `STAT` reports it and the POSIX layer chooses 4 KiB for
files it creates for `mmap`-heavy programs if told to.

**Hostile memory.** A `SHARED` map hands a client write access to
pages of the service's cache. The rule of `docs/ipc.md` 4.8 becomes:
the service never *interprets* a data-cache page. It copies out of it
(a `READ`), encrypts out of it once (write-back), and nothing else. No
tree node, no inline record and no length ever lives in a page a
client can map; an inline small file (5.3) is copied into a data page
when it is first mapped and stored inline again from the private copy.
The pages are the service's own memory, so, unlike a ring buffer of a
client that dies, they cannot vanish under it.

#### 12.4.7 What survives a crash: mapped writes and `MSYNC`

A store to mapped memory is not a request. It has no transaction, no
position in commit order, and the service learns only that a chunk was
written at some time since it was last protected. So the contract of
10.2 gains a sixth statement, weaker than the other five, and the same
as every other system's:

6. **Mapped writes are outside transactions.** After a crash, each
   chunk of a file written through a `SHARED` map holds what was in
   memory when one of the surviving checkpoints, or an `MSYNC`, read
   it: a whole chunk from one instant, never torn, never other bytes.
   Different chunks may be from different instants, and no order
   between a mapped store and any other operation is kept, except by
   `MSYNC`.

Statements 1 to 5 still hold for everything done by request, and
statement 4 (no wrong data) holds for mapped files too.

`MSYNC (map, range, ATOMIC | DURABLE)`: protect every dirty chunk in
the range, read them, and commit them as **one transaction**; the
answer names the commit. After a crash either all of those chunks are
as that `MSYNC` read them or none is, and the commit takes its place in
the order of statement 1. It is failure-atomic `msync` [R41], and costs
nothing beyond what a checkpoint does. The instant is only as sharp as
the program makes it: stores by other threads while the pass runs land
before or after it chunk by chunk, as with any `msync`.

`HOLD` (stage FM3): a map whose dirty chunks are **never** written by
a checkpoint, only by its `MSYNC` or its unmapping. The file on disk is
then always the state of the last `MSYNC`, which removes the first cost
of [R35] ("the OS can flush a dirty page at any time") and lets a
database on a mapping do without a log for atomicity. Held dirty chunks
cannot be evicted, so their number is reserved when the map is made
(12.4.11) and the map is refused if the reservation cannot be given.

A file with a live `SHARED` writable map, and transactions (D13):

- A `WRITE` outside a transaction, and a transaction's writes when it
  commits, are copied into the cache pages and are visible to every
  mapper at once. A commit that changes several pages becomes visible
  page by page; a mapper that needs one consistent state maps a
  version.
- Mapped stores are visible to `READ` at once.
- Conflict detection sees a mapped chunk as written once, at its first
  write fault of the interval. A transaction therefore gets **no
  isolation from mapped writers**, and the serialisable flag on a
  transaction that read such a file answers `UNSUPPORTED`.

#### 12.4.8 What a program sees when something is wrong

Every case ends in one of two defined ways, both bounded in time by
the region's deadline, and neither is a hang.

- **The fault fails.** The kernel raises an ordinary memory fault with
  a cause. Only now does a `RECOVER` range count: a fault in a region
  goes to the pager first, and a page that is merely not loaded is
  loaded and the access retried, inside a guarded copy as anywhere
  (decided, owner, `docs/review-2026-12-15.md` 12u.3). As built in ABI
  3.6 there are no regions, and the kernel asks the recovery range
  before a domain's ordinary fault handler; the region test goes before
  that (`docs/ipc.md`, decision 51). Inside a `RECOVER` range the thread
  then continues at the range's
  resume address with the fault address and cause; the `user` library's
  accessors for mapped files (`map.read`, `map.write`, `map.slice`
  under a guard) run inside one and return an error. Outside one, the
  fault goes to the thread's fault endpoint; with none, the domain ends
  (`docs/faults.md`). That is `SIGBUS`, with a reason.
- **The map is gone.** Its entries are removed and the next access
  takes the path above.

| Event | What happens | Cause |
|---|---|---|
| Access past the end of the file, in a page wholly beyond it | The fault fails | `RANGE` |
| The file is truncated under a map | The service unmaps the pages beyond the new end before the truncate commits; later access fails | `RANGE` |
| The device returns an error, or a chunk fails its hash and there is no good copy | The fault fails; nothing unverified is ever mapped (section 8) | `IO`, `CORRUPT` |
| No space to reserve at a first write | The write fault fails; the page stays readable | `NO_SPACE` |
| The client's budget cannot pay for a page table, or its private pages are used up | The fault fails | `NO_MEMORY` |
| The handle is revoked, the volume is locked, the object is purged | The map is gone (11.2, 9.2, section 7) | `REVOKED`, `LOCKED` |
| A checkpoint fails (10.4) | Every map of the volume is gone | `FAILED` |
| **The pager is slow:** a device that takes seconds, a removed stick (17.3), a flood from another client, write-back throttling | The thread waits, up to the region's deadline; then the kernel fails the fault without the service | `PAGER_TIMEOUT` |
| **The pager is dead:** the file service faulted or was ended | Its budget's end unmaps its pages from every client, in bounded steps paid by whoever ended it. Each later access fails at once, with no wait | `PAGER_GONE` |
| The pager is hostile or wrong | It can stall a thread up to the deadline, fail its faults, and put any of its own memory in the client's region, within the ceiling. It cannot map outside the region, raise a ceiling, see the thread's registers or hold the thread past the deadline. A client already trusts its file service for the content of its files | |

The deadline is chosen by the client side, never by the pager. The
`user` library's default is finite (10 s, *to be measured*; question 3
of section 26.2); "wait for ever" must be asked for by name.

After `PAGER_GONE`, dirty chunks that no checkpoint had read are lost
with the service, which is statement 6 and no more than a crash.

#### 12.4.9 Versions, encryption, revocation

- **Versions.** A `VERSION` map is read-only three ways: the grant has
  a fixed commit; the pages it maps are clean (12.4.6); and its region's
  ceiling makes the kernel refuse a writable entry. A handle "as of
  time T" resolves to a commit first (section 6.2) and is the same.
- **Encryption.** A chunk is decrypted once, into the cache, when it is
  read; the cache holds plaintext for unlocked volumes, as the data
  cache did before any of this. Decrypting per fault would be the same
  work for every fault after the first. Locking a volume unmaps every
  map of it, wipes those cache pages and then the keys (9.2); `purge`
  does the same for one object. Dirty chunks of a volume being locked
  are written first; if that fails, lock still proceeds and they are
  lost, reported.
- **What the disk shows.** Unchanged from 9.3: write-back of a mapped
  chunk is an ordinary chunk write with its own nonce.
- **Revocation** is `REGION_UNMAP` of the map's range in every session
  the revoked grant reached, then the answer to `REVOKE`. A client
  cannot refuse it or delay it.
- **Executable maps** are `VERSION` maps only: code is never run from a
  page that can change.

#### 12.4.10 Requests added

`MAP` (kinds and flags above), `UNMAP`, `MSYNC`, `WRITE_BACK` (private
maps), `ADVISE` (read-ahead and will-not-need hints), `MAP_STAT`
(resident, dirty and locked counts of a map). All on the session ring.
`SYNC` is unchanged and does not wait for mapped stores that no
checkpoint or `MSYNC` has read.

#### 12.4.11 Who pays

The kernel's rule (one payer a page; `docs/limits.md` 3) holds without
exception:

| Memory | Paid by | How it is bounded |
|---|---|---|
| Pages of `VERSION` and `SHARED` maps | The file service: they are its data cache (D16) | The cache's fixed size. A page is in the cache once however many clients map it |
| Private pages of a `PRIVATE` map | The client: source 1 is allocated from the budget it moved at open | Its size, agreed at open; past it a write fault fails `NO_MEMORY` |
| The region's record; the page tables under the region | The client's domain (`docs/limits.md` 4.2, 4.3) | Counted with its other tables. A last-level table that a region's unmap empties is freed and refunded (`docs/pager.md` 3.1); the tables above stay until the address space goes |
| The service's own record of a map (range, kind, counts) | The session's budget | A number of maps agreed at open; `FULL` past it |
| `LOCK`ed chunks, `HOLD` dirty chunks | Still the service's pages. **Reserved** against a per-session allowance the manifest gives, taken from the cache as a volume's quota is taken from the pool: reservations never sum to more than the cache less a floor for everyone else | Refused at `MAP`, never at a fault |

What is *not* true any more, and was the one comfort of the first
revision: "a mapping is paid for in full when made". A map of 100 GiB
costs its maker nothing until touched and the cache pays for what is
resident, so one client can push another's pages out by touching more.
The defences are the ones a shared cache already had (a cache share
per volume, D16) plus a resident limit per session, which is the
service's accounting and not a kernel budget.

#### 12.4.12 The risks, plainly

To the kernel's real-time bounds:

1. **No hold gets longer; holds get far more frequent.** A fault is
   three exclusive holds of the world lock (12.4.5), and an exclusive
   hold stops every call that is not plain IPC on every core
   (`docs/realtime.md` 7). A program scanning a mapped file can make
   tens of thousands a second. A reservation's admission test allows
   for one longest hold, not for how often other calls are delayed;
   the analysis may still stand, and the throughput of everything else
   will not. Locking is paused after stage 3 (12a.5); this is a
   workload that argues against the pause.
2. **Shootdowns.** Every eviction, every write-back and every first
   write that moves the head sends one. As built a shootdown interrupts
   only the cores running the domain whose entries changed
   (`core/src/shootdown.rs`, read for this revision), so the cost falls
   on the mapping client's own threads and not on other programs. But
   the caller waits for those cores inside its hold of the world lock,
   so the rate of shootdowns adds to item 1, and a reservation thread
   in the same domain as a thread that maps files is interrupted by
   the service's evictions. The measurements of [R35] put shootdowns
   first among the costs on Linux.
3. **A thread with a deadline must not fault.** A mapped access can
   wait for a device. The rule of section 19 stands and is sharper: a
   reservation thread uses `EAGER` version maps, or `LOCK`, and does
   not write through a `SHARED` map unless it is on `HOLD`, since a
   locked page still takes a write fault each interval.
4. **Priority.** A fault waits for the file service's CPU share.
   Without donation (not built) a high-priority thread waits behind
   whatever the service is doing for anyone.

To the design's simplicity:

5. **A second way to write a file**, outside transactions, with a
   weaker promise (statement 6), in a design whose first claim was that
   transactions are the primitive. The reference model (section 22)
   must model stores it cannot see.
6. **The cache stops being private memory.** Before, no client could
   touch a byte the service would later read. Now the rule "never
   interpret a data page" has to hold in every line of the service.
7. **The kernel grows an object kind and a fault path** for one user,
   and `ARCHITECTURE.md` 7's "mapping is eager" gains an exception.
   Each of teardown, revocation, a domain's end and a budget's end gets
   one more thing to unmap. These are the paths the loom models and the
   hostile reads have cost most on.
8. **It may still be slow.** [R35]'s conclusion is about Linux, whose
   fault path is several times cheaper than this one can be. Software
   that is fast on Linux because of `mmap` will not be fast here
   because of it.
9. **A dead file service takes its clients' mapped memory with it.**
   Before, a client lost handles and got errors; now a pointer faults.

What does not get worse: the store's integrity (the hash covers a
private copy), secrecy (devices see only ciphertext; the cache is
never a DMA window, 4.2), the isolation of budgets, and stages F1 and
F2.

#### 12.4.13 Stages

| Stage | What | Kernel it needs | Size (*estimates*; lines of Rust, tests as large again) |
|---|---|---|---|
| **F1, F2** | Unchanged. The core knows nothing of mapping | None | |
| **F3** | The cache is built in the shape this section needs: memory objects, chunk units, clean chunks named by pointer, write-back that reads once into a private buffer. `MAP … VERSION, EAGER` only: a read-only memory object handed to the client, as the first revision had | **None** | About 500 more than the first revision's F3 |
| **FM1** | Regions at session open; the fault server; on-demand `VERSION` maps; `PRIVATE` maps and `WRITE_BACK`; eviction by unmapping; every failure of 12.4.8 | **M1** and `BIND` (QB) | Service 1,200 to 1,800; `user` 400 |
| **FM2** | `SHARED` writable maps: write faults, space reservation, moving the head, write-back with protect, `MSYNC`, coherence with `WRITE` and transactions, dirty limits | **M2** | Service 1,500 to 2,500 |
| **FM3** | By measurement: `HOLD`, `LOCK`, victim choice by accessed bits, a dirty allowance | **M3** | Open |

| Kernel stage | What | Size (*estimates*: kernel and `core`, then tests) |
|---|---|---|
| **The pager note** | `docs/pager.md`, accepted 2026-12-18: the design behind 12.4.4, with the lock order, the teardown steps, and the loom models owed. Not built | A note |
| **M1** | The region object and its record; `REGION_CREATE`, `REGION_ATTACH`, `REGION_MAP`, `REGION_UNMAP`; fault routing, the fail answer with a cause, the deadline; teardown from all four directions; `abi` and `user` | 1,100 to 1,300 + 1,500 to 1,800; `abi` 100; `user` 250 |
| **M2** | `REGION_PROTECT`; raising an entry's access on both architectures; the three operations in the queue | 300 to 400 + 400 to 500 |
| **M3** | By measurement: `REGION_AGE`; freeing emptied tables; taking the fault path off the world lock | Open, and the last is not small |

For scale: `mapping.rs` is 855 lines and the queue's stage Q2 is 1,400
with 1,300 of tests (`docs/queue.md` 23). M1 and M2 together are a
stage of that size. `BIND` (250 + 350) is already planned.

Order: the pager note is written after F3 runs on the real kernel
with eager maps, so that it is written against a cache that exists.
M1 does not start before F1's crash harness is clean (section 24): if
the store's idea fails, none of this is wanted.

#### 12.4.14 If the owner looks at this again

The recommendation of this note is unchanged, and is a subset of what
is designed above, so taking it later costs nothing already spent:

- **Build F3 and FM1.** Eager and on-demand read-only maps of fixed
  versions, and private copy-on-write maps with atomic `WRITE_BACK`.
  That needs kernel stage M1 only, has no dirty tracking, no write
  faults on shared pages, no statement 6, no hostile writer in the
  cache, and covers loading programs, reading large files and editing
  a file in memory.
- **Build FM2 only when a named program needs it** and cannot be
  ported to `WRITE_BACK` or to transactions: a database that keeps its
  whole file in a shared mapping, or one that uses a shared mapped
  file as memory between processes.
- If FM2 is built, make `HOLD` with atomic `MSYNC` the mode programs
  are steered to: it is the only form of shared writable mapping whose
  crash behaviour a program can reason about.

## 13. Quotas, accounting and cache memory

**Disk space** follows the kernel's budget model: every volume has a
quota carved from its parent's, so quotas form a tree and cannot sum to
more than the pool. A volume's quota covers its head and its history
(section 6.3). The pool keeps a reserve (about 1/64, *to be measured*)
that only removal, retention and `ADMIN` may use, because a
copy-on-write store needs space to free space.

**Memory.** Under the kernel's rule every page has one payer:

| Memory | Paid by |
|---|---|
| A session's rings, pools, handle table, open transactions, records of its maps | The client (the budget moved at open) |
| The private pages of a private mapping | The client (the same budget) |
| The region record and page tables under a client's mapped ranges | The client's domain |
| Every shared mapped page, of a fixed version or of the head, clean or dirty | The data cache: it is the same page |
| The metadata cache (tree nodes) and the data cache | **The file service's own budget, fixed by the manifest** |
| Buffers shared with the block service (at most 2 MiB an object, 128 MiB a controller: section 4.2) | The file service |

Section 12.4.11 has the detail for mapped files, with the reservations
(`LOCK`, `HOLD`) and the per-session resident limit that keep one client
from taking the whole cache.

**D16 (the cache).** *Options:* (a) a cache the service pays for, of
fixed size; (b) each client pays for what it caused to be cached; (c) no
shared data cache: clients keep what they read. *Choice:* (a). *Why not
(b):* a page two clients use has two payers or an arbitrary one, and
when a paying client dies its pages vanish under the others. *Why not
(c):* a compiler started a thousand times would read the same files a
thousand times. *Cost:* the cache does not grow into idle memory as
Linux's does; its size is a number in the manifest that someone must
choose. One client can push another's data out of it, and can learn from
timing whether a block was cached, which leaks what another client
touched (section 18). A volume can be given its own cache share to stop
both. Since the decision for full `mmap` semantics the data cache is
also every shared mapped page: a client fills it by touching memory,
with no request the service could throttle, dirty chunks in it cannot
be evicted until written, and its size bounds what all programs
together can have mapped and resident. The cache must be built from
memory objects in chunk units from F3 on (12.4.13). *Would change it:*
the kernel gaining a way to lend memory that can be taken back; then a
client could pay for the pages it keeps resident.

**CPU time.** Hashing and encryption run in the file service, on its
reservation, for whichever client asked. Rings do not donate a
scheduling context. The service bounds work per session per turn and
serves sessions in rotation. This is fairness, not a guarantee (section
19).

## 14. Time

What `docs/entropy-and-time.md` 7 gives: a wall clock that may be absent
(a Raspberry Pi has none), may be an hour or a day wrong, steps when it
is set, and whose "confirmed" mark is weak (review item E8, decision
12g.5). What the design does with that:

**D17 (time).** *Options:* wall-clock timestamps as in every existing
file system; logical order only; logical order with the wall clock as an
annotation. *Choice:* the last.

- **Order is the pool sequence number.** Nothing compares wall-clock
  times to decide which version is newer.
- **A commit records what is always true:** the boot identifier (random,
  drawn at the service's start) and the monotonic clock.
- **Wall time is derived.** The pool's boot table holds, per boot, what
  `TIME_READ` said: the boot time, its source, the step count, and each
  later correction. A commit's wall time is computed from its monotonic
  time through that table. If a time service sets the clock ten minutes
  after start, the earlier commits of that boot are dated correctly from
  then on, without rewriting any of them.
- **Objects carry no wall-clock times.** An object record holds the
  sequence numbers of its creation and last change. "Modified when?" is
  the time of that commit. There are no access times.
- **`open_at (time T)`** answers a commit and how sure it is: *exact*
  (the clock had a real source across that stretch and did not step),
  *bracketed* (between these two commits), or *unknown* (the boot had no
  clock; here are the commits of that boot in order). A program that
  needs a precise version names a commit.
- A time a program wants to *declare* (the modification time inside an
  archive being unpacked) is an attribute. The core never orders by it.

*As built* (`docs/filesystem-format.md` 5.3 and section 12): the identifier is
drawn once a boot by the root task, and each commit holds its own wall-clock
seconds, with what they rest on in its note. There is no boot table.

*Cost:* tools that sort by modification time read a derived value that
can change when a clock is corrected. *Would change it:* nothing
foreseen.

## 15. Concurrency and many writers

- **Readers never wait for writers.** A reader holds a root; nothing
  reachable from it changes. This is the gift of copy-on-write.
- **Writers** build transactions privately and in parallel. Commit
  validation and the merge into the pending checkpoint take a short
  per-volume lock.
- **The checkpoint** writes nodes bottom-up; hashing and encryption of
  chunks and nodes are spread over worker threads; one thread writes the
  root.
- **Allocation** is from per-thread open segments, so threads do not
  contend on the free-space table.
- **Many writers to one file:** different chunks do not conflict; appends
  commute and are ordered by commit; overlapping writes conflict and one
  retries.

**D18 (threads).** *Options:* multi-threaded from the start; or a
single-threaded core first. *Choice:* stages F1 to F3 are one thread,
on purpose: a single-threaded, I/O-free core can be run deterministically
through every crash point (section 22), which is worth more than speed
until the format is trusted. Threads are added at F6, with loom models
for the two protocols that need them (publishing a new root to readers;
the session rings, which the `ring` crate already models). *Cost:* early
numbers will not show scaling. *Would change it:* nothing before F6.

## 16. Compatibility: a POSIX layer, above and outside

Software to port (`ARCHITECTURE.md` 18: "no software" is the largest
risk) expects POSIX. The layer is a **library in the program**, as the
TCP/IP stack is (`ARCHITECTURE.md` 10), or one server per group of
programs that must share a view. It holds only the handles its program
was given.

| POSIX | Layer |
|---|---|
| File descriptors | A table of handles |
| Absolute paths, the current directory, `..` | Resolved by text against the program's handle table; `..` is handled lexically and cannot rise above a given handle |
| Symbolic links | A file with a `posix.symlink` attribute, followed by the layer, inside its handles |
| Owner, group, mode, times | `posix.*` attributes: stored, returned, enforced by nobody (or by a multi-user server if one is ever wanted) |
| `rename`, `link`, `unlink` | One transaction each |
| `fsync (fd)` | Wait until the commit holding this descriptor's last change is durable. Stronger than POSIX: because of the prefix rule, "write, then rename, never sync" is already atomic and ordered |
| Advisory locks | A lock service or the layer; not the store |
| `inotify` | `WATCH` and `DIFF` |
| `mmap`, read-only or private | `MAP` (`VERSION` or `SHARED` read-only; `PRIVATE`), from stage FM1; before it, eager maps of fixed versions only |
| `mmap`, shared and writable | `MAP … SHARED`, coherent between processes and with `read` and `write`, from stage FM2 (12.4). `msync` is `MSYNC` and is atomic, which is more than POSIX asks. A mapping does not extend a file. Before FM2: a private copy written back at `msync` and `munmap`, **not coherent between processes** |
| `SIGBUS` | A memory fault with a cause (12.4.8), delivered to the thread's fault endpoint; the layer turns it into a signal if it emulates signals |
| `mlock`, `madvise` | `LOCK` (reserved, may be refused), `ADVISE` |
| Hard links, sparse files, extended attributes | Direct |

The rule that keeps the layer from shaping the core: **nothing in the
on-disk format or the service protocol names a POSIX concept.**
Attributes are opaque bytes under namespaced names. WASI's file interface
needs less: it is already handle-relative [R15].

## 17. Boot, pools, removable media, restart

### 17.1 Boot

```
 firmware ─▶ ESP (FAT, as UEFI requires; the Pi's boot partition likewise)
              holds: loader, kernel, root task, and the boot set:
              block driver, file service, key service, the signed manifest
 root task ─▶ starts the boot set from its own image
           ─▶ file service opens the pool; the manifest names the system
              volume's commit id
           ─▶ everything else is loaded from the system volume, each block
              verified up to that id
```

- The file service cannot be loaded from the store it serves, so the boot
  set lives in the boot image. It is small and changes rarely.
- A signed manifest that names a commit id extends the signature over the
  whole system volume (`ARCHITECTURE.md` 12, items 1 and 2).
- "Two image slots and a fallback" (item 3) become two pins of the system
  volume. An update is a new commit and a pin marked "try"; a boot that
  does not confirm itself uses the other pin. Only the boot image needs
  two real copies on the ESP.
- The ESP is written by a small FAT library, used only for that. FAT is
  not crash-safe; the two copies are what make its update safe.
- The system volume is clear and verified; data volumes are encrypted and
  unlocked after boot (decided, 12k.3).

### 17.2 Pools and devices

A pool has one or more devices, mirrored or not (section 5.4). A device
is recognised by a label holding the pool's id and its place in it. A
second pool is a second file service. Adding and removing a device are
segment moves (D6).

### 17.3 Removable media

- A Nacre-formatted stick is a pool with its own service instance
  (section 4.1). Pulling it out suspends the pool: requests wait or fail
  by the client's choice. If the same device returns and its newest root
  is the one the service last wrote, the service carries on and re-sends
  what was not yet flushed; otherwise the pool is reopened from disk.
- FAT and exFAT sticks from other systems need a translator service that
  speaks the same file protocol. It has no history, no transactions and
  no verification, and says so in its answers. It is not part of this
  design beyond the ESP library.

### 17.4 Failure and restart of the services

| What fails | What happens |
|---|---|
| **Block service** | The file service does **not** re-send writes after a driver restart: it holds no write log, and its device errors (all but a timeout, and a medium error of a read, which is that read's alone) are `DeviceError::Gone`, which fails the pool as F-20 does (`docs/filesystem-service.md` 10). A driver restart is, for the pool, a power cut: every write not covered by a completed flush may or may not have reached the medium (a controller reset's effect on its volatile cache is unverified), the file service is restarted with the driver, opens the pool in place on the newest complete checkpoint, its generation is new, and a commit that was acknowledged but not durable is `LOST` (statement 3 of section 10.2). Clients see their sessions end and a new generation, not a pause. A driver restart itself comes with stage R5; until then **a PCI function is handed out once a boot** (`docs/iommu.md` 12.2) and the death of a real controller's block service is the end of the pool until the next boot. The RAM block service of stage F3 restarts as described. A write log that would keep `ATOMIC` commits across a driver restart is a larger design that nobody has asked for (`docs/design-restart.md` 8, decision 4) |
| **File service** | Its clients' sessions die: handles `GONE`; mapped pages are unmapped from every client by the end of the service's budget, and a later access fails with `PAGER_GONE` (12.4.8); dirty mapped chunks no checkpoint had read are lost. The supervisor restarts it; it opens the pool as after a crash. Commits not yet durable are lost, which is statement 3 of section 10.2. The endpoints behind the manifest's root grants are kept by the supervisor and handed to the new instance, so a program's first handles still work and its library reopens from them. Derived and exported grants are gone. **Built in stage R3** (`docs/restart-r3.md`) for the service on a partition's range, the second start in the root task: the supervisor ends the dead instance's budget, revokes its instance node, and starts the next instance number; a session call in flight is `Restarted` (outcome unknown, never retried), and `Session::reopen` through the root grant gives a session with a new generation |
| **Key service** | Unlocked volumes stay unlocked; nothing new can be unlocked until it returns |
| **A client** | Its session and open transactions are dropped. Nothing else notices |

## 18. Threat model and failure modes

Attackers follow `ARCHITECTURE.md` section 3.

| Attacker | Must hold | Not promised |
|---|---|---|
| **A program with some handles**, sending any bytes on its ring and changing its buffers at any time | It reads and writes only what its grants allow; it cannot leave its subtree; it cannot change or hide history without `ADMIN`; it cannot make the service use memory beyond what it paid for; a malformed request is an error, not a crash (the protocol decoder is fuzzed) | Availability of the service to others under a flood of requests or of page faults (throttled, not guaranteed). Timing: it can learn whether a block was in the shared cache, and so something of what others read; a mapping makes that measurement a single memory access. With a shared writable mapping it writes directly into cache pages: it can change only the content of files it may write, the stored hash always covers what was stored (12.4.6), and it cannot change any fixed version |
| **A block service or device** that returns wrong data, drops or reorders writes, or replays old blocks | Every wrong, missing or stale block is detected. Encrypted volumes stay secret from it | Availability. A device that lies about flush can lose recent commits; it cannot make the pool silently wrong. A trusted-DMA driver can read all memory and nothing holds |
| **Someone with the disk** (theft, a copy) | Encrypted, locked volumes are secret but for section 9.3's leaks. Tampering is detected at unlock and on read | Replacing the disk with an older copy of itself. A changed boot image, until boot is signed. Anything about a clear volume |
| **A crafted pool on removable media** | The parser bounds every length, count and depth before use; cycles and absurd sizes are errors. A fault stays in that pool's service instance | That the instance stays up |
| **The owner's mistake, or a program gone bad with `WRITE`** | Earlier versions stay readable for as long as retention keeps them | Anything past retention, or if the program held `ADMIN` |

Failure modes, with what happens:

| Failure | Result |
|---|---|
| Power loss at any instant | Section 10.2 |
| A bad sector, bit rot, a misdirected or dropped write | Detected by hash; repaired from the other copy if there is one; else `CORRUPT` for that range and those versions |
| A device that acknowledges a flush it did not do | Recovery steps back up to the reuse delay, read-only; writing on from the older root needs a person's word (5.5). Beyond the delay, loss, detected |
| Device full | Unpinned history is dropped first; then writes fail with `NO_SPACE`; removal still works (the reserve) |
| Memory corruption | **Not detected** if it happens before hashing |
| The generator not seeded | Encrypted volumes are read-only |
| The clock absent or wrong | Order unaffected; times derived later or marked unknown |
| The file service slow or dead while a program touches mapped memory | A fault that fails with a cause, within the region's deadline; never a hang (12.4.8) |
| **A bug in this code** | The likeliest cause of loss by far. Section 23 |

## 19. Not in scope

Said so nobody assumes otherwise:

- POSIX semantics in the core; owners, groups, modes, ACLs; symbolic
  links; device nodes; access times.
- Parity RAID and erasure coding; deduplication; file clones (reserved);
  compression in the first stages (reserved).
- Network, cluster and replicated file systems; sync between machines
  (the commit chain is a base for it, and nothing more is designed).
- Zoned devices and spinning disks as tuned-for targets; persistent
  memory; tiering and cache devices.
- Swap files; files as kernel paging store; a page cache in the kernel;
  mappings coherent across pools, or between a branch and its origin;
  growing a file through a mapping; pagers other than file services.
  (Coherent shared writable mappings of one file were here. They are in
  scope by the owner's decision: section 12.4.)
- Real-time I/O: no latency bound is promised on any file request or on
  any access to mapped file memory that is not an eager map of a fixed
  version. A thread with a reservation loads what it needs before its
  deadline starts (12.4.12).
- Transactions across volumes (the checkpoint is pool-wide, so this
  could be added).
- Detecting a whole-disk rollback; hiding access patterns; deniable
  encryption.
- Merge tools; case-insensitive names; name normalisation.
- Reading or writing ext4, NTFS, APFS or ZFS pools.

## 20. Comparison

Cells marked (u) are from memory **(unverified)**; the others carry the
source in sections 3 and 9.3.

| | **This proposal** | **ZFS** | **Btrfs** | **bcachefs** | **APFS** | **Fxfs** | **A git-like store** |
|---|---|---|---|---|---|---|---|
| Unit | Chunk of 4 KiB to 1 MiB per file; 16 KiB nodes | Record up to 128 KiB default (u) | Extent; 16 KiB nodes (u) | Extent; large log-structured nodes (u) | Extent (u) | Extent | Whole object (blob), or content-cut chunks |
| Content-addressed | No: located and hash-verified; a root hash names a state | No; same | No | No | No | No | Yes |
| Structure | Copy-on-write B+tree, root ring, no log | Copy-on-write tree, root ring, intent log | Copy-on-write B-trees, log tree | B-trees plus journal | Copy-on-write B-trees (u) | LSM trees plus logical journal | Hash DAG, pack files |
| History | Every checkpoint a kept commit, thinned by policy | Snapshots on request | Snapshots on request | Snapshots on request | Snapshots on request, read-only | Not at the time of its design note | Every commit |
| Branches | Writable, constant time | Clones | Writable snapshots | Writable snapshots (u) | No (file clones only) (u) | No | Yes |
| "As of T" | An open call; time resolved through the boot table | Per snapshot, by path (u) | Per snapshot | Per snapshot | Per snapshot | No | By commit |
| Data checksums | BLAKE3 in the parent, always | fletcher4 default; sha256, blake3 options | crc32c default, separate tree (u) | Yes (u) | **No** (2016) | Stored in extents after encryption | The hash is the name |
| Self-healing | From a mirror or second metadata copy; scrub | Yes; scrub | Yes on RAID 1; RAID 5/6 unstable | Yes (u) | No | No (u) | No |
| Encryption | Stream cipher under the hash tree; per-object keys; key service | AES-GCM or CCM per dataset | None native (u) | ChaCha20/Poly1305, whole file system | Per-file keys | AES-XTS per file; crypto service | None (restic adds it) |
| Leaks when locked | Chunk sizes, counts, change pattern | Dataset names, file sizes, holes, properties | n/a | Superblock, node headers | (u) | Object count, extents, volume names | n/a |
| Atomicity for programs | Multi-object transactions; prefix order after a crash | POSIX; internal transactions only | POSIX | POSIX | POSIX plus atomic safe-save (u) | Internal transactions; POSIX-like outside (u) | A ref update |
| Naming | Handles; downward paths; no global root | Paths, users, modes | Paths | Paths | Paths | Fuchsia directory capabilities (u) | Paths inside a tree |
| Erase one file with history kept | Destroy its key; names remain until retention | Destroy snapshots | Destroy snapshots | Destroy snapshots | (u) | "Not planned" | Rewrite history |
| Timestamps | Sequence order; wall time derived | Wall clock | Wall clock | Wall clock | Wall clock | Wall clock (u) | Wall clock in commits, order by parent |
| Mapped files | Planned: the service's cache is the mapped memory and the service the pager; shared writable maps coherent; `msync` atomic; faults are messages | Kernel page cache beside its own cache (u) | Kernel page cache | Kernel page cache (u) | Kernel unified cache (u) | The kernel's pager-backed memory objects; the file system supplies and writes back pages [R36, R37] | The host's |
| Where it runs | User-space service; pure Rust core, host-testable | Kernel | Kernel | Kernel module | Kernel | User-space service, Rust | A program |
| Maturity | **None** | About twenty years | About fifteen; parts still unstable | Out of mainline Linux in 2025 | Shipping since 2017 (u) | Shipping in Fuchsia (u) | About twenty years |

## 21. Performance targets, and how to measure

All are **targets**. Host numbers are for the core against an in-memory
device, one thread, on the CI runner; machine numbers wait for stage F4.

| Measure | Target |
|---|---|
| Open a pool, clean or after a crash | ≤ 50 ms plus device reads; independent of pool size |
| Pin, branch | One item; ≤ 1 ms on the host |
| Create small files in batched transactions (host) | ≥ 100,000 a second |
| Sequential write, hashed and encrypted, one core | ≥ 500 MiB/s on the PC; ≥ 100 MiB/s on the Arm board (*estimates of what BLAKE3 and ChaCha20 allow; unverified*) |
| Sequential read, verified and decrypted | As write |
| Device bytes written per byte of data, sequential | ≤ 1.05 |
| The same, 4 KiB random overwrites of a large file, 5-second checkpoints | ≤ 3 |
| Durable commit of one small transaction | ≤ 2 device flushes plus 1 ms |
| 4 KiB random read, uncached, through both services | Device time plus ≤ 20 µs; `ARCHITECTURE.md` 15's "within 10% of Linux with io_uring and direct I/O" is the block service's target, and this adds the file service's share |
| File service memory, idle, without caches | ≤ 4 MiB |
| A fault on a cached chunk of a mapped file (stage FM1) | ≤ 5 µs, and ≤ 0.5 µs a page with the chunk mapped at once (*estimates by counting kernel entries, 12.4.5; unverified*) |
| Writers stopped by write-back of one mapped chunk | The time to encrypt it once: ≤ 2 ms for 1 MiB on the PC |
| World-lock holds a second under a mapped scan, and what they cost other programs | To be measured before a target is set (12.4.12) |
| `diff` of two commits | Time proportional to the changed items |

How:

1. **A model device first.** The fake block device counts reads, writes,
   flushes and bytes by kind (data, node, root), and can charge a
   latency per request from a table (an NVMe drive, an SD card). Write
   amplification and flush counts are properties of the design and can be
   measured exactly on the host, on every commit, with thresholds in CI.
2. **Recorded workloads:** unpack a source tree, build it, overwrite a
   database file at random, append to logs, delete everything.
3. **Then real devices**, against Linux on the same machine, when a
   driver exists.

## 22. Testing and verification

The core crate `fs` is `no_std` with an allocator and **does no I/O**: it
is a state machine. (As built in F1 it is not yet one: the device is a
synchronous trait the core calls, `docs/filesystem-format.md` 12.10. The
runs are reproducible all the same, because the device is the test's.)
It is given completions (`this read returned these
bytes`, `this flush completed`) and returns requests to issue. The clock
and the random source are inputs too. Therefore every run is
reproducible from a seed, and a test can stop the world between any two
events.

| Layer | What it checks |
|---|---|
| **A reference model** | A few hundred lines: a volume is a map from path to bytes, history a list of such maps, a transaction a function on the head. No disk. It is the specification |
| **Property tests against the model** | Random sequences of operations on several sessions; after each, every answer and the whole visible state must equal the model's |
| **Crash injection at every write** | For each sequence, for every prefix of the writes issued, and for every subset of the writes not yet covered by a flush (dropped, or torn to garbage): open the result. It must open, and equal the model after some prefix of the commits that includes every `DURABLE` one. This is crash refinement [R27] used as a test oracle. Exhaustive for all sequences of up to four operations, since most real crash bugs need three or fewer [R20]; random beyond |
| **The reachability oracle** | After every checkpoint in tests: walk every kept root. Reachable and free never overlap; reachable, free and pending cover the pool. Catches a wrong free (D9) at once instead of at the read that would find it |
| **Device faults** | Read errors, write errors, flipped bits, misdirected and dropped writes, a device that stops. With a mirror: the right bytes or repair. Without: `CORRUPT`, never wrong bytes |
| **Format fuzzing** | `cargo fuzz` on the parser of every on-disk structure and on "open this image, then run these operations". No panic, no hang, no unbounded allocation, no out-of-range request to the device. Plus XFS's method: corrupt each field of each record in turn [R11] |
| **Protocol fuzzing** | The session request decoder, with hostile buffers that change between reads |
| **Loom** | Publishing a new root to concurrent readers; the rings (already modelled in `ring`) |
| **Mapping, in the model** (from FM1) | The cache's chunk states are part of the core's state machine, with the kernel's region calls as events it emits, so they run on the host like the rest. The reference model gains "a store to a mapped range at any moment". Properties: a `VERSION` map's bytes equal the model at its commit after any sequence; every `SHARED` map and `READ` of a range see the same bytes; after a crash, statement 6 holds for every mapped chunk and statements 1 to 5 for the rest; an `MSYNC` is all or nothing; no page of metadata is ever in a region |
| **Mapping, in the kernel** (stage M1) | Loom models owed by the pager note: a fault against an unmap, against the region's end, against the pager's budget ending; the deadline against a late reply. Tests that every hold stays within `docs/realtime.md` 7's counts |
| **Miri** | The core's tests, nightly, as for the kernel |
| **Format fixtures** | An image from every released format version, opened by every later build |
| **Key hygiene** | A test that no key byte is in a freed buffer; the disassembly check of 12g.3 for the wipe |
| **Nonce uniqueness** | The fake device records every (key, nonce) pair across crashes and reopenings and fails on a repeat |

All of this runs on GitHub-hosted runners with no QEMU: host tests on
every push, fuzzing and Miri nightly (`CONTRIBUTING.md`).

**Formal verification.** Not planned for the whole. FSCQ, Yggdrasil and
the verified Bε-tree show it is possible for small systems with large
effort [M12, R27, R28], and none of them is a versioned, encrypted store.
What is in reach, in order: the executable model and the oracles above
(the method of [R30]); typestate in Rust for "hash before write" and
"flush before root" [R29]; a bounded model checker (Kani) on the node
parser and the dead-list rule. Each is optional and none is a gate.

## 23. Difficulty, risk, and when it holds real data

**Decided (owner, 2026-12-16, `docs/review-2026-12-15.md` 12k.5): it
may hold real data "when it seems to work".** The first revision
recommended eight conditions first. They are not a gate. They are kept
below as a hardening checklist, and the design provides a small safety
net whatever is done with the list.

### 23.1 The risk, stated once

**A new file system loses data, and this one will be trusted before it
has been proven.** Btrfs is about fifteen years old and still marks
features unstable [R2]. bcachefs had a decade of full-time work by its
author and was removed from the mainline kernel in 2025 [R4]. Fuchsia's
own note on Fxfs said "there is some way to go" [R7]. ZFS had a team
and years before it was trusted [M1]. One person, part of whose time
goes to a kernel, should expect the first versions to eat data. With
no gate, the first loss is most likely to be found in data the owner
cares about and not by a test. "Seems to work" cannot see the faults
that matter most here, because they are silent until an old version is
read, a device lies about a flush, or power fails at the wrong write.

What makes the attempt more plausible than it sounds: no log replay,
no reference counts, no parity, no dedup, no in-place update, one tree
format, one writer thread at first; a core that can be driven through
every crash state on a laptop; a model to compare against. It is
deliberately less than ZFS.

Where it is most likely to go wrong:

1. *Dead lists and retention* (D9): a wrong free is silent until an old
   version is read.
2. *The key table* (D10): the one structure outside history; losing an
   entry loses an object in every version.
3. *The nonce rule and the unreviewed cryptography* (D12).
4. *Devices that lie about flush*: outside the model the tests use.
5. *Running out of space*: a copy-on-write store that cannot free
   because it is full is a classic failure.
6. *The format itself*: a mistake found after data exists must be
   carried for ever, or migrated.
7. *Performance*: two service hops, a fixed cache and a fault path of
   several messages (12.4.5) may make it too slow for the self-hosting
   goal, however correct.
8. *Mapped writes* (12.4.6, from stage FM2): a second path by which
   data reaches the store, outside the transactions the crash harness
   was built around.

### 23.2 The safety net the design provides anyway

Four things, each small, each in the stage plan (section 24), none
dependent on the checklist:

1. **A format version number.** The root record carries a version and
   feature flags of three kinds (a reader that does not know a flag may
   still write, may only read, or must refuse) from the first image
   stage F1 writes. Every change of layout changes the number. A build
   refuses a version it does not know and never guesses. An image of
   every version ever written is kept as a test fixture (section 22).
2. **A read-only mode.** Any pool can be opened so that nothing at all
   is written: no epoch, no repair, no retention. There is no log to
   replay, so a read-only open is complete. It is a flag of the host
   tool from F1 and of the manifest's entry for a pool from F3, and the
   service drops to it by itself when it finds a version or flag it
   may only read. The first thing to do with a pool that misbehaves is
   to open it this way.
3. **A salvage tool, in stage F2**, as before: written against the
   format note and not against the core's code, it copies files and
   their versions out of a damaged pool to another file system. Until
   F2, the F1 host tool's `export` (a tree at a commit, to a host
   directory or an archive) is what there is; it uses the core's own
   code, so a bug in the core can be in it too.
4. **A warning at first mount.** The root record carries an
   `EXPERIMENTAL` flag until a format version is declared stable by the
   owner. When a pool is made, and the first time each volume is opened
   in a boot, the service writes a log line saying the format is
   experimental and may lose data; the answer to that open carries the
   mark, the `user` library hands it to the program, and the shell and
   every tool print it. It cannot be turned off by a client.

### 23.3 The hardening checklist (recommended; not a gate)

Each item removes one way of losing data. They are listed in the order
they become cheap. The owner decides which are done and when; the note
records which have been.

| | Item | Removes | Cheapest at |
|---|---|---|---|
| 1 | The on-disk format written down in its own note, with the version and flags of 23.2 | Format mistakes that must be carried for ever | F0, while it is small |
| 2 | The read-only mode and the **salvage tool** of 23.2. The second implementation is also a check on the format note | Losing what is still on the disk | F1, F2 |
| 3 | An **offline checker** that walks every kept root, verifies every hash, and rebuilds the free-space table from reachability | A wrong free going unnoticed (risk 1) | F1: it is the reachability oracle of section 22, run on a real image |
| 4 | The crash harness of section 22 exhaustive to four operations and clean; fuzzers clean for a stated time (proposed: 30 CPU-days with no new finding) | Crash-consistency bugs within the model | F1 |
| 5 | **Power-cut tests on real devices**: a relay cutting power during writes, at least a thousand cuts on each kind of device used (an NVMe drive, a SATA SSD, an SD card), no loss beyond section 10.2 | Risk 4, which no host test reaches | F4 |
| 6 | A hostile read of the format and of the cryptography by people who did not write them | Risks 3 and 6 | Before F2's keys matter |
| 7 | Three months of daily use with every volume also copied to a mature file system, and a tool that compares the two | Everything not thought of | From F4 |
| 8 | An export to a plain archive, so data can always leave | Being locked in to a format that failed | F1 (`export`) |

One practice costs nothing and is worth more than any item above while
the list is incomplete: **keep a second copy, on a file system that is
not this one, of anything put here.**

## 24. Build plan

Sizes are lines of Rust without tests, *estimates*; tests are expected
to be as large again. Stages F1 and F2 need **no kernel change**, no
driver and no QEMU. Stage F3 needs none either. The mapping stages
(FM1 to FM3) and the kernel stages they need (M1 to M3) are set out in
12.4.13 and summarised here.

| Stage | What | Size | Needs |
|---|---|---|---|
| **F0** | This note accepted. The format note. The reference model | 500 | The owner |
| **F1** | Crate `fs`: one device, one clear volume, files and directories, attributes, transactions, the checkpoint protocol, history, retention, pins, `open_at`, `diff`, hash verification. **The format version, the feature flags and the `EXPERIMENTAL` flag in the root record; opening read-only** (23.2). An in-memory block device with crash and fault injection; a file-backed one. A host tool to make, inspect, check and `export` images. The crash harness, the oracles, the fuzzers | 6,000 to 9,000 | Nothing but the host |
| **F2** | Two metadata copies, mirrors, scrub and repair, segment moves. Encryption, the key table, `purge` (decision 12k.2), locking. Branches. Quotas and the reserve. **The salvage tool** (23.2) | 5,000 to 7,000 | The cryptography review before its keys matter |
| **F3** | The file service on the real kernel: sessions on rings, handles, grants, export and revoke; the caches, **in the shape mapping needs** (memory objects, chunk units, clean chunks named by pointer; 12.4.13); `MAP` of a fixed version, eager, as a read-only memory object; the read-only mount and the first-mount warning (23.2); the `user` library's file interface. Runs against a **RAM block service** (a memory object), so it needs no driver and no IOMMU | 3,500 to 5,500 | Rings and sessions as `docs/ipc.md` specifies. The kernel queue helps (stage Q1 is enough), and is not required |
| **F4** | The block protocol; the virtio-blk-pci block service; the GPT library; the storage manager | 2,000 to 3,000 | DMA as built (`docs/iommu.md` 11.4, 12): under QEMU, a virtio function on the root bus behind the emulated VT-d unit, or named trusted-DMA where there is no `DMAR` table. On real machines it waits for what stage 1 does not hand out (section 4.2) |
| **F5** | Boot from it: the boot set in the image, the manifest naming a commit, the system volume, two pins and fallback, the ESP writer | 1,500 to 3,000 | Signed boot for the guarantee to mean anything |
| **FM1** | On-demand maps of fixed versions; private copy-on-write maps | 1,600 to 2,200 with the `user` part | F3; the pager note; kernel **M1** (1,100 to 1,300 lines and 1,500 to 1,800 of tests) and `BIND` |
| **FM2** | Shared writable maps, coherent with `READ` and `WRITE`; `MSYNC` | 1,500 to 2,500 | FM1; kernel **M2** (300 to 400 and 400 to 500) |
| **FM3** | By measurement: `HOLD`, `LOCK`, victim choice | open | FM2; kernel **M3** |
| **F6** | By measurement only: threads, an intent log, compression, discard tuning, an NVMe block service, removable media, the POSIX layer | open | Numbers from F4 |

The F3 row is not what was built. As settled after the hostile read: at
most eight sessions whose buffers the service pays for, requests as calls,
no rings, no export, no `MAP` and no cache shaped for mapping; the two
per-file marks and the retention rules of 12p to 12r came with it
(`docs/filesystem-service.md`). Mapping's first step moves to FM1.
The format change 12v.3 and 12v.4 ask for was format version 2, accepted
2026-12-17 (`git show 2002ee88:docs/filesystem-format.md`, section 14). No
program ever made such a pool, and its code was taken out on 2027-01-02, before
format version 3 (`docs/design-strands.md` 10.2, line 2).

F1 is the test of the whole idea. If the crash harness cannot be made
exhaustive and clean on F1, stop and rethink before F2, and before any
kernel work for mapping.

FM1 and FM2 do not depend on F4 or F5 and can come before or after
them. The self-hosting goal (12b.1) needs F5; whether it needs FM1
depends on whether its programs fit in memory when mapped eagerly, and
it does not need FM2 unless a program it must run does.

"Seems to work" (section 23) is a judgement the owner makes at any
stage from F4 on. The plan does not mark a stage at which it becomes
true.

### 24.1 What is built: F0 and F1 (2026-12-16)

**F0.** `docs/filesystem-format.md`: the on-disk format, version 1, byte
for byte; the checkpoint and opening rules; the free-space and dead-list
rules; what a reader refuses; the reference model and the four oracles.

**F1.** The crate `fs` (package `nacre-fs`): `no_std` with `alloc`,
`#![forbid(unsafe_code)]`, no dependency, no I/O of its own. About 6,100
lines without tests (BLAKE3 340, codecs 1,000, devices 510, the tree 830,
the allocator and verified reads 300, the pool, transactions and checkpoint
1,130, operations and handles 710, history 440, the checker, scrub and
export 900), the reference model 700, the host tool 375, and 3,400 lines
of tests and fuzz target.

- One device, one clear volume: files (inline to 2,048 bytes, else chunks
  of 4 KiB to 1 MiB chosen at creation), directories, attributes, hard
  links to files, rename; handles with rights that only shrink.
- Transactions as the primitive, optimistic, serialisable on what they
  read and wrote; `Atomic` or `Durable`.
- The checkpoint protocol and the two rings of 64 root records; opening
  after a power cut with nothing replayed; the reuse delay of three
  checkpoints.
- History: every checkpoint that changed the volume is a commit; `open_at`,
  pins, `drop_commit` with the dead-list rule, retention tiers, `versions`,
  `diff`, usage; history is given up before a write is refused.
- The format version, the three kinds of feature flag, the `EXPERIMENTAL`
  flag; read-only opening that writes nothing.
- `check` (every invariant of the format note), `scrub`, `export`; the host
  tool `nacre-fs` (mkfs, info, check, scrub, ls, cat, export, tar, and
  `rollback`, which alone may open an existing pool for writing).
- Devices: in memory; in a file; and one that logs every request, fails on
  demand, and whose log rebuilds every disk a power cut could leave.

**Not built, and left where this note has it**: encryption and `purge`
(the format keeps their fields zero), two metadata copies, mirrors, repair,
segment moves, branches, quotas, the salvage tool (F2); the service, the
caches and mapping (F3, FM); `restore` and hole punching as operations; a
`diff` scoped to a directory.

**How it was tested** (format note, section 11). The model-based tests
compare the store with the model after every step and every kept commit at
every checkpoint. The power-cut tests take five scenarios and forty random
ones, and for every prefix of the request log build the disks a cut could
leave; each must open, pass the checker, equal the model at the last
acknowledged checkpoint or the one in the making, and take further writes
with a second cut during them. Run once without bounds: 2,919 moments of
power loss (and those of formatting), 394,750 disks from the first cut and
319,318 from the second, none failing, in 25 minutes of processor time.
`cargo host-test` runs a bounded part (about 29,000 disks). The damage
tests change every kind of block; the fuzz target does the same with hash
comparison switched off. Mutations of the store (no flush before the root
record, none after it, no reuse delay) are caught by these tests.

**What the tests found in the code**, all fixed: an aborted `create`
advanced the object counter in memory and not on disk; change stamps
carried the sequence number of the operation's moment, not of the commit's
checkpoint; a power cut while formatting over an older pool could leave
that pool opening at an older root; removing a large file on a nearly full
pool was refused (the space estimate counted file data as tree nodes); a
pool whose free space was in pieces shorter than a chunk failed at the
checkpoint instead of refusing or reclaiming at the commit; and, before
any test ran, a merge of interior nodes that left a wrong separator.

**Measured** (in memory, one core of an Apple M4, release build, other
work running; not a gate): 23,000 to 57,000 small-file creates a second
when a checkpoint covers a thousand, with 2.2 bytes written for each byte
of content; 1,200 to 3,000 a second when each is durable, which writes 172
KiB for a 1 KiB file (five volume nodes, five pool-tree nodes and two root
blocks at every checkpoint: the cost of a checkpoint is the thing to
reduce, and an intent log is the note's answer in F6); 320 to 750 MiB/s
writing a large file in order at 1.00 bytes written for each byte, and 410
to 790 MiB/s reading it back verified; a 4 KiB overwrite of a 128 KiB
chunk writes the chunk again, 33 bytes for each byte. The checker walks
every kept commit in full, which took 9 to 140 seconds on that pool of
thousands of commits; it must become incremental before pools are large.

**Where F1 departs from this note** (format note, section 12, has each
with its reason): a root slot is a 4 KiB block; `restore` cannot share old
chunks; two transactions that write one file conflict; `link` refuses to
add rights; the block device is a synchronous trait, not a request state
machine (section 22), in F1; the free tables are read whole at opening
and the checker is linear in commits times tree; formatting destroys the
labels before the rings; free space is admitted by runs as well as blocks.
As first built a writable open stepped back to an older root as a
read-only one does; by the owner's decision (12o.1) it now refuses unless
told to go on (5.5).

**Next: F3, then F2** (owner, 12o.3), after the hostile read of this
note and of the format note that F0 asks for
(`docs/review-filesystem-f3.md`). The owner's other answers of 12o: a
writable open refuses an older root (done, above), and the cost of a
durable small create is accepted for F2 and F3.

## 25. Sources

**[read]**: fetched and read for this note, 2026-12-15 or 16; the entry
says how much. **[memory]**: not read for this note.

- [R1] OpenZFS, `zfsprops(7)`: checksum and encryption properties.
  https://openzfs.github.io/openzfs-docs/man/master/7/zfsprops.7.html
  **[read: those properties]**
- [R2] Btrfs documentation, "Status".
  https://btrfs.readthedocs.io/en/latest/Status.html **[read: the table
  rows quoted]**
- [R3] bcachefs, "Encryption". https://bcachefs.org/Encryption/ **[read]**
- [R4] Reports of bcachefs's removal from Linux 6.18: LWN,
  https://lwn.net/Articles/1040120 ; The Register,
  https://www.theregister.com/2025/09/25/bcachefs_dkms_modules/ **[read:
  search summaries only, not the articles]**
- [R5] Apple, "About Apple File System" and the APFS guide's feature
  page. **[read: search summaries only]**
- [R6] A. Leventhal, "APFS in Detail: Data Integrity", 2016.
  https://ahl.dtrace.org/2016/06/19/apfs-part5/ **[read]**. It describes
  APFS as of 2016; whether data checksums were added since is
  **(unverified)**.
- [R7] Fuchsia RFC-0136, "Fxfs".
  https://fuchsia.dev/docs/contribute/governance/rfcs/0136_fxfs **[read]**
- [R8] Fuchsia RFC-0157, "Fxfs encryption and multi-volume support".
  https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0157_fxfs_encryption_and_multi_volume_support
  **[read]**. Both RFCs are design notes; what Fxfs does today is
  **(unverified)**.
- [R9] DragonFly BSD, HAMMER2 `DESIGN`.
  https://raw.githubusercontent.com/DragonFlyBSD/DragonFlyBSD/master/sys/vfs/hammer2/DESIGN
  **[read]**
- [R10] C. Lee et al., "F2FS: A New File System for Flash Storage",
  FAST 2015. https://www.usenix.org/conference/fast15/technical-sessions/presentation/lee
  **[read: abstract]**
- [R11] Linux kernel documentation, "XFS Online Fsck Design".
  https://www.kernel.org/doc/html/latest/filesystems/xfs/xfs-online-fsck-design.html
  **[read: the first 100,000 characters of 255,000]**
- [R12] W. Jannen et al., "BetrFS: A Right-Optimized Write-Optimized
  File System", FAST 2015.
  https://www.usenix.org/conference/fast15/technical-sessions/presentation/jannen
  **[read: abstract]**
- [R13] restic, "References" (design and threat model).
  https://restic.readthedocs.io/en/stable/100_references.html **[read]**
- [R14] DoltHub, "Prolly Trees".
  https://www.dolthub.com/docs/architecture/storage-engine/prolly-tree
  **[read]**
- [R15] WebAssembly, `wasi-filesystem` README.
  https://github.com/WebAssembly/wasi-filesystem/blob/main/README.md
  **[read: the README, not `path-resolution.md`]**
- [R16] R. Watson et al., "Capsicum: Practical Capabilities for UNIX",
  USENIX Security 2010.
  https://www.usenix.org/conference/usenixsecurity10/capsicum-practical-capabilities-unix
  **[read: title page only; the content is from memory]**
- [R17] Genode release notes 23.05 (CBE replaced by "tresor"; File
  Vault). https://genode.org/documentation/release-notes/23.05 **[read]**.
  Genode's file-system session interface: **[memory]**.
- [R18] S. Amani et al., "Cogent: Verifying High-Assurance File System
  Implementations", ASPLOS 2016.
  https://trustworthy.systems/publications/nictaabstracts/Amani_HCRCOBNLSTKMKH_16.abstract
  **[read: abstract]**
- [R19] T. Pillai et al., "All File Systems Are Not Created Equal: On the
  Complexity of Crafting Crash-Consistent Applications", OSDI 2014.
  https://www.usenix.org/conference/osdi14/technical-sessions/presentation/pillai
  **[read: abstract]**
- [R20] J. Mohan et al., "Finding Crash-Consistency Bugs with Bounded
  Black-Box Crash Testing", OSDI 2018.
  https://www.usenix.org/conference/osdi18/presentation/mohan **[read:
  abstract]**
- [R21] A. Rebello et al., "Can Applications Recover from fsync
  Failures?", USENIX ATC 2020.
  https://www.usenix.org/conference/atc20/presentation/rebello **[read:
  abstract]**
- [R22] L. Bairavasundaram et al., "An Analysis of Data Corruption in the
  Storage Stack", FAST 2008.
  https://www.usenix.org/conference/fast-08/analysis-data-corruption-storage-stack
  **[read: abstract]**
- [R23] A. Ganesan et al., "Redundancy Does Not Imply Fault Tolerance",
  FAST 2017.
  https://www.usenix.org/conference/fast17/technical-sessions/presentation/ganesan
  **[read: abstract]**
- [R24] Y. Won et al., "Barrier-Enabled IO Stack for Flash Storage",
  FAST 2018. https://www.usenix.org/conference/fast18/presentation/won
  **[read: abstract]**
- [R25] J. Yang et al., "Don't Stack Your Log On My Log", INFLOW 2014.
  https://www.usenix.org/conference/inflow14/workshop-program/presentation/yang
  **[read: abstract]**
- [R26] LWN, "Atomic writes without tearing" (LSFMM+BPF 2024).
  https://lwn.net/Articles/974578/ **[read]**. In which kernel release it
  merged, and how it maps to NVMe's atomic-write fields, is
  **(unverified)**.
- [R27] H. Sigurbjarnarson et al., "Push-Button Verification of File
  Systems via Crash Refinement", OSDI 2016.
  https://www.usenix.org/conference/osdi16/technical-sessions/presentation/sigurbjarnarson
  **[read: abstract]**
- [R28] T. Hance et al., "Storage Systems are Distributed Systems (So
  Verify Them That Way!)", OSDI 2020.
  https://www.usenix.org/conference/osdi20/presentation/hance **[read:
  abstract]**. The proof effort is **(unverified)**.
- [R29] H. LeBlanc et al., "SquirrelFS: using the Rust compiler to check
  file-system crash consistency", OSDI 2024.
  https://www.usenix.org/conference/osdi24/presentation/leblanc **[read:
  abstract]**
- [R30] J. Bornholt et al., "Using lightweight formal methods to validate
  a key-value storage node in Amazon S3", SOSP 2021.
  https://www.amazon.science/publications/using-lightweight-formal-methods-to-validate-a-key-value-storage-node-in-amazon-s3
  **[read: abstract page]**. That the node is written in Rust is
  **[memory]**.
- [R31] OASIS virtio specification, block device description.
  https://raw.githubusercontent.com/oasis-tcs/virtio-spec/master/device-types/blk/description.tex
  **[read]**. This is the working draft, which has an `FUA` request
  flag; whether the published 1.3 text has it is **(unverified)**: the
  1.3 page was too long to reach that section.
- [R32] Zoned Storage, "NVMe Zoned Namespaces".
  https://zonedstorage.io/docs/introduction/zns **[read]**
- [R33] OpenZFS, `zfs-load-key(8)`, section "Encryption".
  https://openzfs.github.io/openzfs-docs/man/master/8/zfs-load-key.8.html
  **[read]**
- [R34] Linux kernel documentation, "Filesystem-level encryption
  (fscrypt)". https://docs.kernel.org/filesystems/fscrypt.html **[read:
  threat model, modes, key hierarchy]**
- [R35] Crotty, Leis and Pavlo, "Are You Sure You Want to Use MMAP in
  Your Database Management System?", CIDR 2022.
  https://db.cs.cmu.edu/papers/2022/cidr2022-p13-crotty.pdf **[read:
  the whole paper, 2026-12-16]**
- [R36] Fuchsia, Zircon system calls `zx_pager_create`,
  `zx_pager_create_vmo`, `zx_pager_op_range`.
  https://fuchsia.dev/reference/syscalls/pager_create_vmo **[read:
  those three pages, through a summarising fetch]**
- [R37] Fuchsia RFC-0226, "Zircon Pager Writeback".
  https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0226_zircon_pager_writeback
  **[read: through a summarising fetch; the quotations are as it gave
  them]**. The Fxfs concepts page tried for its own account of paging
  returned 404.
- [R38] Genode Foundations 23.05, "Core - the root of the component
  tree": region maps and managed dataspaces.
  https://genode.org/documentation/genode-foundations/23.05/architecture/Core_-_the_root_of_the_component_tree.html
  **[read: that part, through a summarising fetch]**
- [R39] Linux man-pages, `mmap(2)`.
  https://man7.org/linux/man-pages/man2/mmap.2.html **[read: shared and
  private mappings, `SIGBUS`, the partial last page]**
- [R40] Btrfs direct I/O and checksums: LWN and linux-btrfs list
  threads, 2021 to 2025 (for example https://lwn.net/Articles/1042845).
  **[search summaries only]**
- [R41] Park, Kelly and Shen, "Failure-Atomic msync(): A Simple and
  Efficient Mechanism for Preserving the Integrity of Durable Data",
  EuroSys 2013. https://www.cs.rochester.edu/~kshen/papers/eurosys2013.pdf
  **[search summary of the abstract only]**; Verma et al., FAST 2015,
  is the file-system follow-up, cited from [R35]'s related work.
- [R42] Mach external pagers: Young et al., "The Duality of Memory and
  Communication in the Implementation of a Multiprocessor Operating
  System", SOSP 1987; GNU Mach and Hurd documentation of the external
  pager mechanism. **[search summaries only; the Hurd page refused the
  fetch]**

Not read for this note:

- [M1] ZFS's design: Bonwick and Moore, "ZFS: The Last Word in File
  Systems"; Zhang et al., "End-to-end Data Integrity for File Systems: A
  ZFS Case Study", FAST 2010 (its conference page was fetched and has no
  abstract); dead lists; block cloning in OpenZFS 2.2; the absence of
  block-pointer rewrite.
- [M2] Rodeh, Bacik and Mason, "BTRFS: The Linux B-Tree Filesystem", ACM
  TOS 2013.
- [M3] bcachefs, "Principles of Operation". The architecture page tried
  returned 404.
- [M4] Hitz, Lau and Malcolm, "File System Design for an NFS File Server
  Appliance", USENIX 1994; Edwards et al., "FlexVol", USENIX ATC 2008.
- [M5] Rosenblum and Ousterhout, "The Design and Implementation of a
  Log-Structured File System", SOSP 1991; the body of the F2FS paper.
- [M6] git's object model and pack files; Perkeep; BorgBackup; Kopia;
  casync; IPFS; Iroh.
- [M7] Tux3; NILFS2; HAMMER (version 1).
- [M8] CloudABI.
- [M9] Fuchsia's component framework and `fuchsia.io`.
- [M10] Pike et al., "The Use of Name Spaces in Plan 9", 1992.
- [M11] Wei et al., "Reliably Erasing Data from Flash-Based Solid State
  Drives", FAST 2011 (the conference page was fetched; it has no
  abstract).
- [M12] Chen et al., "Using Crash Hoare Logic for Certifying the FSCQ
  File System", SOSP 2015 (the PDF was fetched and could not be decoded).
- [M13] Intel's 2022 announcement that it was winding down Optane.
- [M14] The NVMe base and ZNS specifications; the UEFI specification's
  requirement that the system partition be FAT.
- [M15] Zheng et al., "Understanding the Robustness of SSDs under Power
  Fault", FAST 2013.
- [M16] Attacks on content-defined chunking in encrypted backup tools
  (IACR ePrint 2025/532 was tried and refused the fetch; restic's
  threat-model page [R13] refers to such a paper).
- [M17] The BLAKE3 specification and its Rust crate; XChaCha20
  (`draft-irtf-cfrg-xchacha`); Argon2 (RFC 9106).
- [M18] The Linux page cache, dirty-page write-back and throttling, and
  stable pages during write-back; FreeBSD's VM objects and vnode pager;
  sampling page use by unmapping on hardware without reference bits.
- [M19] L4's map, grant and flush and its user-level pagers (Liedtke,
  "On µ-Kernel Construction", SOSP 1995); seL4's fault endpoints and
  the absence of paging in its kernel.
- [M20] ZFS on Linux keeping mapped file pages in both the page cache
  and its own cache; APFS's use of the kernel's unified cache.

Not researched at all, and so not relied on: seL4-based file systems
other than Cogent's; Redox's file system and how Redox maps files;
XNU's pager for APFS; what a fault costs on Zircon or seL4 in
microseconds; recent work on B-tree
concurrency; current consumer-drive behaviour on flush and on duplicate
blocks.

## 26. Decisions, and questions for the owner

### 26.1 Decisions (owner, 2026-12-16)

Recorded in `docs/review-2026-12-15.md` 12k. The five questions of the
first revision, with what was recommended and what was decided:

| | Question | Recommended | Decided | Where it is in this note |
|---|---|---|---|---|
| 1 | Is history on by default? | Yes: every checkpoint kept, thinned by policy, a volume may opt out | **As recommended** | Section 6, D8 |
| 2 | How much does erasing one file matter? | A key per object and `purge`, built in F2, with section 7's limits accepted as written | **As recommended** | Section 7, D10; stage F2 |
| 3 | What is encrypted, and what unlocks it at boot? | The system volume clear and verified against the signed manifest; data volumes encrypted, unlocked after boot by passphrase | **As recommended.** The encryption sections still need a qualified reader | Sections 9, 17.1 |
| 4 | Mapped files | Read-only maps of a fixed version and private copies; a pager later for large read-only maps; no coherent shared writable mapping | **Against the recommendation: full `mmap` semantics**, shared writable mappings coherent with file writes | Section 12.4, D15 revised, D19, D20; statement 6 of 10.2; stages FM1 to FM3 and kernel M1 to M3 |
| 5 | When may it hold real data? | Only after all eight conditions of section 23 | **Against the recommendation: "when it seems to work".** The risk is stated in section 23 and stays there | Section 23: the decision, the risk, the safety net, the conditions as a checklist |

Where this note and a later decision differ, the decision wins and the
note is revised.

### 26.2 Questions left

Three, each with a recommendation. None blocks stages F1 to F3.

1. **When are mapped writes written back?**
   (a) At any checkpoint, as POSIX allows, with `MSYNC` to force and
   make atomic, and `HOLD` as an option per map (12.4.7).
   (b) Only at `MSYNC` and at unmapping: every shared writable map is a
   `HOLD` map. The file on disk is always the state of the last
   `MSYNC`; statement 6 of 10.2 becomes one line. A program that never
   calls `msync` loses its stores at a crash, and dirty pages must be
   reserved for every such map.
   **Recommend (a)**, since the decision was for full semantics and
   unported software expects it; build `HOLD` in FM3 and steer new
   programs to it.

2. **Where does the kernel work for mapping go in the kernel's order?**
   (a) Now, beside the queue and the drivers.
   (b) After F3 runs with eager maps: then the pager note
   (`docs/pager.md`), its acceptance, kernel M1, and FM1. M2 and
   FM2 follow only when M1 has been measured on a real machine.
   (c) Not until locking resumes (12a.5), because of the three
   exclusive holds a fault (12.4.12).
   **Recommend (b).** It keeps F1 as the test of the whole idea,
   writes the pager note against a cache that exists, and puts a
   measurement between the cheap half (read-only and private maps) and
   the half with the risks.

3. **How long may a thread wait for a pager, by default?**
   (a) A finite default in the `user` library (proposed 10 s), after
   which the fault fails with `PAGER_TIMEOUT`; a program may ask for
   longer, or for ever, by name.
   (b) For ever by default, as every other system does; a program may
   ask for a bound.
   **Recommend (a).** A hung file service or a pulled device then
   becomes an error a program can handle, which is what the rest of
   the design gives every other request; the cost is that a program on
   a very slow device may be failed while the device is only slow.

## 27. Acceptance

**Accepted by the owner, 2026-12-18.** The whole note, including the
encryption sections and section 12.4. `docs/pager.md` is accepted the
same day. This commit does not build them.

The readiness review below is what the text said before that. The
hostile-read requirement it mentions is withdrawn (12x, 2026-12-18).

The first revision was written in one
sitting by one author. This second revision (2026-12-16) records the
owner's decisions, redesigns mapped files and rewrites section 23; it
was written by one author on the day of the decisions and nobody else
has read it. The owner's answers decide the note's questions. They do
not by themselves accept the note.

- What is done: the requirements from Nacre's own notes; a survey with
  sources and with what was not read marked; twenty decisions with
  options, costs and what would change each; the crash contract; the
  threat model; a staged plan whose first three stages need no kernel
  change.
- **New in this revision and read by nobody:** section 12.4 whole;
  statement 6 of 10.2; section 13's table; section 23; the corrections
  to 4.2 and 17.4 for `docs/iommu.md` as built and to section 2 for
  `docs/queue.md` as revised.
- Where to push first:
  1. Section 6.4, the dead-list rule, with branches and with retention
     dropping several commits at once. It is stated, not proven.
  2. Section 9.1: the nonce construction, and whether a hash tree under a
     MAC at the root is as strong as claimed when the pool tree (free
     space, segments, the key table) is authenticated only by the pool
     key.
  3. Section 10.3: whether "items that commute do not conflict" can be
     made precise for file size and link counts.
  4. Section 7 and D10: the key table's place outside history, and
     whether `purge` interacts badly with stepping back to an older root
     (section 5.5).
  5. Section 13: whether a fixed cache budget is workable for the
     self-hosting goal, now that mapped pages come out of it too.
  6. Section 17.4: keeping root grants alive across a file-service
     restart depends on endpoint behaviour in `docs/ipc.md` 4.16 that
     was read, not tried.
  7. Section 12.4.6: "the head moves, not the version". Whether any
     order of a write fault, a write-back pass, an eviction and a
     second mapper can leave a `VERSION` map on a page that changes, or
     a `SHARED` map on a page that is no longer the head.
  8. Section 12.4.4: whether a region can be torn down from all four
     directions (the client, the pager's budget, the endpoint, a
     domain's end) within the holds of `docs/realtime.md` section 7,
     and whether one record on two objects' rings fits
     `docs/limits.md` 4.2 as built. This was reasoned from the notes,
     not from `mapping.rs`.
  9. Section 12.4.12, item 1: whether a reservation's admission test
     (`docs/realtime.md` 8) survives tens of thousands of exclusive
     holds a second from one program's faults.
- Written since: the format note (`docs/filesystem-format.md`, stage
  F0), accepted with this note on 2026-12-18. The pager note is
  `docs/pager.md`, accepted the same day. Kernel stage M1 is not started
  by that acceptance.
- Read hostilely on 2026-12-16, before stage F3:
  `docs/review-filesystem-f3.md`. Its findings are not yet worked into
  this note.
- Many claims about other systems rest on abstracts, search summaries
  or memory (section 25). None of them carries a decision alone, but a
  reader who knows ZFS's dead lists, Btrfs's chunk layer or Zircon's
  pager well should check that they are described fairly.
- Recommendation, as it stood: the hostile-read requirement is withdrawn (12x). Accept sections
  4, 5, 6, 8, 10 and 22 with stage F1. Hold the encryption sections
  (7, 9) until someone qualified has read them (12k.3), and hold
  section 12.4 until the pager note exists: F1 to F3 do not wait for
  either. The owner accepted the whole note on 2026-12-18, including
  the sections this recommendation held.
