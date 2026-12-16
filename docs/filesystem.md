# The file system: a versioned, verified, capability-named store

Status: **proposal**, 2026-12-16. Nothing here is built. It is not accepted:
`CONTRIBUTING.md` requires a calendar day and a hostile read by someone who
did not write it (section 27).

Owner's brief: "I want to build something that is devoid from history. Using
all modern designs and capabilities. Maybe that includes version tracking,
etc." So this note does not start from POSIX, ext4, FAT or NTFS. It starts
from what storage devices, workloads and security need now, and from what
Nacre is: a capability microkernel for real machines, drivers in user space
only, the `user` library as the stable interface
(`docs/review-2026-12-15.md` 12a, 12b).

How to read it:

- Every design statement is a proposal. Each decision is a block marked
  **D1** to **D18** with the options, the choice, its cost, and what would
  change the choice.
- Numbers marked *estimate* are derived, not measured. Every number in
  section 21 is a target.
- Facts about other systems carry a source in section 25. A source marked
  **[read]** was fetched and read on 2026-12-15 or 16 (often only its
  abstract or one page; the entry says which). A source marked **[memory]**
  was not read for this note and the claim is from memory; treat it as
  **(unverified)**.
- Statements about this kernel were checked against `master` at `6015293`
  (ABI 3.2) by reading the notes named, not the code.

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
10. **It does not hold real data until it has earned it.** A fresh file
    system is far more likely to lose data than ZFS or ext4. Section 23
    lists what must be true first: a frozen, versioned format, a separate
    read-only salvage tool, exhaustive crash testing, power-cut tests on
    real devices, and months of use beside a copy on a mature system.

## 2. What Nacre requires of it

From the kernel's notes. These shape the design more than any other file
system does.

| Fact | Source | Consequence here |
|---|---|---|
| No ambient authority: no users, no root, no global namespace | `ARCHITECTURE.md` 2, 6 | No owner, group or mode bits in the core. Access is holding a handle |
| Drivers are user programs; DMA only behind an IOMMU or as named trusted-DMA devices | 12a.10, `docs/iommu.md`, `docs/devices.md` 5 | A block service per controller. The file service never holds a device |
| Bulk data moves in shared rings and buffer pools; the kernel does not read payloads | `ARCHITECTURE.md` 9, `docs/ipc.md` 4.8 | The file protocol and the block protocol are ring protocols |
| Shared memory is hostile: copy out, then validate | `docs/ipc.md` 4.8 | The service reads a client's buffer exactly once, into private memory, before hashing |
| The client pays for a session's memory | `docs/ipc.md` 4.9, 4.14 | Buffer pools and mapped file memory come from the client's budget |
| Every page is paid for by one budget; no overcommit, no swap, no demand paging; mapping is eager | `ARCHITECTURE.md` 7, `docs/limits.md` 3 | Caches have fixed budgets. Memory-mapped files are not what they are on Linux (section 12.4) |
| A page fault is delivered to a fault endpoint, not served by the kernel | `ARCHITECTURE.md` 7 | Paging a file in on demand needs a user-level pager |
| The kernel queue batches kernel operations; it carries no payload | `docs/queue.md` 1, 20 | Both services use it to batch `SIGNAL`, `INTERRUPT_ACK` and `TIMEOUT` in one `ENTER`. Data stays on rings |
| The generator refuses when unseeded; the wall clock may be absent, may step, and "confirmed" is weak | `docs/entropy-and-time.md` 6, 7; 12f, 12g.5 | No key or nonce from weak bytes. Ordering never uses the wall clock |
| Trust groups; caches and timing between groups are not promised closed | `docs/speculation.md`, `ARCHITECTURE.md` 3 | A shared file cache is a timing channel between clients. Stated, not solved (section 18) |
| CPU time is a reservation; a shared server needs budgets and donation before it takes untrusted callers | 12a.6, `docs/realtime.md` | File I/O carries no real-time promise. Per-session throttling is the service's job |
| First goal: a self-hosting slice on one PC and one Arm board, signed boot from disk | 12b.1 | Boot from the store is a stage of the plan (section 17) |
| UEFI boots from a FAT partition | `ARCHITECTURE.md` 12 | The ESP stays FAT. It holds the boot image and nothing else |

