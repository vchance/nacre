# Pearl on USB sticks, and joining pools

Status: **proposal**, for the owner to read and decide. Nothing in it is built. Written against `aa37c4b8`
(`master`, 2026-12-31). No code, test or boot was run for this note.

**Marks.** *(read)*: read in the source or the note named. *(measured)*: a number another note measured, named.
*(guess)*: an estimate, or a conclusion nothing checked. *(memory)*: general knowledge, not checked here. This note
measured nothing.

**The owner's words.** "Can we create multiple partitions on a usb drive and/or format it for pearl"; then "can we
support joining pearl", and "we don't need multiple fat32 but maybe one for boot and a pearl as another". So the
stick wanted has **one small FAT32 partition for booting and one Pearl partition**; several FAT32 data partitions
are not wanted. "Joining" is answered in three readings: a Pearl stick beside the other volumes (section 5), several
Pearl parts used as one store, and the same data on two (both section 8).

## 1. Summary

1. A stick can hold a small FAT32 partition that the PC starts from and a Pearl partition beside it. Neither the disk
   format nor the kernel has to change for that.
2. The stick is made on another computer by the stick builder: partition table, FAT and a formatted Pearl pool, with
   the files the system needs from the stick already in the pool. Nacre only opens it at first.
3. A Pearl stick is served by its own copy of the file service, started where the FAT reader runs today. The kernel's
   full tables (16 domains, 63 of 64 threads) stay as they are, and a hostile stick cannot reach the internal pool.
4. One Pearl stick at a time, as with FAT sticks now. Two at once need larger kernel tables: your decision.
5. A Pearl stick is one more named volume, with the same commands and its history.
6. Pulling it is a power cut for it. The pool reopens at its newest complete checkpoint; a program with an open file
   is told the stick is gone. `eject` and `off` make the removal clean.
7. Nacre may write a partition table only in a build made for it, after a question that shows the stick and asks for
   its size and the word ERASE. The internal drive cannot be offered: the code has no way to reach it.
8. Joining is a disk format change and more than it looks: a second driver running at once, two copies of metadata,
   moving parts of a pool between drives. Recommended: yes to the direction, **not now**.
9. Removable parts never join a pool. A second stick's use, a copy of everything with its history, is done by
   sending commits to another pool, which needs no joining. A plain file copy takes the newest version only.
10. A new Nacre version reaches a stick by copying a folder onto its FAT partition from any computer; the Pearl
    partition is never written by that, and Nacre never writes the boot partition.

## 2. Decisions for the owner

Each has a recommendation. The rest of the note is the reason.

| # | Question | Recommended | If not |
|---|---|---|---|
| 1 | The stick's layout | GPT: an EFI system partition of 64 MiB (FAT32), then one Pearl partition; made by the builder on another computer, the pool formatted there (section 4) | Nacre formats on first use: a blank partition is read whole first |
| 2 | Largest Pearl partition | 16 GiB by default, more on request. The largest pool measured is 20 GiB, on NVMe; none on USB (section 5) | An unmeasured size |
| 3 | Where the second pool's service runs | **A second copy of `files`, in `usbread`'s place** while a Pearl stick is in. No kernel change (section 5) | One service for two pools: a stick's faults reach the internal pool |
| 4 | Two Pearl sticks at once | Not now; needs larger kernel tables, **an ABI change** | — |
| 5 | A stick pulled out | The service ends, clients get `GONE`, a new start opens the newest complete checkpoint. `docs/filesystem.md` 17.3's "suspend and carry on" is dropped (section 6) | A write log, which nobody asked for |
| 6 | Safe removal | `eject NAME`; `off` ends every stick first (section 6) | Every removal is a power cut |
| 7 | Who may write a partition table | Only a build `full-pearl-make`, never `full`, never an EFI partition (section 7) | The builder only |
| 8 | Which build writes a Pearl stick's files | `full-pearl`, existing pools only; format and table only in `full-pearl-make` | One build with all three rights |
| 9 | Joining Pearl parts | **Yes in direction, not now.** First: larger tables, two metadata copies, a machine with two internal drives, and a format note you accept (section 8) | Build now: a format change and months |
| 10 | Removable parts in a joined pool | **Never**, for internal plus stick and for stick plus stick | — |
| 11 | Copy between pools | Newest version, the file's two marks carried; history by a later "send commits" (section 9) | Replaying versions with forged times: not recommended |
| 12 | History on a stick | On, as decided for pools; the builder has `--no-history`; `volumes` says so (section 9) | Removed files stay readable on a lost stick |
| 13 | Identity of pools Nacre makes | From the entropy source, not the clocks (section 6) | Sticks made in one second may share a name |
| 14 | Remember the newest root seen per pool, warn when a stick is older | Yes, small (section 6) | A rolled-back stick goes unnoticed |
| 15 | What the system needs from the stick (runner, translator) | In the Pearl partition, by hash; the builder writes them; a copied folder on the FAT partition updates them (section 4.1) | Nacre reads the EFI partition: against the rule that stays |
| 16 | Nacre updating its own boot stick | **No.** Nacre never writes an EFI partition | An ESP writer in Nacre: a running kernel making what the firmware starts |


