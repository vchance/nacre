# Saving a file from the shell to a USB stick

Status: **proposed**, 2026-12-27. Nothing here is built.

## To decide

**What it gives.** `save <file> <name>` at the shell of `full` puts one of Nacre's files on a stick as a new file
that another computer can read. Today `full` only reads sticks (`docs/design-one-kernel.md` 3, 9).

**What it gives on the laptop today: nothing.** `full` has no files on a PC: they need a virtio disk
(`README.md:152`, `:156`). Until `full` has a disk driver there, or some other place to keep files, this works in
QEMU only.

**What it costs.** About 1 100 lines of code and test, and six or so boots. The kernel that has it holds code that
can write a stick, which `full` today does not. One more program image (the limit goes from 17 to 18), and the
last free capability place of the USB supervisor, unless stage 1 finds another.

**Recommendation.** Accept the design; build it after `full` has files on the laptop. A separate program, `usbput`,
is started for one save, takes `usbread`'s place, and is ended with it. It only adds a new file, only on a stick
with `NACRE.RPT`, never on an EFI system partition.

**Questions for the owner.**

| | Question | Recommended |
|---|---|---|
| 1 | Build now, or after the laptop has files? | **After.** The `fat` and protocol parts (stage 1) lose nothing by being done earlier |
| 2 | Does `NACRE.RPT` also allow saving files, or should that take a second mark? | **The same mark.** It already means "Nacre may add files here", and only a person at the shell can ask |
| 3 | In `full`, or in a kernel of its own (`full-save`) first? | **`full-save`** until a run on the laptop has passed, then folded into `full` |
| 4 | Root folder only, or also folders that exist? | **Root only.** A new file in `EFI/BOOT/` can make a stick start a computer |
| 5 | Largest file in the first version? | **4 MiB**, held in memory before the stick is touched. More needs stage 5 |

## 1. Who may write

`usbdisk` lets one badge write (`nacre_blk::WRITER_BADGE`); every other client has a read-only disk
(`docs/design-usb.md` 7.6). The root task makes that badge, and `usbfat` holds it, only in the write kernels. In
`full` nobody does, and `usbdisk` is built without any write command.

| Program | Holds | Does not hold |
|---|---|---|
| Shell | The stick endpoint, as today. Its file grant | Any block session. It asks; it cannot write a sector |
| Programs the shell runs | Nothing of the stick, as today | |
| `usbread` | As today: a session that reads. Its code has no write (`stick/src/disk.rs:10`) | The writer badge |
| `usbput` (new), for one save | The one session that may write; `RECEIVE` on the stick endpoint; a signal that says it is alive | Devices, files, console |
| `usbroot` | As today, and the `usbput` image | A session kept for itself |

**Reading alone stays the default** because the right does not exist between saves: there is no program that holds
it. A save goes so:

1. The shell calls `SAVE` on the stick endpoint. `usbread` answers "wait" and signals `usbroot`.
2. `usbroot` ends `usbread` and `usbdisk` (a planned end, **not** counted against the port), then starts `usbdisk`
   with the writer as its only client, and `usbput` on it. `Clients::Saver` in `root/usbdisk.rs:261` is that
   shape already. Calls that arrive meanwhile are answered "wait", not "no stick".
3. The shell calls `SAVE` again, then sends the file in pieces from its own buffer, then `COMMIT`.
4. `usbput` answers. `usbroot` ends both and starts `usbdisk` and `usbread` as before.

The driver is started again rather than given a second client, because its badges are all made before it starts
and `usbroot` has no place to keep a spare one.

**What an attacker gets.**

- A `usbread` broken by a stick can ask for the switch. `usbput` then waits for a call only the shell can make,
  and is ended when none comes.
- A `usbput` broken by the stick's contents can write **anything to that stick**, over every partition: the
  narrowing of its session to one partition (7.5) guards against its bugs, not against its capture. It cannot reach
  another disk. It sees the file being saved.
- Whoever types at the shell, a hostile USB keyboard on the named port included, can copy any file the shell can
  read to a marked stick.

`usbput` is a new program, not a flag of `usbread`, so that the program that parses every stick put in has no
write path at all. It is not `usbfat`, whose messages carry 24 bytes each, take printable text only, up to
256 KiB, and name files `.TXT` (7.5): those limits are right for untrusted senders and wrong here.

## 2. Which stick, and what is written

The rules are `usbfat`'s, in code that exists (`nacre_report::choose`, `report/src/save.rs:71`):

- exactly one FAT32 volume on the stick with `NACRE.RPT` in its root;
- never an EFI system partition, marked or not. A stick made by `scripts/laptop-stick.py` is refused; an MBR stick
  onto which `EFI` was copied is written if marked (`docs/design-usb.md` 10.7);