A correction to the brief this note was written from: `docs/queue.md` is the
queue for *kernel operations*. Its section 1 says it "carries no payload
data (rings do)". The I/O interface of a file service and a block driver is
the ring protocol of `docs/ipc.md` 4.8; the kernel queue is what makes their
wake-ups and interrupt acknowledgements cheap.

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
| **Block service** (one per controller) | The device's registers, interrupt and DMA space | Availability only. Not integrity (the hash tree catches it). Not secrecy on encrypted volumes. *Unless* its device is trusted-DMA: then it is in the trusted base (`docs/devices.md` 5), and the mark is passed up in `INFO` |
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
memory is allocated from the file service's budget and the block service maps
it for DMA (`DMA_MAP`, `docs/iommu.md` 4), so the device reads and writes the
shared pool directly and the block service copies nothing.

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
| Trusted-DMA mark; interrupt-isolation mark | The weaker-isolation marks must reach the holder (12e.3) |

Requests:

| Request | Meaning |
|---|---|
| `READ (block, count, buffer)` | |
| `WRITE (block, count, buffer, FUA?)` | With `FUA`, durable when it completes |
| `FLUSH` | Every write that **completed before this request was submitted** is durable when it completes |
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

A **pointer** is about 88 bytes (the format note fixes it):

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
never the one being overwritten. The **pool tree** holds the pool-wide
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
previous one is tried, and so on.

**A freed block is not reused until the checkpoint that freed it is
durable, plus a reuse delay** (default 3 checkpoints), so that the last
few roots stay whole even on a device that flushed late.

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
*Would change it:* the owner preferring history only on request
(question 1).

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
- `restore` is a transaction that copies items from an old commit into
  the head. It shares the old chunks; nothing is rewritten.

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
| `remove` (a name) | Removes the entry from the head. The object goes when no entry and no open handle is left | Free space now, or make the data unreadable: every kept commit still holds it, readable by a holder of `HISTORY` |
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
would change, and every pin and stored commit id with them. *Would
change it:* the owner judging single-file erase not worth the table
(question 2).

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

These five statements are the whole contract.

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
| `MAP` | Get file content as a memory object (section 12.4); `EXECUTE` to map it executable |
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
`DIFF`, `WATCH`, `PIN`, `MAP`, `SYNC` (wait until a given commit is
durable). `ADMIN` requests: policy, quota, `PURGE`, `SCRUB`, `USAGE`.

### 12.3 Limits a client can cost the service

A session's memory is the client's. What the service keeps per session
(the handle table, open transactions, pending completions) is charged to
the budget the client moved at open, and bounded by sizes agreed then; a
request beyond them answers `FULL`. A client dying removes its session's
memory under the service, which the ring library's guarded copies already
handle (`docs/ipc.md` 4.15).

### 12.4 Memory-mapped files, and what they cost a microkernel

On Linux a mapped file is the page cache: a fault brings a page in, the
kernel tracks dirty pages and writes them back, and every process mapping
the file shares the pages. Each part of that is hard here:

| Linux gives | Here |
|---|---|
| Fault a page in on first touch | The kernel does not page. A fault goes to a fault endpoint; a user-level pager must ask the file service, map the page and resume the thread: several switches where Linux takes one trap |
| No memory used until touched | No overcommit: a mapping is paid for in full when made |
| The kernel knows which pages were written | No dirty bits are offered to user space. The service cannot tell what changed in memory it shares |
| Writes reach the file eventually, in no defined order | That is the opposite of section 10 |
| Shrinking a mapped file kills readers with a signal | Revocation unmaps; the reader takes a fault |
| The server and client share pages | Shared memory is hostile: the service cannot trust a page a client can write |

**D15 (mapping).** *Options:* (a) no mapping; (b) read-only maps of a
fixed version, plus private copies with explicit write-back; (c) a
user-level pager giving on-demand, writable, shared mappings. *Choice:*
(b).

- `MAP (handle at a commit, range)` gives a read-only memory object
  holding that range of that version. The content can never change, so
  every program mapping the same version shares the same pages, already
  verified and decrypted. This is how programs and libraries are loaded,
  with no copy.