## 3. What is there

| Thing | State | Source |
|---|---|---|
| Pool on a partition of type `48b6bc8e-…abca`; partitions chosen by type, not position | Built | `store/src/lib.rs` `NACRE_POOL`, `choose` *(read)* |
| Format only a blank or half-made partition of that type; a foreign label or non-zero rings: refused | Built | `docs/design-files-on-disk.md` 5, 11 *(read)* |
| GPT read, strict (both headers, CRCs, no overlap). **No writer** | Built | `docs/gpt.md` *(read)* |
| One stick served at a time, read-only, by `usbread`: FAT32, one volume that is not an EFI partition. A stick with only an EFI partition is refused (`Error::SystemPartition`), **and that rule stays** | Built | `docs/design-volumes.md` 2; `docs/design-usb.md` 7.5; coordinator's note on `fat/src/volume.rs`, `stick/src/server.rs`, `shell/volumes.rs` |
| Writing a stick: only a build with the write feature, one badge, `usbfat` or `usbput`, only a stick with `NACRE.RPT`, new files in the root | Built / accepted | `docs/design-usb.md` 7.6; `docs/design-stick-write.md` *(read)* |
| Format: one device, two labels, two root rings of 64 slots, identity address map, one copy of metadata | Version 1 | `docs/filesystem-format.md` 2, 12 *(read)* |
| Host tool `nacre-fs`: `mkfs <image> <MiB>` (a new file only), `put <image> <path> <file>` (one file, one commit, folders made), `check`, `ls`, `cat`, `export`, `tar`, `rollback` | Built. **Whole-file images only: no partition offset, no raw device** | `fs/src/bin/nacre-fs.rs` *(read)* |
| Many devices, segments, mirrors, two metadata copies, segment moves | **Designed, not built** (stage F2, 5,000 to 7,000 lines estimated) | `docs/filesystem.md` 5.4, 24 *(read)* |

Kernel tables in `full` *(read)*: domains 16 (root 1, console 1, the shell's 4, `files` 1, `netroot` 3, a disk driver 1,
`usbroot` 5: itself, `xhci`, `usbkbd`, `usbdisk`, `usbread`); threads 63 of 64 by the sum in `top_total`. `xhci` has 3
sessions; an adapter on USB takes the third.

## 4. Question 1: the boot stick, FAT32 plus Pearl

**The layout** *(recommended)*. A GPT disk with a protective MBR:

| # | Type | Size | Content |
|---|---|---|---|
| 1 | EFI system partition | 64 MiB (guess: the image is a few MiB; the builder checks it fits) | FAT32: `EFI/BOOT/BOOTX64.EFI`, `NACRE.CFG` when Secure Boot is off, and the update folder of 4.1 |
| 2 | Nacre pool (`48b6bc8e-…abca`), named `PEARL` | up to 16 GiB by default | A formatted pool with its first checkpoint, and the files of 4.1 |

Both start on a 1 MiB boundary; the backup table is at the end as the strict reader needs (`docs/gpt.md`). Space after
partition 2 stays unallocated. A stick of 512-byte sectors is addressed in 4096-byte groups by the service, as the
internal drive is *(read: `DiskDevice`)*.

**Who makes it: the builder, on another computer.**

- The builder already makes the ESP's contents and asks a person to copy them onto a FAT32 stick that another
  computer formatted (`scripts/laptop-stick.py`, "copy … to the top of a FAT32 stick") *(read)*. A whole-disk image is a
  small step from that.
- **The zero rule.** A Pearl partition with no label may be formatted only if all of it is zero (`docs/design-files-on-disk.md`
  11). On a stick that is the partition's size in USB reads: 16 GiB at an assumed 30 MB/s is about 9 minutes, 64 GiB
  about 36 *(guess; no USB speed measured)*. A builder that writes both labels and the first checkpoint avoids it: a
  pool that has checkpointed is opened and never formatted.
- **Nacre does not hold its own `BOOTX64.EFI` as a file**, and a Nacre that wrote an EFI partition would be a running
  kernel making what the firmware starts: the danger `docs/design-stick-write.md` 1 closes with "root folder only".
  So Nacre never writes an EFI partition (decision 16).