- not write-protected, not dirty, and it can flush.

**How the user says so:** by making the empty file `NACRE.RPT` on another computer, once. Nacre never makes it.

`full` serves one stick at a time (`docs/design-one-kernel.md` 3.6). A boot stick left in its port is readable, so
it keeps that one place; pull it before putting in the stick to save to.

**The name** is the one the user gives: 8.3, letters and digits, root folder (`fat` gives new files no other,
`docs/fat.md`). `save build.log BUILD.LOG`. There are no long names; `my-notes.txt` needs another name.

**Never replace, never delete.** The only call is `Volume::create` (`fat/src/install.rs:88`), which refuses a name
that is taken, by a short or a long name. No number is added for the user: the shell says the name is taken.
`install` stays behind `own-volume`, which `kernel/build.rs` refuses any program but `esp`.

The shell reads the whole file and sends it before `usbput` writes a block, so a file that cannot be read, a
Ctrl-C or a dead shell leaves the stick as it was. After `COMMIT` there is no interrupting. The answer is
"saved" only after the flush and a read-back that matches, as for a report. A read-back may come from the stick's
cache (7.5).

## 3. A pulled stick, or power cut

From `docs/fat.md` ("After a power cut"), which `fat/tests/power.rs` tests by cutting at every write and losing
any write not yet flushed:

| When | On the stick | The shell says |
|---|---|---|
| Before `COMMIT` | Unchanged | Not saved |
| Writing, before the commit of the directory entry | No new file. Volume marked dirty; maybe clusters that belong to no file | May be (the answer is lost) or not saved |
| After the commit, before the volume is marked clean | The whole file. Volume dirty | May be saved: check the stick |
| After "saved" | The file, volume clean | Saved |

In every case the other files are as they were. A dirty stick is refused from then on until another computer has
checked it. Two things `fat` cannot promise: that a sector is written whole, and that the stick's flush means it. A
torn directory sector can damage other files' entries.

## 4. Room

Against `docs/design-one-kernel.md` 10.4:

| Limit | Today | With this |
|---|---|---|
| Images (`abi/src/lib.rs:1262`) | 17 of 17 | 18: `MAX_IMAGES` raised. The shell is given every image not named, so it must be named |
| Domains (16) | 15 at most | The same: `usbput` takes `usbread`'s place |
| `usbroot`'s places (32), fewest free | 1 | **0**, for the image. See below |
| Root's places, fewest free | 1 | Not known: it holds one more image until the hand-over. Measured in stage 2 |
| `usbroot`'s pages (6 144) | `usbread` 1 024 | `usbput` needs about 2 048 for 4 MiB: 7 168, 4 MiB more |
| `xhci` sessions (3) | 3 | The same |

A capability that cannot be made ends USB, the keyboard with it (10.4), so "0 free" is not acceptable if it is
also wrong by one. Stage 2 must find a place first. If it finds none, the writer goes into the `usbread` image,
chosen by its argument: no new image or place, and the badge is still the only thing that can write. The cost is
the property that the program reading every stick has no write code.

## 5. Build and tests

`full-save` is `full` with `usbdisk`'s `write` feature and `usbput`. `kmain.rs:39` (`full` not with `usb-write`)
stays; `scripts/test-matrix.py:689` learns the one new kernel that may carry the write marks, and `full` must
still carry none.

- **Host:** the new messages from both sides with hostile answers (as `stick/` has), `usbput`'s choice and
  refusals over volumes built by hand, the fuzz target for the server.
- **Boots (x86, QEMU),** each comparing every stick's whole image, so that nothing but the new file changes:
  a save that works, then `stick` and `copy` still work; no mark; name taken; EFI system partition; write
  protected; full; pulled during the transfer and during the write; `usbput`, `usbdisk` and `xhci` ended or hung;
  another stick exchanged between `SAVE` and the switch (written only if it is marked too); keyboard typing
  throughout.

## 6. Stages

| | Stage | Lines, code + tests |
|---|---|---|
| 1 | The messages (`SAVE`, `PUT`, `COMMIT`) in `stick/`, and `usbput`'s logic on `choose` and `create`. Host only | 300 + 350 |
| 2 | `usbput`, the switch in `usbroot`, `full-save`, the shell's `save`. The free place, measured | 350 + 100 |
| 3 | The boots of section 5 | 0 + 400 |
| 4 | A run on the laptop, once it has files. The owner starts it | |
| 5 | Only if wanted: larger files. `Volume::create` takes all the data at once (`fat/src/install.rs:203`); it would take it in pieces, and a source that fails before the commit would have to leave the volume clean | 150 + 250 |