- A program that wants to change a file in memory maps a private copy
  (it pays for the pages), changes it, and sends the changed ranges back
  in a transaction. That is `msync` made explicit and atomic.
- Coherent, writable, shared file mappings are **not offered**. Software
  built on them (LMDB-style databases) does not run unchanged.

*Cost:* the whole mapped range is paid for at once, so programs map
windows, not multi-gigabyte files. *Would change it:* the self-hosting
goal needing demand-paged binaries larger than memory allows. Then a
pager is built in the `user` library on the fault endpoint, for read-only
maps first; it needs no kernel change.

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
| A session's rings, pools, handle table, open transactions | The client (the budget moved at open) |
| A private mapping | The client |
| A shared read-only mapping of a fixed version | The data cache, while any client maps it |
| The metadata cache (tree nodes) and the data cache | **The file service's own budget, fixed by the manifest** |
| Buffers shared with the block service | The file service |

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
both. *Would change it:* the kernel gaining a way to lend memory that
can be taken back.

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
| `mmap`, read-only or private | `MAP` |
| `mmap`, shared and writable | A private copy written back at `msync` and `munmap`: **not coherent between processes**. Programs that need it need porting |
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
  unlocked after boot (question 3).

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
| **Block service** | The file service sees its ring peer die. Its own state is intact, and it still holds every write not covered by a completed flush, so when the supervisor gives it a new session it re-sends them. Clients see a pause |
| **File service** | Its clients' sessions die: handles `GONE`, mappings unmapped. The supervisor restarts it; it opens the pool as after a crash. Commits not yet durable are lost, which is statement 3 of section 10.2. The endpoints behind the manifest's root grants are kept by the supervisor and handed to the new instance, so a program's first handles still work and its library reopens from them. Derived and exported grants are gone |
| **Key service** | Unlocked volumes stay unlocked; nothing new can be unlocked until it returns |
| **A client** | Its session and open transactions are dropped. Nothing else notices |

## 18. Threat model and failure modes

Attackers follow `ARCHITECTURE.md` section 3.

| Attacker | Must hold | Not promised |
|---|---|---|
| **A program with some handles**, sending any bytes on its ring and changing its buffers at any time | It reads and writes only what its grants allow; it cannot leave its subtree; it cannot change or hide history without `ADMIN`; it cannot make the service use memory beyond what it paid for; a malformed request is an error, not a crash (the protocol decoder is fuzzed) | Availability of the service to others under a flood (throttled, not guaranteed). Timing: it can learn whether a block was in the shared cache, and so something of what others read |
| **A block service or device** that returns wrong data, drops or reorders writes, or replays old blocks | Every wrong, missing or stale block is detected. Encrypted volumes stay secret from it | Availability. A device that lies about flush can lose recent commits; it cannot make the pool silently wrong. A trusted-DMA driver can read all memory and nothing holds |
| **Someone with the disk** (theft, a copy) | Encrypted, locked volumes are secret but for section 9.3's leaks. Tampering is detected at unlock and on read | Replacing the disk with an older copy of itself. A changed boot image, until boot is signed. Anything about a clear volume |
| **A crafted pool on removable media** | The parser bounds every length, count and depth before use; cycles and absurd sizes are errors. A fault stays in that pool's service instance | That the instance stays up |
| **The owner's mistake, or a program gone bad with `WRITE`** | Earlier versions stay readable for as long as retention keeps them | Anything past retention, or if the program held `ADMIN` |

Failure modes, with what happens:

| Failure | Result |
|---|---|
| Power loss at any instant | Section 10.2 |
| A bad sector, bit rot, a misdirected or dropped write | Detected by hash; repaired from the other copy if there is one; else `CORRUPT` for that range and those versions |
| A device that acknowledges a flush it did not do | Recovery steps back up to the reuse delay; beyond that, loss, detected |
| Device full | Unpinned history is dropped first; then writes fail with `NO_SPACE`; removal still works (the reserve) |
| Memory corruption | **Not detected** if it happens before hashing |
| The generator not seeded | Encrypted volumes are read-only |
| The clock absent or wrong | Order unaffected; times derived later or marked unknown |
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
- Coherent shared writable mappings; swap files; files as kernel paging
  store.
