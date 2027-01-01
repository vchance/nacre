# Pearl on USB sticks, and joining pools

Status: **decided** by the owner, 2027-01-01, with the recommended answers (the owner said yes to the whole note; steps PS1 to PS4 are built one pull request at a time). Written against `aa37c4b8` (`master`, 2026-12-31); revised after review. No code, test or boot was run for the note.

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
2. The builder, on another computer, makes the whole stick anew **only the first time**: table, FAT, a formatted Pearl
   pool. Later versions of Nacre arrive as a folder copied onto any FAT32 volume, from any computer.
3. A Pearl stick is served by its own copy of the file service, started where the FAT reader runs today. The kernel's
   full tables (16 domains, 63 of 64 threads) stay as they are, and a hostile stick cannot reach the internal pool.
4. That place is one: **while a Pearl stick is in, an ordinary FAT32 stick cannot be read**, and a second Pearl stick
   cannot either (larger kernel tables: your decision). Copying from FAT32 to Pearl goes by way of the internal pool.
5. A Pearl stick is one more named volume, with the same commands and its history.
6. Pulling it is a power cut for it: the pool reopens at its newest complete checkpoint, a program with an open file
   is told the stick is gone. `eject` and `off` make the removal clean.
7. Nacre may write a partition table only in a build made for it, after a question that shows the stick and asks for
   its size and the word ERASE. A drive that is not on USB cannot be offered; the code has no way to reach it.
8. Joining is a disk format change and more than it looks. Recommended: yes to the direction, **not now**; removable
   parts never.
9. What a second stick is really worth on a one-drive laptop is a **backup with history**, made by sending commits
   to it. That is new work of about 2,000 lines and a small format addition; recommended **before** Nacre makes sticks.
10. The runner and translator come from the Pearl stick by the way the wasm note already chose (`wasm install`, hash
    in the image). A new Nacre is a new `BOOTX64.EFI` on partition 1; whether a person can put it there from a
    Mac or Windows PC is **not established** and is the first real run. Nacre never writes the boot partition.

## 2. Decisions for the owner

**Yours first (six).** Each has a recommendation; the rest of the note is the reason.

| # | Question | Recommended | If not |
|---|---|---|---|
| A | Joining Pearl parts (sections 8) | **Yes in direction, not now.** First: larger tables, two metadata copies, a machine with two internal drives, a format note you accept. Removable parts never | Build now: a format change and months |
| B | Order of the stages (section 10.1) | Run 0 (can a person put a file on partition 1?), builder (first-time stick), read-only Pearl stick, writing and `eject`, **backup by sending commits**, and only then Nacre making sticks | Make-on-Nacre earlier: one more way to erase a stick, before backup exists |
| C | Two sticks at once, or a FAT32 stick beside a Pearl one | Not now: needs larger kernel tables, **an ABI change** (section 5) | — |
| D | May Nacre ever write a partition table | Only in a build `full-pearl-make`, never in `full`, never an EFI partition; the builder makes bootable sticks (section 7) | The builder only |
| E | May Nacre update its own boot stick | **No.** Nacre never writes an EFI partition (section 4.1) | An ESP writer in a running kernel |
| F | History on a stick | On, as decided for pools; the builder has `--no-history`; `volumes` says it. Removed files stay readable on a lost stick (section 9) | History off on sticks |

**Settled unless you object.**

| Topic | Settled as | Section |
|---|---|---|
| Layout | GPT: 64 MiB EFI partition (FAT32), one Pearl partition; pool formatted by the builder | 4 |
| Size | 16 GiB default (the largest measured pool is 20 GiB, on NVMe; none on USB) | 5 |
| Service | A second copy of `files` in `usbread`'s place; not one service for two pools | 5 |
| Pull | The service ends, clients get `GONE`; `docs/filesystem.md` 17.3's "suspend and carry on" is dropped | 6 |
| Removal | `eject NAME`; `off` ends every stick first | 6 |
| Builds | `full-pearl`: writes inside an existing pool only; format and table only in `full-pearl-make` | 7 |
| Copy | Newest version, the two file marks carried; history by sending commits | 9 |
| Identity, rollback | Pool identifier from the entropy source; remember the newest root per pool and warn when a stick is older | 6 |
| Files from the stick | As the wasm note decided: `wasm install` from a volume, the Pearl stick being one; nothing reads the EFI partition | 4.1 |

Real-stick runs you would have to do are in section 10.3.

## 3. What is there

| Thing | State | Source |
|---|---|---|
| Format only a blank or half-made partition of that type; a foreign label or non-zero rings: refused | Built | `docs/design-files-on-disk.md` 5, 11 *(read)* |
| One stick served at a time, read-only, by `usbread`: FAT32, one volume that is not an EFI partition. A stick with only an EFI partition is refused (`Error::SystemPartition`), **and that rule stays** | Built | `docs/design-volumes.md` 2; `docs/design-usb.md` 7.5; coordinator's note on `fat/src/volume.rs`, `stick/src/server.rs`, `shell/volumes.rs` |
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
| 1 | EFI system partition | 64 MiB (guess: the image is a few MiB; the builder checks it fits; with 512-byte sectors, and a 4096-byte stick needs it sized again *(memory)*) | FAT32: `EFI/BOOT/BOOTX64.EFI`, and `NACRE.CFG` when Secure Boot is off |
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
  about 38 *(guess; no USB speed measured)*. A builder that writes both labels and the first checkpoint avoids it: a
  pool that has checkpointed is opened and never formatted. **A used stick is not zero**, so for it the rule would
  refuse; section 7 says what the make step does instead.