**Secure Boot and `full`** stay as they are *(read: `docs/design-signed-boot.md`)*. The firmware reads partition 1 and
checks `BOOTX64.EFI`. It never reads the Pearl partition, so that partition is not an input to the signature, and
`NACRE.CFG` is still ignored under Secure Boot. A Pearl volume may hold programs (`run NAME:path`,
`docs/design-volumes.md` 13, decision 1): code the signature did not cover runs because someone typed its name, as
`docs/design-laptop-write.md` already says. A stick makes that easier to hand over; it adds no right.

**Boot medium or Pearl volume?** The firmware reads partition 1 once; Nacre reads partition 2 and **never writes partition 1**. Nacre needs nothing from partition 1 after start *(guess: the image is in memory; boot line `x86-full-pearl-boot` pulls the boot stick at the prompt)*.

The system does not know which stick the firmware started from *(guess: nothing keeps the loaded image's device)*, so a
boot stick is a stick like another. Its ESP is never a volume; `usbread` says "boot stick" as now. Another operating
system sees partition 2 as a partition of an unknown type; what it then offers a person is not checked here *(memory,
unverified)*. The name `PEARL` and a note from the builder are the only help; real run 1 looks at it.

### 4.1 What the stick brings along, and how it is updated

**The fact.** The shell refuses an EFI-only stick and that stays. So on this stick **everything the running system
reads from the stick lies in the Pearl partition**: the runner and the translator of the WebAssembly design
(`docs/design-wasm-direct.md` 7, way C, known by hash in the image; *not in this worktree's `master`, taken from the
coordinator's message*), and whatever else it brings.

**Trust does not come from where the files lie.** The image, which is signed, names each file by its hash. A file
with another hash is not started, whoever wrote it. So the *place* a file comes from may be any place a person can
write, and the partition that holds it only has to be readable by Nacre. Files are kept under their hash
(`/sys/<hash>`), so the files of two versions live side by side and an older `BOOTX64.EFI` still finds its own.

**Who writes them when the stick is made.** The builder, with `nacre-fs`. Today `nacre-fs` can make a pool in a **new
image file** and `put` one host file into it, one commit each time (*read*). It cannot work at a partition's offset,
cannot open a raw device, and cannot add a tree in one commit. So stage PS1 adds, to the host tool (about 250 + 350
lines *(guess)*): a partition offset and length for every command (so an image or a device file is one disk with a
table); `put-tree <image> <path> <host directory>` in **one transaction**, so a stick does not start with hundreds of
commits of history; and `mkfs` that refuses a device file unless the whole command is typed with `--device`. The
builder makes the disk as an **image file** and the person writes that one image to a blank stick, or it makes the
tables and pool straight on a stick given by path, refusing one that holds anything (the same blank rule as section 7).

**How a new Nacre reaches the stick, from a Mac, Windows or Linux.** Every one of them can write a FAT32 volume and none
can write Pearl. So the update is a **folder copied onto partition 1**, which the builder makes (the same folder as
today, with one more inside):

```
EFI/BOOT/BOOTX64.EFI        the new image (replace)
NACRE/<hash>                the runner and translator the new image names (add)
```

Partition 2 is not touched by the copy, and **no tool that writes a whole image to a stick may be used for an update**:
that is how a Pearl partition is lost. The builder prints "copy this folder; do not write an image" and makes a
stick image only for a new stick. Then the first start of the new image finds that the files it names are not in the
pool. Recommended: **`install`**, a shell command (and later on its own at start) run by a small program that reads
`NACRE/` on partition 1 **read-only**, hashes each file, and adds those the image names into `/sys/<hash>` of the
Pearl pool. A file whose hash the image does not name is skipped and reported. It needs a reader of the EFI partition
that is *not* a volume for the shell: the `fat` crate already reads, and the write side does not exist in it. About
400 + 500 lines, stage PS7 *(guess)*. Until PS7, the update from another computer is `nacre-fs put-tree` run by hand
against the partition of the stick, on a computer the person has built the tool on (it is plain `std`; on Windows a
raw disk needs rights and a path form I did not check *(unverified)*). The new image says plainly "the runner is not
in the pool; copy `NACRE/` and run `install`" and does not start what it cannot verify.

**From Nacre itself.** Nacre can add files to the Pearl partition (`full-pearl`), and can read a fetched file from the
network; it **cannot replace `BOOTX64.EFI` on its boot stick** (decision 16). A stick updated from Nacre would need an
ESP writer in a running kernel, with all of section 4's objection, and under Secure Boot a signature that is made
elsewhere anyway. So "update from Nacre" is: Nacre fetches the new files into the Pearl pool (`fetch`, then the
shell's `copy`), says which file the person must put on partition 1 from another computer, and goes on to run the old
image until then. That is a fair half, not the whole; decision 16 says whether it should ever be more.

## 5. Question 2: a Pearl stick beside the internal pool

**The fact that decides it.** `full` has no free domain: 16 of 16, threads 63 of 64 *(read)*. A second `files` beside the
first is one domain and four threads that do not exist. And a Pearl stick is untrusted input to whatever parses it.

| Option | What it costs | Faults of the stick and the internal pool |
|---|---|---|
| **A. One service for two pools** | A `Service` holds one `Fs` (`files/src/service.rs`, `Service::new(fs, …)`) *(read)*. A pool table, sessions and handles tagged by pool, restart per pool, a shared budget: a refactor of the most tested program, 1,500 lines and more *(guess)* | **Shared.** A panic, a loop or an exhausted heap in the stick's tree ends the service that also holds the internal pool; its sessions die and the pool reopens as after a crash (`docs/filesystem.md` 17.4) |
| **B. A second service in a free place** | None exists in `full`. One could be made by giving the shell a program fewer (its limit is 2 today) | Separate |
| **C. A second `files` in `usbread`'s place** | Small. `usbread` and `files` have the same share, 1 domain and 4 threads (`SHARES`) *(read)*. A FAT stick runs `usbread`; a Pearl stick runs `files` there. `usbroot` already swaps programs on a stick without restarting USB (`usbput` takes `usbread`'s place, `docs/design-stick-write.md` 1) | **Separate**: its own domain and budget, a range narrowed to the partition by `DERIVE` |
| **D. Larger kernel tables** | An ABI change, the owner's decision (`docs/limits.md`: arrays sized for 16 and 64, `u64` masks for threads). It also allows two sticks, and then B | Separate |

**Recommended: C now.** A Pearl stick is a file service on a range, which the system already starts for the NVMe drive
and the virtio disk (`ROLE_DISK_RANGE`) *(read)*. New is the choice in `usbread`: it reads the partition table; a stick
with a Pearl partition and **no FAT data volume** is answered to `usbroot` as "Pearl"; `usbroot` ends `usbread` (a
planned end, not counted against the port, as for a save) and starts `files` on that one partition's range. A stick
with both a FAT data volume and a Pearl partition is refused and named in the log: the mixed case the owner does not
want.

**What a hostile stick can do, plainly.** It can hold a tree that makes its service panic, loop or use its whole
budget, and it can hold wrong bytes; the hash tree finds the wrong bytes. `fs` is `#![forbid(unsafe_code)]` *(read)*, so
the risk is a stop, not a corruption of another domain. With C the stick's service ends, is counted against the
stick's port, and nothing else notices. With A the same fault is a restart of the internal pool's service.
**I recommend against A for that reason alone**: fuzzing proves what it reaches. The count must be the stick's port's,
not `xhci`'s (`docs/design-usb.md` 6.5), so that a stick crashing its service five times turns off its own port and
not the keyboard's controller; that is a line in PS2 to check, not to assume.

**Memory of an open pool.** `files` has 6,144 pages (24 MiB), a heap of 12 MiB, a node cache of 512 nodes of 16 KiB (8
MiB), the free-space runs held whole, 8 sessions (`root.rs`, `files.rs`, `docs/design-files-on-disk.md` 7) *(read)*;
`usbread`'s share is 1,024. **A stick's instance: 2,048 pages** (heap 4 MiB, node cache 128, fewer sessions) *(guess;
`HEAP_BYTES` is a constant and must become a parameter of the role)*. Boots have 256 MiB and the sums of
`docs/design-one-kernel.md` 4.3 (81 MiB) take it; if PS2 shows the full 6,144 is needed, that is 20 MiB more.

**Size.** The promise is pools to 256 MiB (`docs/design-files-on-disk.md` 7); the largest measured is 20 GiB on NVMe
(`docs/storage-bench-laptop.md`, *measured*), where free table and checker are linear in what a pool holds. Nothing on
USB was measured. Hence the builder's 16 GiB default (decision 2).

**The shell** sees the same protocol and a name from the pool identifier; rights "read and write" only in `full-pearl`. **Two sticks at once:** not with C (one `usbread` place, three `xhci` sessions); needs D. A returning or other stick is a new attachment with its own name (`docs/design-volumes.md` 4.4, 5.4).

## 6. Question 3: pulling, returning, changing; what "saved" means

**Pulled in the middle of a write.** `xhci` disables the slot; `usbdisk` answers `GONE` and ends; the service's device
error is `Gone`, which fails the pool (`docs/filesystem-service.md` 10) *(read)*. It is a power cut for the stick
(`docs/design-usb.md` 6.4): what a completed `SYNCHRONIZE CACHE` covered is there, the rest is old, new or part of
each. Pearl's order is made for it: a checkpoint flushes before and after its root record, a block freed at checkpoint
`s` is not written again before root `s+3` is durable, and the rings hold 64 roots *(read: `docs/filesystem-format.md` 7,
8)*. The newest complete checkpoint opens, or an older one (`OlderRoot`: read-only, `ROLLED_BACK`).

**A program with an open file.** Its calls answer `GONE`, transactions are aborted, what was committed without
`DURABLE` since the last checkpoint (at most 5 s) is lost, what was durable stays. It does not wait: **this replaces the
"suspend, carry on if the same device returns" of `docs/filesystem.md` 17.3**, which needs a write log (17.4: nobody
asked). A returning stick is a new attachment: same name, grants for the earlier one refused (`docs/design-volumes.md`
5.4, 8); the program asks the shell for the volume again. Mapped files will get `PAGER_GONE` (FM1, not built).

**Changed on another machine.** The service reads the root from the medium, so it sees what the other machine wrote.
Each root holds the writer's boot identifier and wall time (`docs/filesystem-format.md` 2.2) *(read)*, so `volumes` can
say "last written by another start, 12 commits newer". **Decision 14:** the alias file on the internal pool remembers the
newest root sequence seen per pool identifier, and a stick whose newest root is *older* is called "rolled back"
before anything is written to it. It stops a mistake (a clone restored over the stick), not a forger
(`docs/design-volumes.md` 5.3).

**Identity.** A pool Nacre makes gets its identifier from the clocks today (`docs/design-volumes.md` 2) *(read)*; names
rest on it, so decision 13: the entropy source (`docs/entropy-and-time.md`). The builder uses the host's.

**`off` and `eject`.** `off` is a request only root makes: no new file command, the file service finishes, the driver
flushes, "safe to power off" (`docs/design-laptop-write.md` 3) *(read)*. It must first end every Pearl stick's service the
same way: final checkpoint, `FLUSH` (`OK` only after `SYNCHRONIZE CACHE` passed, `docs/design-usb.md` 7.6), end the
session. `eject NAME` does it for one stick and says "safe to remove NACRE-4F2A". Without either, a pull is the power
cut above and costs the last 5 s.

**Is an acknowledged sync on the stick?** A chain:

| Link | Holds because | Can break |
|---|---|---|
| `DURABLE` only after the checkpoint's second flush | `fs.rs` orders and waits *(read)* | — |
| `FLUSH` is `OK` only after `SYNCHRONIZE CACHE` passed | `usbdisk` *(read)* | The stick says OK and did not flush. **Cheap sticks and USB-to-SATA bridges are reported to** *(memory, unverified)*; the protocol cannot ask |
| No `SYNCHRONIZE CACHE`: `UNSUPPORTED` | A volatile cache with no flush opens read-only (`docs/design-files-on-disk.md` 4) | The real flags must reach the service on the range path; `DiskDevice` once said "flush, no volatile cache" whatever the device said. PS3 reads the code first |
| A write-protected stick says so in `INFO` | The pool opens read-only | — |

If a stick lies, the order limits the damage, and **this is a guess**: the hash tree finds a root whose nodes were not
written, the open steps back to an older root whose nodes the three-checkpoint delay kept, and the cost is the newest
few checkpoints. Software cannot show that a stick is honest; the power-pull series of 10.3 can, for the sticks tried.

## 7. Question 4: partitioning and formatting on Nacre

| Operation | Touches | Needed for |
|---|---|---|
| **Format** a partition of type `NACRE_POOL` | That partition only: labels, rings, first checkpoint | A blank Pearl partition made elsewhere and unfilled |
| **Make a stick**: write a GPT with one Pearl partition, then format it | The whole stick | A blank stick, with Nacre alone |

**A GPT writer** joins `nacre-gpt`, no system calls, host-tested: both headers, entries, CRCs, protective MBR, 1 MiB
alignment, 512 and 4096, a disk GUID from the entropy source. Its output must pass the strict reader **and a reader
that is not ours**: in CI, `sfdisk --verify` on a Linux runner *(guess that it is there; it is `util-linux`)*. A writer
and a reader by one author agree about their mistakes.

**Which medium may ever be offered.** By construction, not by a check:

- The operation is one program, started by `usbroot`, with a session on `usbdisk` and nothing else. The internal
  drives are served by `block` and `nvme`, which it does not hold; the NVMe driver has no command that formats or
  erases and a gate of one window fixed at build time (`docs/design-laptop-write.md` 1, `docs/design-nvme.md` 5.2)
  *(read)*. "Never the internal drive" is the absence of a capability.
- A stick that has an **EFI partition is refused by default**: whether it is the boot stick cannot be known (section 4).
  Nacre makes Pearl-only sticks; the builder makes bootable ones.
- Only after the question below is answered at the console by a person. The command is the shell's; a program it
  runs cannot ask (only badge 0 may, as in `docs/design-stick-write.md` 1).

**How the person recognises the stick.** By what they can check on the stick. The drive's and the USB device's serial
number is never shown or stored (`docs/design-volumes.md` 4.1); the product string is plain ASCII, 32 characters at
most (`docs/design-usb.md` 5.1) *(read)*.

```
> make-stick usb:3
The stick on USB port 3: 59.6 GiB (64.0 GB), "Cruzer Blade". It holds a GPT with 1 partition:
  1  FAT32  "PHOTOS"  59.4 GiB   1,204 names in its top folder
Making a stick ERASES THIS. Nacre cannot bring it back.
Type its size, 59.6 GiB, then ERASE:
```

A wrong size or word ends the command with nothing written. For a stick with nothing on it the same line is shorter.
Blank means the first and last MiB are zero *(recommended rule)*.

**What a mistake costs.** On the wrong *stick*, its table and first and last MiB; the old files may still be there to
a recovery tool (no `UNMAP` or secure erase is sent) and nobody should rely on either. On the internal drive: nothing,
it cannot be named. That is why the size is typed and the contents shown.

**"Nothing but a build with that right writes a stick."** Today only `full-save` and the report builds hold code that
writes a stick (`docs/design-stick-write.md`, `docs/design-usb.md` 7.6), and `scripts/laptop-stick.py` refuses a `--full`
image that holds such code (`check_full_image`) *(read)*. The new rights are separate; a build holds what it needs:

| Build | Writes inside an existing Pearl pool | Formats a blank Pearl partition | Writes a partition table |
|---|---|---|---|
| `full`, `full-nvme-write`, `full-save` | no | no | no |
| `full-pearl` (new) | yes | **no** | **no** |
| `full-pearl-make` (new) | yes | yes | yes |

`laptop-stick.py` learns `--full-pearl` and `--full-pearl-make`, with the same image search as `--full`: a
`full-pearl` image is refused if it holds the make program's text or the GPT writer's; `--full` and `--full-write`
refuse both. `full-pearl-make` is built on a command of its own and not published.

## 8. Question 5: joining Pearl parts

**What the format already allows** *(read: `docs/filesystem-format.md` 2, 5, 12)*. Version 1 is one device: label, ring A,
data from block 65, ring B, second label; a pointer's address is block `65 + v`, "the segment table with one entry, the
identity". The **label** has a pool identifier, a size, 108 reserved bytes, and no "which device of the pool". **Pool-tree
table 7** is "reserved for the real table", with a feature flag to say when it exists. `incompat` flags exist and an old
reader refuses a set one (as `FILE_FLAGS` does). One copy of metadata. `docs/filesystem.md` D6 decided segments of 64 MiB
*(to be measured)* mapped to device and block, copies "one, two on one device, or mirrored across devices", metadata
always two copies, **no parity RAID**.

**What would change: a disk format change**, called out so that it is decided:

1. A member label: pool identifier, the member's identifier and place, the member count, its size. It cannot be the
   version 1 label, whose geometry is checked against "data area = `N - 130`".
2. Roots on every member (recommended: one member alone can say what the pool was and which members are missing), so
   durability is that of all of them and the slowest sets the speed.
3. The segment table in table 7, its flag in `incompat`, and a rule that a root counts when every present member has it.
4. Two metadata copies, on two members when there are two.

A one-device pool stays **byte for byte version 1**, as a pool without marked files did when `FILE_FLAGS` came
(`docs/filesystem-format.md` 12) *(read)*. An older build refuses a joined pool and never misreads it. The format note
is written and accepted before any code; I have not drafted it.

**Concatenate or mirror.**

| | Concatenated (a larger store) | Mirrored (the same data on two) |
|---|---|---|
| Capacity | The sum | The smaller |
| Loss of one part | With one metadata copy **the whole pool may go**: tree nodes are spread over both. With two copies on two members the names stay readable, files whose data lay on the lost part say so, the pool opens read-only | Nothing lost; degraded |
| Speed | As the members, in turn | Each durable write waits for the slower |
| Starting with a part missing | Refuse with one copy; read-only degraded with two | Writable degraded is possible, but the absent copy is stale: each segment needs a copy generation, and a returning part is **resynced whole** (a 16 GiB stick about 9 minutes at the assumed 30 MB/s) *(guess)* |
| Adding a part | A member label, free segments; cheap | Copy every segment |
| Removing a part | **Move** its segments to the others first (D6), needs that much free space; pulling it is a loss | Drop it |

The danger you named, one part lost and everything with it, is real for a concatenation with one metadata copy and is
removed only by the second copy (stage F2, not built). **A joined pool without it must not be built.**

**Removable parts: against, both cases.**

- *Internal drive plus stick.* The everyday pool depends on a thing a knock removes. A device error fails the pool
  (`docs/filesystem-service.md` 10), so the internal pool fails with it. The stick's tree is parsed in the service that
  holds the internal data (section 5, A, worse: no separation at all). The pool no longer starts without the stick, and
  in a mirror the whole pool runs at the stick's speed.
- *Stick plus stick.* A concatenation needs both forever; a mirror is a backup needing a hand-made resync. **Both wants
  are met by sending commits to a second pool** (section 9): each stick stays a whole pool, and the copy can stop and
  resume at any time.

**Which computers would profit.** Only one with **two or more fixed internal drives** that a person wants as one store
or one mirrored pair; and Nacre runs one NVMe drive, one gate with one serial and window at build time
(`docs/design-laptop-write.md` 1) *(read)*. A second drive is a second driver at once: one more domain, and there is
none (section 3). No machine the project has run on is known to have two internal drives *(guess: not looked for)*. Two
partitions of one drive are no use: one failure takes both.

**Recommendation: yes to the direction, not now.** The kernel has no place for the second driver; the two metadata
copies do not exist; nobody's machine needs it; and a format change is forever, so a wrong guess costs every pool
written in it. Sections 5 to 7 serve the stick you asked for. Start joining when four things hold: (a) larger tables
chosen (decision 4), (b) F2's metadata copies built, (c) a machine with two internal drives, (d) the format note
accepted. The first form: **two or more fixed drives, concatenated, metadata on two, read-only degraded open**;
mirrors per segment after. Removable parts never (decision 10).

## 9. Question 6: copying between pools, and history

**What there is.** `copy NAME:path NAME:path` reads from one volume's service and writes to the other's, one session
on each (`docs/design-volumes.md` 7, 8) *(read)*. The destination's commit is its own: **one new version** stamped by the
destination's clock; the source's versions stay in the source.

**Recommended (decision 11).** Keep it: `copy` takes the newest version and says "history stays behind". The file's two
marks, `NO_HISTORY` and `NEVER_PURGE`, are carried at creation, since `NO_HISTORY` cannot be set later
(`docs/filesystem-format.md` 12, item 16) and they are a statement about the file; the answer names them. It refuses
before starting when the destination's free space (`INFO`, free plus waiting) is less than the source needs: a small
stick's pool keeps history too.

**Carrying history is not a copy.** Versions live in commits with times; a destination would stamp replayed ones with
its own time, and a history writable with any time is no history. The honest form is the one ZFS uses *(memory)*:
**send commits**. The source's `diff` of commits *a* and *b* (F1 has it *(read)*) is a stream; the destination volume is a
replica that accepts only that stream, in order, keeping the source's commit identifiers and times, marked "replica of
pool X volume n, up to commit c". That is the answer to "mirroring" for sticks: a second stick as a replica, updated
when it is in. New work, about 2,000 lines *(guess)*, not in the early stages; a decision at PS6.

**History on a stick** (decision 12). History is on by default (`docs/filesystem.md` 26.1) and there is no encryption
yet (F2). A removed file **stays readable in older versions** for whoever holds the stick until retention drops it, and
the default tiers keep a commit a year. A stick is the thing that gets lost. So: history stays as decided, the builder
has `--no-history` (four retention tiers zero), and `volumes` says for a Pearl stick "history: on, older versions are on
this stick". `purge` comes with F2.

## 10. Stages, tests, and real runs

### 10.1 Stages

Each is one pull request. Lines are *(guess)*, code then tests.

| Stage | Change | Lines | Needs |
|---|---|---|---|
| PS0 | This note accepted or changed | — | The owner |
| PS1 | GPT writer in `nacre-gpt`; `nacre-fs`: partition offset, `put-tree` in one transaction, a stick image; `laptop-stick.py --pearl` (ESP, Pearl with the files of 4.1, `--pearl-size`, `--no-history`; refuses an image that does not fit the ESP; prints "copy the folder, do not write an image") | 600 + 900 (Rust), 150 (Python) | PS0 |
| PS2 | `usbread` classifies (FAT, EFI only, Pearl, mixed); `usbroot` starts `files` in its place, **read-only**; heap and budget as role parameters; `volumes` shows the kind; the count goes to the stick's port | 550 + 700 | PS1 |
| PS3 | `full-pearl`: the writer badge for this service only; real device flags on the range path; a checkpoint on `eject`; the `off` change; "rolled back" and "last written elsewhere" (decision 14) | 500 + 700 | PS2 |
| PS4 | `full-pearl-make`: the make program, the question, the format; `--full-pearl-make` and its refusals | 650 + 900 | PS3 and the owner's go for the build |
| PS6 | Send commits to a replica | 2,000 + 2,000 | The owner |
| PS7 | `install`: reads `NACRE/` on the EFI partition read-only and adds files the image names by hash to the pool | 400 + 500 | PS3 and the wasm runner's stage |

### 10.2 Tests

**Host** (pull requests, seconds): the writer against the strict reader at 512 and 4096, every field mutated; the
classification of layouts (ESP plus Pearl; Pearl only; Pearl plus a FAT data volume; two Pearl; Pearl type but blank;
a table that lies about sizes; overlapping; names with control characters); `may_format` unchanged; the question of
section 7 as a table (each wrong answer writes nothing); the builder's refusals; `put-tree` makes one commit and
`check` passes; `install` takes a file whose hash the image names and skips one it does not; the fuzz target for GPT
entries extended to the writer's output.

**QEMU**, boot lines in the daily matrix, a stick as `-device usb-storage` on an image from PS1:

| Line (proposal) | Checks |
|---|---|
| `x86-full-pearl-boot` | The image boots through UEFI from the stick's ESP, Secure Boot off and on (the signed-boot test keys); the boot stick pulled at the prompt: the system goes on |
| `x86-full-pearl-read` | A file reads; **the image is byte for byte unchanged**; pulled in the middle of a read and put back; a clone with the same label gets a second name; the service killed by seed: counted against the port, `xhci` not restarted |
| `x86-full-pearl-disks` | Three USB disks (a Pearl, a FAT, a Pearl clone) and the virtio disk: one served at a time, the others wait, each in turn, each keeps its name when back |
| `x86-full-pearl-write` | Commits, `DURABLE`, `eject`; the host runs `nacre-fs check` and shows that **nothing outside partition 2 changed** |
| `x86-full-pearl-pull` | Removed through the monitor during a 2 MiB throttled write, as `x86-usb-write-pull`: old or new, never broken; put back it opens; clients got `GONE` |
| `x86-full-pearl-crash` | The crash harness of `docs/design-files-on-disk.md` 6.1 on a stick, three kills a run, seed printed. **QEMU's kill is not a power cut**: the host keeps what the guest did not flush (`docs/design-usb.md` 7.5), so loss of unflushed writes rests on the engine's host power-cut harness |
| `x86-full-pearl-update` | A stick with an old image's files; the folder of a new image copied onto partition 1 by the host; the new image says the runner is missing; `install`; it is there; the old image still finds its own |
| `x86-full-pearl-make` | A blank disk, `make-stick`: the GPT passes the strict reader and `sfdisk --verify`; a disk with an EFI partition refused and unchanged; the internal virtio disk is not offered; a wrong answer changes nothing |
| `x86-full-pearl-isolate` | A stick built to make its service panic: the internal pool's files read before and after, its generation unchanged |


### 10.3 Real-stick runs the owner would do

Each needs the owner's word first, as the laptop runs did (`docs/design-laptop-write.md`). None is needed before PS1 merges.

1. **Boot the new layout** on the PC, Secure Boot on and off: does the firmware start partition 1 with a second partition
   behind it. Then look at the stick on the other systems the owner uses.
2. **Read a Pearl stick** (PS2): the volume appears, a file reads, the stick is unchanged (a hash of the partition taken
   before and after on another computer).
3. **Update by copying the folder** from a Mac, Windows and Linux machine the owner uses: `BOOTX64.EFI` replaced, the
   Pearl partition still there afterwards (`nacre-fs check`).
4. **Write, eject, pull** (PS3) with at least two makes of stick, one cheap: pulls at random during writes, then
   `nacre-fs check` on another computer each time. This is the only test of whether a flush is honest; a stick that fails
   is named and not used.
5. **Make a stick** (PS4), on a sacrificial stick only.

## 11. What is not verified

- Any USB speed, and every time in minutes above (from an assumed 30 MB/s); all lines.
- That nothing reads the boot stick after start; what other systems offer for an unknown partition type; that every
  firmware starts an ESP with a second partition behind it; that `sfdisk` is on the runner; `nacre-fs` on a raw disk on Windows.
- The stick instance's budget, pools beyond 20 GiB, any pool on USB, which sticks flush honestly, and that the range path
  passes a stick's real cache and flush flags (`docs/design-files-on-disk.md` 9: P4 was to).