- Real-time I/O: no latency bound is promised on any file request. A
  thread with a reservation loads what it needs before its deadline
  starts.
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
is a state machine. It is given completions (`this read returned these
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

## 23. Difficulty and risk

Plainly:

- **A new file system loses data.** Btrfs is about fifteen years old and
  still marks features unstable [R2]. bcachefs had a decade of full-time
  work by its author and was removed from the mainline kernel in 2025
  [R4]. Fuchsia's own note on Fxfs said "there is some way to go" [R7].
  ZFS had a team and years before it was trusted [M1]. One person, part
  of whose time goes to a kernel, should expect to take longer and must
  assume the first versions eat data.
- **What makes this attempt more plausible than it sounds:** no log
  replay, no reference counts, no parity, no dedup, no in-place update,
  one tree format, one writer thread at first; a core that can be driven
  through every crash state on a laptop; a model to compare against. It
  is deliberately less than ZFS.
- **Where it is most likely to go wrong:**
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
  7. *Performance*: two service hops, a fixed cache and no demand paging
     may make it too slow for the self-hosting goal, however correct.

**Before it holds any data the owner cares about**, all of these:

1. The on-disk format is written down in its own note, frozen, with a
   version and feature flags of three kinds: a reader that does not know
   a flag may still write, may only read, or must refuse.
2. A **read-only mode**, and a **salvage tool** written against the
   format note and not against the core's code, that copies files and
   their versions out of a damaged pool to another file system. The
   second implementation is also a check on the note.
3. An **offline checker** that walks every kept root, verifies every
   hash, and rebuilds the free-space table from reachability.
4. The crash harness of section 22 exhaustive to four operations and
   clean; fuzzers clean for a stated time (proposed: 30 CPU-days with no
   new finding).
5. **Power-cut tests on real devices**: a relay cutting power during
   writes, at least a thousand cuts on each kind of device used (an NVMe
   drive, a SATA SSD, an SD card), no loss beyond section 10.2.
6. A hostile read of the format and of the cryptography by people who
   did not write them.
7. Three months of daily use with every volume also copied to a mature
   file system, and a tool that compares the two.
8. An export to a plain archive, so data can always leave.

Until then the root record carries an `EXPERIMENTAL` flag and every tool
says so when it opens a pool.

## 24. Build plan

Sizes are lines of Rust without tests, *estimates*; tests are expected
to be as large again. Stages F1 and F2 need **no kernel change**, no
driver and no QEMU.

| Stage | What | Size | Needs |
|---|---|---|---|
| **F0** | This note accepted. The format note. The reference model | 500 | A hostile reader |
| **F1** | Crate `fs`: one device, one clear volume, files and directories, attributes, transactions, the checkpoint protocol, history, retention, pins, `open_at`, `diff`, hash verification. An in-memory block device with crash and fault injection; a file-backed one. A host tool to make, inspect and check images. The crash harness, the oracles, the fuzzers | 6,000 to 9,000 | Nothing but the host |
| **F2** | Two metadata copies, mirrors, scrub and repair, segment moves. Encryption, the key table, `purge`, locking. Branches. Quotas and the reserve. The salvage tool | 5,000 to 7,000 | The cryptography review before its keys matter |
| **F3** | The file service on the real kernel: sessions on rings, handles, grants, export and revoke, the caches; the `user` library's file interface. Runs against a **RAM block service** (a memory object), so it needs no driver and no IOMMU | 3,000 to 5,000 | Rings and sessions as `docs/ipc.md` specifies; the kernel queue helps, and is not required |
| **F4** | The block protocol; the virtio-blk-pci block service; the GPT library; the storage manager | 2,000 to 3,000 | DMA: `docs/iommu.md` (VT-d), or a trusted-DMA device named at boot for a machine without an IOMMU |
| **F5** | Boot from it: the boot set in the image, the manifest naming a commit, the system volume, two pins and fallback, the ESP writer | 1,500 to 3,000 | Signed boot for the guarantee to mean anything |
| **F6** | By measurement only: threads, an intent log, compression, discard tuning, an NVMe block service, removable media, the pager, the POSIX layer | open | Numbers from F4 |

F1 is the test of the whole idea. If the crash harness cannot be made
exhaustive and clean on F1, stop and rethink before F2.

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

Not researched at all, and so not relied on: seL4-based file systems
other than Cogent's; Redox's file system; recent work on B-tree
concurrency; current consumer-drive behaviour on flush and on duplicate
blocks.

## 26. Questions for the owner

Five, each with a recommendation. None blocks stage F1 except the first,
which sets what F1 builds.

1. **Is history on by default?**
   (a) Every checkpoint is kept and thinned by the policy of section 6.3;
   a volume may opt out.
   (b) History only where asked: snapshots by request, as ZFS and Btrfs
   do; the mechanism is the same.
   (c) No versions in the first format.
   **Recommend (a).** It is what the brief asked for, it is nearly free
   in a copy-on-write store, and it is the defence against mistakes and
   hostile programs (section 11.2). Its cost is space held by deleted
   data, which the policy bounds, and the dead-list risk, which (b) has
   too.

2. **How much does erasing one file matter?**
   (a) A key per object and `purge` (D10): one file's content can be made
   unreadable in every version at once; names remain until retention
   drops them; the limits of section 7 apply.
   (b) A key per volume only: erasing means waiting for retention or
   destroying the volume. Simpler, and removes the key table, risk 2 of
   section 23.
   **Recommend (a)**, built in F2, on the condition that section 7's
   limits are accepted as written: no promise about flash until a TPM
   holds the top key.

3. **What is encrypted, and what unlocks it at boot?**
   (a) The system volume is clear and verified against the signed
   manifest; data volumes are encrypted and unlocked after boot by a
   passphrase given to the key service (a TPM later).
   (b) Everything is encrypted; the passphrase is asked for before the
   system volume is read, so the key service and a console are in the
   boot set.
   (c) Encryption off by default.
   **Recommend (a).** The system volume holds nothing secret, and its
   integrity comes from the hash tree either way.

4. **Mapped files.**
   (a) As D15: read-only maps of a fixed version, private copies with
   explicit write-back, no coherent shared writable mapping.
   (b) Build a user-level pager early, for on-demand read-only maps.
   (c) Aim for full `mmap` semantics, which needs kernel help to track
   written pages.
   **Recommend (a) now and (b) when a program is too large to map
   whole.** (c) is against `ARCHITECTURE.md`'s non-goal of paging by the
   kernel and against section 10.

5. **When may it hold real data?**
   (a) Only after all eight conditions of section 23.
   (b) After the first five, with the copy on a mature file system kept
   as the safety net in place of the rest.
   (c) When it seems to work.
   **Recommend (a).** The conditions are the difference between a file
   system and a demonstration, and the salvage tool and the format note
   are cheapest to write while the format is still small.

## 27. Ready for acceptance?

**No.** This is the first revision, written in one sitting by one author,
and committed on the day it was written.

- What is done: the requirements from Nacre's own notes; a survey with
  sources and with what was not read marked; eighteen decisions with
  options, costs and what would change each; the crash contract; the
  threat model; a staged plan whose first two stages need only the host.
- What `CONTRIBUTING.md` requires before "accepted": a calendar day, and
  **a hostile read by someone who did not write this**. Where that reader
  should push first:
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
     self-hosting goal.
  6. Section 17.4: keeping root grants alive across a file-service
     restart depends on endpoint behaviour in `docs/ipc.md` 4.16 that
     was read, not tried.
- Not yet written, and needed before F1's format is frozen: the format
  note (byte layouts, the feature flags, the limits a parser enforces).
- Many claims about other systems rest on abstracts or on memory
  (section 25). None of them carries a decision alone, but a reader who
  knows ZFS's dead lists or Btrfs's chunk layer well should check that
  they are described fairly.
- Recommendation: answer question 1, have the note read hostilely, then
  accept sections 4, 5, 6, 8, 10 and 22 with stage F1, and hold the
  encryption sections (7, 9) until someone qualified has read them.