- **Nacre does not hold its own `BOOTX64.EFI` as a file**, and a Nacre that wrote an EFI partition would be a running
  kernel making what the firmware starts: the danger `docs/design-stick-write.md` 1 closes with "root folder only".
  So Nacre never writes an EFI partition (decision E).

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

**The decision already taken** (`docs/design-wasm-direct.md` 7, way C, accepted, on `master`): the signed image holds only
the SHA-256 of the runner and the translator; the files are `run-<hash>` and `tr-<hash>` in `.nacre/wasm/` of the pool,
copied there by the shell itself at the first `run x.wasm`, or by `wasm install`, from **a stick volume it can read**,
checked against the image's hash, two versions kept, `NO_HISTORY`. That note expects them "beside `EFI`" on the boot
stick's FAT volume. **The shell refuses an EFI-only stick and that stays**, so on this stick **the stick volume they
are copied from is the Pearl partition**. This note adds no scheme of its own and no `install`: it makes sure a Pearl
stick is a volume that `wasm install` can read from, and that the builder puts the files in it.

**The first stick, whole.** The builder writes the Pearl partition with `nacre-fs`. Today `nacre-fs` makes a pool in a
**new image file** and `put`s one host file, one commit each time *(read)*; it has no partition offset, no raw device,
no tree in one commit. PS1 adds (about 250 + 350 lines *(guess)*): an offset and length for every command; `put-tree
<image> <path> <directory>` in **one transaction**, so the stick does not start with hundreds of commits (the files
carry `NO_HISTORY` as way C asks); and a refusal to touch a device file without `--device` and a blank disk. The builder
makes one **image file**, written to a blank stick once.

**Every later version.** The new `BOOTX64.EFI` must replace the old one on partition 1. The new runner and translator
must reach a volume `wasm install` reads. No other computer can write Pearl, and **no tool that writes a whole image may
be used for an update**: that is how the Pearl partition is lost. So the builder makes an **update folder**:

```
EFI/BOOT/BOOTX64.EFI        replaces the file on the boot stick's FAT partition (the Pearl partition is not touched)
NACRE/run-<hash>, tr-<hash> onto any ordinary FAT32 stick: the "update stick", read by `wasm install`
```

The new image says once "put the update stick in and run `wasm install`" (as way C says it). **Where the files land:**
on a machine with an internal pool, in that pool (the stick's Pearl need not hold them); on a stick-only machine, in
the Pearl stick, which needs `full-pearl` writing (PS4). Copying from a FAT update stick to the Pearl stick cannot be
done with both in: the FAT stick cannot be read while the Pearl stick is (summary 4), so the path is the internal pool,
or `eject` the Pearl stick, `wasm install` into the internal pool, and put it back. This costs no stage of this note.

**Putting `BOOTX64.EFI` on partition 1 from another computer: not as simple as it sounds.** Windows gives a partition of
the EFI type no letter, and macOS does not mount it by itself *(memory, unverified)*; a person then needs an administrator's
command on both, and Linux may need one too. So "copy a folder from any computer" is **not established**. **Real run 0
(10.3), before PS1 is merged:** put a file on an EFI-type partition 1 from the computers the owner uses. If it is hard,
the alternative is partition 1 as an ordinary FAT32 partition (basic data type) holding `EFI/BOOT/BOOTX64.EFI`: every
system mounts it, but then whether each firmware starts from a partition that is not of the EFI type is another thing
to try *(memory: many do, the specification says the ESP)*, and the rule "a FAT volume plus a Pearl partition is
refused" must learn that a FAT volume with `EFI/BOOT` at its top is a boot partition, not a data one. The note
recommends the EFI type until run 0 says otherwise.

**From Nacre itself.** Nacre can `wasm install` and add files to the Pearl pool; it **cannot replace `BOOTX64.EFI` on
its boot stick**, and nothing of this note reads the EFI partition (decision E). A running kernel that made what the
firmware starts is the danger `docs/design-stick-write.md` 1 closes, and under Secure Boot the signature is made elsewhere
anyway. So "update from Nacre" is: the files land in the pool, Nacre says which file the person must put on the boot
stick from another computer, and the old image runs until then. **Reading the EFI partition, for a new `install` or any
other reason, would be a change of the rule that stays**, so it would be a question of its own to the owner; I do not ask it.

## 5. Question 2: a Pearl stick beside the internal pool

**The fact that decides it.** `full` has no free domain: 16 of 16, threads 63 of 64 *(read)*. A second `files` beside the
first is one domain and four threads that do not exist. And a Pearl stick is untrusted input to whatever parses it.

| Option | What it costs | Faults of the stick and the internal pool |
|---|---|---|
| **A. One service for two pools** | A `Service` holds one `Fs` (`files/src/service.rs`, `Service::new(fs, …)`) *(read)*. A pool table, sessions and handles tagged by pool, restart per pool, a shared budget: a refactor of the most tested program, 1,500 lines and more *(guess)* | **Shared.** A panic, a loop or an exhausted heap in the stick's tree ends the service that also holds the internal pool; its sessions die and the pool reopens as after a crash (`docs/filesystem.md` 17.4) |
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

**`files` is not a drop-in for `usbread`; PS2 must settle four things** (each *read* in review, none built):
(1) **who narrows the session to the partition**: `usbroot` keeps no session and there is no storage manager there, so
`usbread`'s classifying step derives the narrowed session and hands it over before it ends; (2) the **sign of life** that
the supervisor wants within 150 s (`Saver::silent`), which `files` does not send today; (3) for writing, **`usbdisk` is
restarted** with the writer badge, since its badges are made before it starts ("without restarting USB" is true of
`xhci`, not of `usbdisk`); (4) **memory**, below. And a **program can hold one file service only**: the C library keeps
one grant for all `PATH` handles (`posix/libc/src/fd.rs`), so a program handed folders of the internal pool and of a Pearl
stick would ask one service for both. Until that is built, `run` refuses the mix, and PS2 says so.

**Memory of an open pool.** `files` has 6,144 pages (24 MiB), a heap of 12 MiB, the free-space runs held whole, 8
sessions (`root.rs`, `files.rs`) *(read)*; the node cache is 512 nodes (8 MiB) in `docs/design-files-on-disk.md` 7 and
`CACHE_BYTES` 2 MiB in `fs/src/store.rs` now *(check which one `files` uses)*. `usbread`'s share is 1,024 and `usbroot`'s
budget is 6,144 with 256 spare. **A stick's instance of 2,048 pages** (heap 4 MiB) needs 768 more in `usbroot` *(guess;
`HEAP_BYTES` is a constant and must become a parameter of the role)*; the full 6,144 is 5,120 more, 20 MiB. Boots have
256 MiB and the sums of `docs/design-one-kernel.md` 4.3 (81 MiB) take it.

**Size.** The promise is pools to 256 MiB **with a 12 MiB heap** (`docs/design-files-on-disk.md` 7); the largest measured
is 20 GiB on NVMe (`docs/storage-bench-laptop.md`, *measured*), where free table and checker are linear in what a pool
holds. Nothing on USB was measured, and a 4 MiB heap with free runs held whole may not open a fragmented or hostile
pool. So **the largest size is a result of PS2, not a default chosen now**; the builder's 16 GiB is a first value, and
the stick's service may refuse a larger pool in words rather than fail.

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
say "last written by another start, 12 commits newer". **Settled:** the alias file on the internal pool remembers the
newest root sequence seen per pool identifier, and a stick whose newest root is *older* is called "rolled back"
before anything is written to it. It stops a mistake (a clone restored over the stick), not a forger
(`docs/design-volumes.md` 5.3).

**Aliases of a Pearl stick (PS2b).** An alias for a Pearl stick is kept with its kind, `stickpool`, in the alias file; the pool's own aliases and FAT sticks' keep the forms they had. A stick whose pool identifier is the pool's (a copy) is never the pool: it shows no alias and is given none, and the pool keeps its alias whichever is plugged in first. Two consequences for a file that is already there. A Nacre from before this change reads a file with a `stickpool` line as damaged, so none of its aliases work there; it does not replace the file (a damaged alias file is never replaced, and only `unalias all` puts it aside), so going forward again loses no name. And an alias made for a Pearl stick before this change has the kind `pool`, so it says "is not here" for the stick: it has to be dropped first (`unalias NAME`: its name is still taken, so setting it again alone is refused) and then set again.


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
| No `SYNCHRONIZE CACHE`: `UNSUPPORTED` | **The flags do not tell**: `usbdisk` says "volatile cache, flush" for every writable stick, "which may have none" (`docs/design-usb.md` 7.6, `usbdisk.rs`) *(read, by review)* | So, as `usbfat` does: **one `FLUSH` before the pool is opened for writing, and read-only if it fails**. The first instance of `files` does none today (`docs/design-files-on-disk.md` 4). PS4 |
| A write-protected stick says so in `INFO` | The pool opens read-only | — |

If a stick lies, the order limits the damage, and **this is a guess**: the hash tree finds a root whose nodes were not
written and the open steps back to an older root whose nodes the three-checkpoint delay kept. But **a writable open
refuses an older root** when the newest root's trees do not read (`OlderRoot`, `docs/filesystem-format.md` 12, item 14): the
stick then stays read-only until a person runs `nacre-fs rollback --allow-rollback` on another computer. Software cannot
show that a stick is honest; the power-pull series of 10.3 can, for the sticks tried.

## 7. Question 4: partitioning and formatting on Nacre

| Operation | Touches | Needed for |
|---|---|---|
| **Format** a partition of type `NACRE_POOL` (`may_format`, unchanged) | That partition only: labels, rings, first checkpoint | A blank Pearl partition made elsewhere and unfilled |
| **Make a stick**: write a GPT with one Pearl partition, **zero its two label blocks and both rings, and write the pool itself** | The whole table, and about 1 MiB at each end of the new partition | A stick with Nacre alone |

**Why make does not call `may_format`.** That rule wants the whole partition zero when there is no label, and a used stick
is not zero; after a new table it would refuse. The typed ERASE is the consent, so make zeroes the labels and rings itself
(old rings of an earlier Pearl pool must go, or the new pool would be opened as the old) and writes the pool. Data blocks
left behind belong to no root and are free space. The alternative, zeroing the whole partition first, costs the time of
section 4 and is not needed.

**A GPT writer** joins `nacre-gpt`, no system calls, host-tested: both headers, entries, CRCs, protective MBR, 1 MiB
alignment, 512 and 4096, a disk GUID from the entropy source. Its output must pass the strict reader **and a reader
that is not ours**: in CI, `sfdisk --verify` on a Linux runner *(guess that it is there; it is `util-linux`)*. A writer
and a reader by one author agree about their mistakes.

**Which medium may ever be offered.** By construction, not by a check:

- The operation is one program, started by `usbroot`, with a session on `usbdisk` and nothing else. The internal
  drives are served by `block` and `nvme`, which it does not hold; the NVMe driver has no command that formats or
  erases and a gate of one window fixed at build time (`docs/design-laptop-write.md` 1, `docs/design-nvme.md` 5.2)
  *(read)*. "Never the internal drive" is the absence of a capability, **for a drive that is not on USB**: an internal
  disk or a person's backup disk that hangs on USB is a USB disk to `usbroot`, and only the rules below stand between it
  and the command.
- **Refused, with no override:** a stick with an EFI partition; **and the boot sticks people have today**, which are an
  ordinary FAT volume with `EFI/BOOT` or `NACRE.CFG` at its top (or no table at all), since `laptop-stick.py` asks for
  the `EFI` folder "on the top of a FAT32 stick". A person who means to wipe one uses another computer. Whether it is the
  boot stick of *this* start cannot be known (section 4). Nacre makes Pearl-only sticks; the builder makes bootable ones.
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
"Nothing on it" means the first and last MiB are zero; that shortens the question, it never permits a format.

**What a mistake costs.** On the wrong *stick*, its table and first and last MiB; the old files may still be there to
a recovery tool (no `UNMAP` or secure erase is sent) and nobody should rely on either. On a drive that is not on USB:
nothing, it cannot be named. That is why the size is typed and the contents shown.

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

### 7.1 PS4 (a) and (b): the conditions, written before the code

Written against `5f52db60` (`master`, after PS2c). Nothing below is built. Each item says what is *read* in the code and what is new. Where the code differs from the note above, it says **differs**.

**(a) The build `full-pearl` and its gate.** Writes only inside the partition of a pool that is already there. No new write command: the shell still refuses every write to a Pearl stick (`PEARL_READ_ONLY`); (c) lifts that.

1. **The writing right is a pinned badge, not the writer's. Differs from "`usbdisk` restarted with the writer badge".** `nacre_blk::WRITER_BADGE` opens a session of the whole disk (it is not in `needs_pin`, `blk/src/call.rs`), and the driver lets only it write (`may_write`, `usbdisk.rs`) *(read)*. A file service holding it could write partition 1 and the table, which is what this build may never do. So `full-pearl` adds one badge, `PINNED_WRITER_BADGE`, in the same block of top numbers as `PINNED_BADGE`:
   - it is in `needs_pin`: an `OPEN` with it and no pin is refused, and the pin's `write` flag must be set (`Pins::pin` already takes `write`, and refuses it when the disk takes none: `READ_ONLY`) *(read)*;
   - `badge_allows` treats it as `PINNED_BADGE` does: `OPEN`, `INFO`, `READ`, `WRITE`, `FLUSH`, `DERIVE`, `READV`, `WRITEV`; it pins nothing, mints no range, releases nothing *(read for `PINNED_BADGE`)*;
   - `usbdisk`'s `may_write(badge)` becomes "`WRITER_BADGE`, or this badge with a pin whose `write` is set", and every write is checked against the pin's range as reads are *(read: `allows_presented`, `inside`)*;
   - the driver compiled without `stick-writes` is unchanged and answers every write `ReadOnly` *(read)*.
   This is a second badge that may write, bounded to one range, in a build that holds it alone. It is **not** a change of the rule "only the root task makes a capability with a writer's badge and gives it to one client" (`docs/design-usb.md` 7.6): the same holds for it. It is a change of the sentence "one badge may write". **Stop for the owner's word on it** (reported to the coordinator) before code.
2. **Who may hold it.** Only the root task makes a capability that carries it (as for `WRITER_BADGE`), derives it once per stick for the stick's file service (`start_service`, `usbreader.rs`), and deletes its own copy when the service has it. The shell, programs and `usbread` never hold it. The file service holds it on its one session. Nobody else can pin: `PIN` is taken only on the endpoint badged `SHUTDOWN_BADGE`, which only root holds, and a pinned session "pins nothing" *(read: `blk/src/call.rs`)*. In every other build the badge does not exist in the image (see 4).
3. **What the pin is.** Root asks the driver to pin the badge (`PIN`'s fourth word, 1, keeps write) to the Pearl partition that `usbread`'s strict reader reported (`report.start`, `report.blocks`: the entry of type Pearl, never the boot partition, never the table; `docs/design-pearl-sticks.md` 3). Root checks before it asks: the range is inside the disk, does not start below the first usable block of the table, does not overlap any other entry, and is not partition 1. The driver checks the range is inside the disk (`Pins::pin`). If any check fails, root pins the **reading** badge as today and the stick is served read only. Root decides; the file service cannot widen it (a session that holds a pin is never widened: `Pins::pin` refuses a badge with a live session *(read)*).
4. **What the gate compares.** The gate is an image check and a runtime check, and both must hold.
   - *The image* (`check_full_image`, `scripts/laptop-stick.py`, the matrix's own check): bytes of the kernel image against marks, as `full` is checked today *(read)*. `full-pearl` must hold exactly one `PEARL_WRITE_MARK` line (new: `nacre-pearl: writes inside an existing pool only;`), must hold `USB_STOR_WRITE_MARK` (the driver's write code is there), and must hold none of: `usbfat` and `NACRE.RPT` (`USB_WRITE_MARKS`: no FAT stick is written), the NVMe write and zeroing marks, the crash, hook and stop marks, and `MAKE_MARK` and `GPT_WRITER_MARK` (new, reserved now for PS6: the make program's text and the GPT writer's; no code holds them yet, and the matrix proves the refusal by handing the check an image with each). `full`, `full-nvme-write`, `full-save` and every other build must hold **no** `PEARL_WRITE_MARK` and no `PINNED_WRITER_BADGE`'s text mark (`nacre-pearl-badge;`, put beside the badge's use). The two lines are in the image only if the code that uses the right is.
   - *At run time*, root compares the partition's entry to the pin it asks for (3) and the stick's own answers: `INFO` says it is not write protected, and the one `FLUSH` of 6 passes. Anything else is read only, said on the console with the reason.
   - The check on the written image is `laptop-stick.py --full-pearl`, and the matrix runs the same check on its own `full-pearl` kernel before any boot. `full` and the other builds are proved as today, plus the new refusal of the two new marks; their images are unchanged (same marks, no new line).
5. **The pool opens for writing only on a stick that is not written elsewhere.** The check of "last written by another start" belongs to (c), before the first write. In (a) nothing is written, so the pool is opened for writing but no commit is made. What is **not** yet known and is a boot condition of (a): **opening a clean pool for writing writes nothing** (no recovery, ring or label write at open). The boot `x86-full-pearl-open` plugs a stick, lets the service open it writable, runs the reads of `x86-full-pearl-read`, and requires the image **byte for byte unchanged** and `nacre-fs check` clean. If the engine does write at open, that is a finding, and the way to avoid it is a **stop for the owner** (the format or the engine's open changes).
6. **One `FLUSH` before the pool is opened for writing, and read only if it fails.** The file service makes it (as `usbfat` does *(read)*), on its own session, before `run_service`. `FLUSH` is `OK` only after `SYNCHRONIZE CACHE` passed (`docs/design-usb.md` 7.6). `Unsupported`, an error or a timeout: the service says so (`files: the stick did not flush: read only`), opens the pool read only (`Some(false)` and the engine's read-only open, as for an older root), and root is told through the same notification bit that says the service is served read only, so that `volumes` says "read-only" and (c)'s commands refuse. Tested on the host (the decision is a function of the answer) and, for the unsupported case, on a boot with a stick image whose cache flush QEMU is made to refuse if the matrix can do it; otherwise **said in the PR as host-tested only**.
7. **Partition 1 and the table.** The boot `x86-full-pearl-open` compares the whole stick image before and after, and the host runs `nacre-fs check` on it. The driver's refusal of a write outside the pin is tested on the host on `Pins`/`admit` (block 0, the last block before the partition, the first after it, a range that straddles either end, overflow) and by `usbdisk`'s unit tests where it has them.

**(b) `eject NAME` and `off`.**

1. **`eject NAME` is the shell's request and root's act.** The shell cannot end a service. The shell names the volume (a Pearl stick's name, as `volumes` shows it; a FAT stick, the pool or an unknown name is refused with its own words: the pool is not ejected, `off` is its way). It asks root by the shell's existing link; root finds the stick by name (the alias rule of `docs/design-volumes.md` applies: a name is the stick's or nothing) and does, in this order:
   1. the stick's file service stops accepting new sessions (an `OPEN` answers `LATER`, then `GONE`), and the calls in flight get their answer or `GONE`; open transactions are aborted, as for a pull *(read: "A program with an open file")*;
   2. `user::files::finish(grants, generation, until)` makes the pool durable: a final checkpoint, each flush passing `SYNCHRONIZE CACHE` *(read: `user/src/files.rs`, used for the pool's `off` in `supervise_storage.rs`)*. The answer is `Durable`, or `TakesNoWrites` for a stick served read only: then there is nothing to make durable and the stick is said safe as soon as the service has ended;
   3. root ends the stick's service and revokes what it derived (the same end as a pull, so a program holding a folder gets its error at the next read: 2c's rule);
   4. only then: `safe to remove NAME`. If 2 fails or gives up at `until` (`LOST`, an error, no answer), root says `NAME: not safe to remove: the last changes may not have reached the stick (why)` and the stick's service **goes on serving**: a failed eject loses nothing more than no eject would.
2. **`off`** does the same for every Pearl stick, one after another, **before** the internal pool's `finish` and before "safe to power off"; a stick that fails is named in the line before it, and `off` still goes on (power is going: what cannot be made safe is said, not waited on beyond `until`). **Differs from the note only in** saying that `off` does not stop for a stick that fails.
3. **After an eject the stick is not served until it is plugged in again** (a returning stick is a new attachment, `docs/design-volumes.md` 5.4): it is not served again by itself, or the next `volumes` would show a stick the person was told to remove. Root keeps the port's state "ejected" until the stick's removal is seen, and a stick that stays in is not served again. **New, and decided here**: it is the smallest rule that makes "safe to remove" true.
4. Boots: `x86-full-pearl-eject` (`eject` on an untouched stick: `TakesNoWrites` or `Durable`, the service ended, the image byte for byte unchanged; a program reading a folder gets its error; `volumes` no longer lists it; the stick unplugged and plugged again is served as a new attachment; `eject` of the pool, of a FAT stick and of a name that is none refused). `off` with a stick in: the order of the console lines (stick before pool) and "safe to power off" last. The cases that need a writing build (a final checkpoint that has something to write) come with (c).

**Which points of the note the code already differs from** (all stated above): the writer badge (a, 1); that the gate has a run-time half (a, 4); that `eject` of a stick that is read only says "safe" after ending the service, with nothing to flush (b, 1); and that a stick stays unserved after an eject (b, 3). The note's section 6 says "a checkpoint on `eject`": it is made, through `files::finish`, and is a no-op for a stick that took no write.

**Stops for the owner** found while writing this, not decided here: (1) the second writing badge (a, 1): a change of "one badge may write"; (2) if opening a clean pool for writing does write (a, 5): a change to the engine's open or to the format.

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
5. **Bootstrap segments in the root record.** The segment table lies in the pool tree, whose nodes have virtual
   addresses that need the table to be found: the root must carry the first segments (`docs/filesystem.md` D6).
6. **A lasting record of who was missing.** A mirror whose halves are each opened alone and written gives two histories
   with equal sequence numbers; "a root counts when every present member has it" allows that. A degraded writable open
   needs a record, in the root, of which member was absent and at which sequence.
7. **Making an existing pool a member is not cheap**: both labels, "written once" today, are rewritten, and its data
   area is not cut in 64 MiB segments.

A one-device pool stays **byte for byte version 1**, as a pool without marked files did when `FILE_FLAGS` came
(`docs/filesystem-format.md` 12) *(read)*. An older build refuses a joined pool and never misreads it. The format note
is written and accepted before any code; I have not drafted it.

**Concatenate or mirror.**

| | Concatenated (a larger store) | Mirrored (the same data on two) |
|---|---|---|
| Capacity | The sum | The smaller |
| Loss of one part | With one metadata copy **the whole pool may go**: tree nodes are spread over both. With two copies on two members the names stay readable, files whose data lay on the lost part say so, the pool opens read-only | Nothing lost; degraded |
| Speed | A durable write waits for the slowest member (roots on all) | The same, for both copies |
| Starting with a part missing | Refuse with one copy; read-only degraded with two | Writable degraded is possible, but the absent copy is stale: each segment needs a copy generation, and a returning part is **resynced whole** (a 16 GiB stick about 9 minutes at the assumed 30 MB/s) *(guess)* |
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
chosen (decision C), (b) F2's metadata copies built, (c) a machine with two internal drives, (d) the format note
accepted. The first form: **two or more fixed drives, concatenated, metadata on two, read-only degraded open**;
mirrors per segment after. Removable parts never (decision A).

## 9. Question 6: copying between pools, and history

**What there is.** `copy NAME:path NAME:path` reads from one volume's service and writes to the other's, one session
on each (`docs/design-volumes.md` 7, 8) *(read)*. The destination's commit is its own: **one new version** stamped by the
destination's clock; the source's versions stay in the source.

**Settled.** Keep it: `copy` takes the newest version and says "history stays behind". The file's two
marks, `NO_HISTORY` and `NEVER_PURGE`, are carried at creation, since `NO_HISTORY` cannot be set later
(`docs/filesystem-format.md` 12, item 16) and they are a statement about the file; the answer names them. It refuses
before starting when the destination's free space (`INFO`, free plus waiting) is less than the source needs: a small
stick's pool keeps history too.

**Carrying history is not a copy.** Versions live in commits with times; a destination would stamp replayed ones with
its own time, and a history writable with any time is no history. The honest form is the one ZFS uses *(memory)*:
**send commits**. The source's `diff` of commits *a* and *b* (F1 has it *(read)*) is a stream; the destination volume is a
replica that accepts only that stream, in order, keeping the source's commit identifiers and times, marked "replica of
pool X volume n, up to commit c".

**What it is worth on a laptop with one drive, in one sentence:** a backup stick that holds every version up to the last
time it was plugged in, updated by sending only what is new, and a restore path if the drive dies, which mirroring
cannot give a machine with one drive (it needs two at once, and a stick in a mirror makes every write wait for the
stick). **I take that to be the real profit of "joining" for you.** Honest size: about 2,000 lines of code and 2,000 of
tests *(guess)*, because the receiving side is new (a receive request in the file service, a replica mark in the volume
record, whose flags are "none defined" today (`docs/filesystem-format.md` 5.1): a small format addition, `compat`, to be
written as a note first) and a commit's identity must be kept in a field, since its pointers cannot be the same on
another pool. Until then a plain `copy` of a folder gives a backup **without** history (whether the shell's `copy` takes a
folder was not checked). **Recommended: build it before Nacre makes sticks** (decision B): the builder already makes
sticks, and backup is the use that a second stick has.

**History on a stick** (decision F). History is on by default (`docs/filesystem.md` 26.1) and there is no encryption
yet (F2). A removed file **stays readable in older versions** for whoever holds the stick until retention drops it, and
the default tiers keep one a week for a year. A stick is the thing that gets lost. So: history stays as decided, the builder
has `--no-history` (four retention tiers zero), and `volumes` says for a Pearl stick "history: on, older versions are on
this stick". `purge` comes with F2.

## 10. Stages, tests, and real runs

### 10.1 Stages

Each is one pull request. Lines are *(guess)*, code then tests.

| Stage | Change | Lines | Needs |
|---|---|---|---|
| PS0 | This note accepted or changed | — | The owner |
| PS1 | **The first stick**, after run 0. GPT writer in `nacre-gpt`; `nacre-fs`: partition offset, `put-tree` in one transaction, a stick image; `laptop-stick.py --pearl` (ESP, Pearl with the wasm files under their `.nacre/wasm/` names, `--pearl-size`, `--no-history`; refuses an image that does not fit the ESP; makes the update folder; prints "copy the folder, do not write an image") | 600 + 900 (Rust), 150 (Python) | PS0, run 0 |
| PS2 | **A Pearl stick, read-only**, with the four things of section 5: the narrowed session, the sign of life, memory (`usbroot` +768 pages), and `run` refusing a mix of two file services. `usbread` classifies (FAT, EFI only, Pearl, mixed); `usbroot` starts `files` in its place; heap and budget as role parameters; `volumes` shows the kind; the count goes to the stick's port. **Here the largest pool size is measured** | 700 + 800 | PS1 |
| PS3 | *(no stage)* Updating the runner and translator is `wasm install` of the wasm note's T3, from a Pearl or FAT volume. Nothing is added here; PS2 only has to make the Pearl stick a volume it can read | — | wasm T3 |
| PS4 | **Writing and `eject`.** `full-pearl`: `usbdisk` restarted with the writer badge; **one `FLUSH` before the pool opens for writing**; a checkpoint on `eject`; the `off` change; "rolled back" and "last written elsewhere" | 500 + 700 | PS2 |
| PS5 | **Backup by sending commits** (section 9), with its format note first | 2,000 + 2,000 | PS4 and the owner's go |
| PS6 | **Nacre makes sticks.** `full-pearl-make`: the make program, the question, the format; `--full-pearl-make` and its refusals | 650 + 900 | PS5 (decision B) and the owner's go for the build |

**Left for PS2c** (reading from a Pearl stick beyond `files` and `show`): `copy` from a Pearl stick to the pool, `run` of a program on it,
and folders of it handed to programs, each with the conditions the PS2c pull request states. One of them is about `.nacre`: the wasm
engine hides the name `.nacre` wherever it is in a tree handed to a program (`wasm/engine/src/path.rs`, `HIDDEN`), whichever volume the tree is
of. A stick's `.nacre` is an ordinary folder for every shell command and is never read as the owner's list, policies, translations or
settings (those are read through the shell's own pool grant, 2b's boot step checks it), so **whether a program handed a stick folder may see a
`.nacre` in it is a decision of PS2c**, taken in its third part (below: hidden, on the stick as on the pool): hiding it there hides the stick owner's data; showing it leaves the engine with no hidden name on a stick.

### 10.2 Tests

**Host** (pull requests, seconds): the writer against the strict reader at 512 and 4096, every field mutated; the
classification of layouts (ESP plus Pearl; Pearl only; Pearl plus FAT; two Pearl; blank Pearl type; lying or overlapping
tables); the question of section 7 as a table; make refuses the boot sticks of section 7 and zeroes old rings; `put-tree`
makes one commit and `check` passes; the GPT fuzz target extended to the writer's output.

**QEMU**, boot lines in the daily matrix, a stick as `-device usb-storage` on an image from PS1:

| Line (proposal) | Checks |
|---|---|
| `x86-full-pearl-boot` | The image boots through UEFI from the stick's ESP, Secure Boot off and on (the signed-boot test keys); the boot stick pulled at the prompt: the system goes on |
| `x86-full-pearl-read` | A file reads; **the image is byte for byte unchanged**; pulled in the middle of a read and put back; a clone with the same label gets a second name; the service killed by seed: counted against the port, `xhci` not restarted |
| `x86-full-pearl-write` | Commits, `DURABLE`, `eject`; the host runs `nacre-fs check` and shows that **nothing outside partition 2 changed** |
| `x86-full-pearl-pull` | Removed through the monitor during a 2 MiB throttled write, as `x86-usb-write-pull`: old or new, never broken; put back it opens; clients got `GONE` |
| `x86-full-pearl-crash` | The crash harness of `docs/design-files-on-disk.md` 6.1 on a stick, three kills a run, seed printed. **QEMU's kill is not a power cut**: the host keeps what the guest did not flush (`docs/design-usb.md` 7.5), so loss of unflushed writes rests on the engine's host power-cut harness |
| `x86-full-pearl-update` | With the wasm note's T3: the new image's folder applied by the host (EFI file replaced, `NACRE/` on a FAT stick); the image says the runner is missing; `eject`, the FAT stick in, `wasm install`; the old files are kept (two versions) |
| `x86-full-pearl-make` (PS6) | A blank disk, `make-stick`: the GPT passes the strict reader and `sfdisk --verify`; a disk with an EFI partition refused and unchanged; the internal virtio disk is not offered; a wrong answer changes nothing |
| `x86-full-pearl-isolate` | A stick built to make its service panic: the internal pool's files read before and after, its generation unchanged |


### 10.3 Real-stick runs the owner would do

Each needs the owner's word first, as the laptop runs did (`docs/design-laptop-write.md`). Run 0 comes before PS1.

0. **Can a person put a file on partition 1?** On each computer the owner would use (Mac, Windows, Linux), with a stick
   whose partition 1 has the EFI type and one with an ordinary basic-data FAT32 partition: can `EFI/BOOT/BOOTX64.EFI` be
   replaced with a file manager, or does it need an administrator's command; and does the firmware start from each.
1. **Boot the new layout** on the PC, Secure Boot on and off: does the firmware start partition 1 with a second partition
   behind it. Then look at the stick on the other systems the owner uses.
2. **Read a Pearl stick** (PS2): the volume appears, a file reads, the stick is unchanged (a hash of the partition taken
   before and after on another computer).
3. **Update by copying the folder** (after run 0's answer): `BOOTX64.EFI` replaced, the Pearl partition still there
   afterwards (`nacre-fs check`), `wasm install` from the update stick.
4. **Write, eject, pull** (PS4) with at least two makes of stick, one cheap: pulls at random during writes, then
   `nacre-fs check` on another computer each time. This is the only test of whether a flush is honest; a stick that fails
   is named and not used.
5. **Make a stick** (PS6), on a sacrificial stick only.

## 11. What is not verified

- Any USB speed, and every time in minutes above (assumed 30 MB/s); all line counts; whether the shell's `copy` takes a folder.
- Whether a person can put a file on an EFI-type partition from a Mac or Windows PC (run 0); that nothing reads the boot
  stick after start; what other systems offer for an unknown partition type; that every firmware starts an ESP with a
  second partition behind it; `sfdisk` on the runner; `nacre-fs` on a raw disk on Windows.
- The stick instance's budget, pools beyond 20 GiB, any pool on USB, which sticks flush honestly, and which node cache
  `files` uses.

**PS2c, in three pull requests, each of which writes nothing to a stick.** The conditions, so that a later one is read against them:

1. **`copy` from a Pearl stick** *(built)*: the file is read through the stick's own file service and written through the pool's, two grants in
   `storage::copy`. It is whole or not there: a copy not finished when the stick is pulled (or when a read fails) is dropped (`Incoming::abandon`),
   and the error is said under the stick's name; an error of the pool's side is said under the pool's. The "that is the file itself" and
   "reserved name" tests are about one file service alone, so they are skipped only when the two grants are different services. The file's
   `NO_HISTORY` mark is carried, as for any copy. A stick's `.nacre` is an ordinary folder here: its files are copied like any others, and none of
   it is read by the shell as a list or a policy (PS2b).
2. **`run` from a Pearl stick**: the program's bytes are read once, whole, through the stick's service, and what is run is what was read (as for
   a FAT stick's, `super::stick::read_program`), so a stick changed during the start cannot change what runs. A remembered policy or a
   translation is not kept for a program on a Pearl stick until the stick has an identity a policy can name (`whereis` says only "pearl" today).
   A stick's `.nacre` is never a source of a program, a library, a policy or a translation.
   **A plain WebAssembly file (`.wasm`, a component or a core module) on a Pearl stick is refused for now, not for good**: it is not built yet. Its translation is kept in the pool under
   the component's hash and started under a policy, and both need a name for where the file is that a stick does not have yet. Until then the
   refusal says "copy it to the pool", which works today (part 1) and gives the component the pool's name and its ordinary policy.
   A component that is already compiled (native code, a program like any other) does start from the stick, as from a FAT stick: nothing of it is kept.
3. **Folders of a Pearl stick handed to programs**: READ only (no write or create grant is ever made from a Pearl service). A program handed
   folders of two file services is refused while the grant-per-path rule of `posix/libc/src/fd.rs` holds, and the refusal holds also for a
   remembered permission (it is checked when the permission is used, not only when it is made). The wasm engine hides `.nacre` wherever it is in a
   tree handed to a program (`HIDDEN`), on the stick as on the pool.
   *(built)*: the folders are one grant of the stick's own file service, derived for reading only (`storage::grant` on the place's capability), so
   the program's handles are the same as for the pool's folders. The top of the stick and its `.nacre` are not handed over by name. Each place
   the shell makes holds a capability of its own, derived from the one grant the root task gives, so that several places (a program's folders
   and the program) are held at once. A run with a policy is refused, and so is a mix of the pool's and a stick's folders, before anything
   is granted.
   **What a running program sees when the stick is pulled out:** its next call on the folder fails (the service is ended, and the root task
   revokes what it derived), so it gets an error at its next read, never a wait without end, and it can still end by itself or be ended.
   `startcheck reading` shows it in the boot: the read after the pull fails, and the program exits with 3. The shell's own `files`, `show`, `run`
   and `copy` on a stick that was pulled say that the stick was pulled out or failed, and what to do, and never that 'the file system failed'
   (which is the pool's wording); only the pool's service says 'the pool failed'.
   A program that ran before the pull does not get its folder back when the stick returns: the new service is another instance, and it numbers
   its grants from its own instance (root counts the stick services it starts in a boot), so that the end of an older program cannot take
   the folder of a newer one.
