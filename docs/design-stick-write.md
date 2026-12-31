# Saving a file from the shell to a USB stick

Status: **accepted** by the owner, 2026-12-31, with the recommended answers below. Written 2026-12-27; checked
against `b70a0ce7` and corrected 2026-12-31 (section 7 says what changed). Stages 1 to 3 are to be built; stage 4
waits for the owner.

## Decided

**What it gives.** `copy <file> NAME:<FILE.TXT>` at the shell of the kernel `full-save` puts one of Nacre's files on
a stick as a new file that another computer can read. `full` only reads sticks, as before.

**What it gives on the laptop.** The files of its Nacre partition can be read by `full`, so also by `full-save`,
which cannot write that drive. A kernel that writes both the drive and a stick is not part of this.

**What it costs.** About 1 200 lines of code and test, and some ten boots. `full-save` holds code that can write a
stick, which `full` does not. One more program image; nothing in the kernel's interface changes.

A separate program, `usbput`, is started for one save, takes `usbread`'s place, and is ended with it. It only adds a
new file, only on a stick with `NACRE.RPT`, never on an EFI system partition.

| | Question | Decided |
|---|---|---|
| 1 | Now, or after the laptop has files? | It has them. **Now** |
| 2 | Does `NACRE.RPT` also allow saving files? | **The same mark.** Nacre never makes it |
| 3 | In `full`, or in a kernel of its own? | **`full-save`** until a run on the laptop has passed |
| 4 | Root folder only? | **Root only.** A new file in `EFI/BOOT/` can make a stick start a computer |
| 5 | Largest file in the first version? | **4 MiB**, held in memory before the stick is touched |

## 1. Who may write

`usbdisk` lets one badge write (`nacre_blk::WRITER_BADGE`); every other client has a read-only disk
(`docs/design-usb.md` 7.6). In `full` nobody has that badge, and `usbdisk` is built without any write command.

| Program | Holds | Does not hold |
|---|---|---|
| Shell | The stick endpoint, as today, and the save endpoint. Its file grant | Any block session. It asks; it cannot write a sector |
| Programs the shell runs | At most folders of the stick to read (`stick/`, `GRANT`), as today | Any way to ask for a save: only badge 0 may |
| `usbread` | As today: a session that reads. Its code has no write (`stick/src/disk.rs`). One signal more | The writer badge |
| `usbput` (new), for one save | The one session that may write; `RECEIVE` on **the save endpoint**, which is its own; the signals below | The stick endpoint, devices, files, console |
| `usbroot` | As today, the `usbput` image, and `RECEIVE` on the save endpoint, to refuse calls while no `usbput` runs | A session kept for itself |

**Reading alone stays the default**: between saves no program holds the right to write. A save goes so:

1. The shell opens the stick, as for every command, and finds that `NAME` is it. It calls `SAVE` in that session.
2. `usbread` refuses at once what it can see: no mark, not put away cleanly, **a program that holds folders of the
   stick** (below). Else it answers `Ok`, signals `usbroot`, and answers every later call "the stick is being
   switched".
3. `usbroot` ends `usbread` and `usbdisk` (a planned end, **not** counted against the port), then starts `usbdisk`
   with the writer as its only client (`Clients::Saver`), and `usbput` on it. Meanwhile it answers calls "being
   switched", not "no stick".
4. The shell gives its session with `usbread` up, buffer and all, and calls `BEGIN` on the save endpoint, with a new
   buffer, until `usbput` takes it: the name, the size, and what tells the volume from others. It sends the file with
   `PUT`, in pieces, and then `COMMIT`, there alone.
5. `usbput` answers and signals `usbroot` that it is done. `usbroot` ends it and the driver, and starts `usbdisk` and
   `usbread` as before. This too is planned; a `usbput` that ends by itself is counted, as is one not done 5 minutes
   after its start.

The driver is started again rather than given a second client: its badges are all made before it starts, and a spare
one kept by `usbroot` would be a right to write that outlives the save.

**A program that holds a folder of the stick** would lose it: a grant is its `usbread`'s and dies with it. So a save
is **refused while there is such a grant**: "a program holds folders of this stick: end it first". `usbread` decides
this, as it knows the grants. If a program's grant ends some other way (the stick is pulled), its next call is
answered `NoGrant` or `NoStick`, as today. It never reaches another stick, as no later `usbread` knows its number.

**What an attacker gets.**

- A `usbread` broken by a stick can ask for the switch. `usbput` then waits for a call only the shell can make, and
  ends when none comes in 30 s. It can also say yes to `SAVE` and stay: the shell's `BEGIN` then finds nobody, and
  nothing is saved, which is said. **It sees neither the file nor its name, and cannot say "saved"**: it has no
  capability for the save endpoint, and its copy of the shell's buffer is taken back before the new one is made.
- One that says yes and then tells `usbroot` nothing leaves the shell waiting, which it says, for up to three minutes.
- **What stays:** a stick may capture `usbput` too, as it reads the same FAT with the same code. Then it can lie about
  that one save, and see all files of it. It reaches nothing else.
- A `usbput` broken by the stick's contents can write **anything to that stick**, over every partition: the
  narrowing of its session to one partition (7.5) guards against its bugs, not against its capture. It cannot reach
  another disk. It sees the files being saved.
- Whoever types at the shell, a hostile USB keyboard on the named port included, can copy any file the shell can
  read to a marked stick.
- Whoever made a copy of a stick, label and identity and mark, gets what is saved to it (`docs/design-volumes.md`
  5.3). A name proves nothing.

`usbput` is a new program, not a flag of `usbread`, so that the program that parses every stick put in has no
write path at all. It is not `usbfat`, whose messages carry 24 bytes each, take printable text only, up to
256 KiB, and name files `.TXT` (7.5): right for untrusted senders and wrong here.

## 2. Which stick, and what is written

**The command is `copy`**, as `docs/design-volumes.md` 8 decided, not `save`: `copy build.log NACRE-4F2A:BUILD.LOG`,
`copy build.log photos:` to keep the name, or `copy build.log notes.txt photos:` for several (section 3). The source
is a file of the pool; one on a stick is refused, "copy it to Nacre first", as its reader ends for the save. `write`,
`fetch`, `remove`, `rename` and `folder` on a stick stay refused. `volumes` says of a stick in `full-save` "new files only, with copy" or "read-only: it has no NACRE.RPT".

**Which stick is meant.** One stick is served at a time, and `NAME` or an alias is looked up among the volumes that
are there, as in every command: an unknown name, an absent alias, or a name two volumes have is refused. A path with
no name never means a stick. From there on the save is tied to that stick in three ways:

- `SAVE` carries the session number, which is of one `usbread` and so of one stick as it was put in;
- `usbroot` starts `usbput` only on the port **and the connection** that `usbread` had. A stick taken out and put
  in, or another one that waits, ends the save;
- `BEGIN` carries the volume's identity as `usbread` found it (serial, sizes, GUID, label); `usbput` compares it with
  the volume it chose, at `BEGIN` and at `COMMIT`.

**Before a change** the rules of `docs/design-volumes.md` 5.4 hold: a stick put in again since the last command, or
an alias whose volume has another label, is refused once. The change of reader that a save makes is not that: when
the same volume is there again after a save, the shell takes its new session number without a word, and the default
volume stays. So **an exact clone put in during the switch** is taken for the stick that was there, without "was taken
out and put in again": that save does not write it, but the next one may. Nothing that is read tells the two apart; the
connection does, which `usbroot` has and the shell is not told.

**On the stick** the rules are `usbfat`'s, in code that exists (`nacre_report::choose`, `report/src/save.rs`):

- exactly one FAT32 volume with `NACRE.RPT` in its root (and `usbread` serves only a stick with one FAT32 volume);
- never an EFI system partition, marked or not. A stick made by `scripts/laptop-stick.py` is refused; an MBR stick
  onto which `EFI` was copied is written if marked (`docs/design-usb.md` 10.7);
- not write-protected, not dirty, and it can flush.

**The name** is 8.3, letters and digits, in the root folder (`docs/fat.md`). It is stored in capitals. There are no
long names: `my-notes.txt` needs another name, and `copy` says so before anything is switched.

**Never replace, never delete.** The only call is `Volume::create` (`fat/src/install.rs`), which refuses a name that
is taken, by a short or a long name. No number is added: the shell says that the name is taken. On the pool `copy`
replaces; `help` says the difference. `install` stays behind `own-volume`, which `kernel/build.rs` refuses any
program but `esp`.

The whole file is in `usbput`'s memory before it writes a block, so a file that cannot be read, a Ctrl-C or a dead
shell leaves the stick as it was. A Ctrl-C between `SAVE` and `BEGIN` may come when `usbput` is about to run, which then
holds the stick until it has waited 30 s for a `BEGIN`. The prompt waits for the reader, and says so; a second Ctrl-C
brings it back, and until the reader is there a command on the stick is told that it is being switched.
After `COMMIT` there is no interrupting. The answer is "saved" only after the flush
and a read-back that matches. A read-back may come from the stick's cache (7.5).

## 3. A pulled stick, or power cut

From `docs/fat.md` ("After a power cut"), which `fat/tests/power.rs` tests by cutting at every write and losing any
write not yet flushed:

| When | On the stick | The shell says |
|---|---|---|
| Before `COMMIT` | Unchanged | Not saved |
| Writing, before the commit of the directory entry | No new file. Volume marked dirty; maybe clusters that belong to no file | May be (the answer is lost) or not confirmed |
| After the commit, before the volume is marked clean | The whole file. Volume dirty | May be saved: check the stick |
| After "saved" | The file, volume clean | Saved |

In every case the other files are as they were. A dirty stick is refused from then on until another computer has
checked it. Two things `fat` cannot promise: that a sector is written whole, and that the stick's flush means it. A
torn directory sector can damage other files' entries.

**Two saves in a minute, some 12 in 10 minutes.** `xhci` resets a stick and lists it anew when its driver changes, so
twice for a save, and has two limits (`xhci/src/bus/mod.rs`): 5 such resets at a port in a minute (`REOPENS`), after
which a driver has to wait, and 30 listings in 10 minutes (`LISTINGS`), after which the port is turned off. So that
nobody loses the port by saving, or waits without a word in the middle of a save, `usbroot` counts too, and tells each
`usbread` as it starts until when `SAVE` is to be refused, before anything is switched. If that is within a minute the
shell says so, waits and asks again, and Ctrl-C stops it; else it says "too many saves in a short time: try again in N
minutes". Four listings are left for a stick put in anew. An exchange is not hidden by the new listing: a stick that
left has another connection.

**For the owner, before this is folded into `full`: do planned changes of driver count, for both limits?**

- **They count, as now.** One rule in `xhci`, which believes nobody: whatever makes a port reset or list again and
  again, a stick, a cable or a fault in `usbroot`, is stopped. The price is two saves in a minute, 12 in 10 minutes.
- **They do not.** `usbroot` says "planned" as it ends a driver, and any number may be saved. The rules still stop a
  stick that comes and goes by itself, but no longer a `usbroot` that switches without end, or one that a captured
  `usbread` makes switch: that one needs a limit of its own then.

**Several files in one change of programs**, `copy /a /b NAME:`, is built (the owner, 2026-12-31). The limits stay as
they are, "they count", and hardly matter, as it is the change that costs resets and not the file.

- **How.** `BEGIN` brings a list of up to 16 files, each its name and size; `PUT` and `COMMIT` say which file they are of,
  and go through the list in order. Each is held in memory, written, flushed, read back and said to be copied by itself, so
  4 MiB stays the most for one. The first that fails ends the command: those before it are on the stick, those after it
  are not, and the shell names both. A copy of one file is a list of one.
- **Before the first is written** the shell has found every file in the pool and each has a name of its own in 8.3;
  `usbput` has seen at `BEGIN` that no name is taken and that the free clusters are enough for all. A folder that has to
  grow is not counted, nor a table too long to be searched, so a stick can still turn out to be full later.
- **A file that changes meanwhile** is not copied: its size and the commit that last changed it are to be the same
  before the switch, when its turn comes, and after it was read. A second change to a file whose last one is not in a
  commit yet, with the size kept, is not seen.
- **Time.** `usbput` runs 5 minutes at most, for all. It begins no file, and writes none, later than 140 s after its
  start (`SAVE_LAST_NS`): one write may be silent for 150 s, so none is cut off by the end. On a slow stick a command
  of many files ends early, with those before it whole. On a very slow stick with a very large folder the look at 16
  names and at the free clusters may itself be silent for too long: the save ends then, with nothing written.
- **What it weakens.** The right to write lasts for one command instead of one file. A captured `usbput` sees, and can lie
  about, all files of the command and not one. A pull in the middle leaves the earlier files whole. Which stick, the
  mark, new names only and the root folder alone stay as they are.

**The stick that was saved to is the one read afterwards**, while it is there: `usbroot` waits for it also when another
one is in. It may be out of the list for 10 s after a reset, as long as one try of `xhci`. After that a save that has
not begun ends as "no stick", with nothing written, and another stick may be served. How long real sticks take is for
stage 4 to measure. After a save that **failed** the other stick may come first, as after any failure of a driver.

`usbput` that says nothing for 150 s is ended, as `usbfat` is, and the shell waits a little longer than that for
`COMMIT`. A stick so slow that 4 MiB take longer ends as "may be saved".

## 4. Room

Counted from the code; the places measured in `x86-full-save`, 2026-12-31:

| Limit | Today | With this |
|---|---|---|
| Images (24, `abi::boot::MAX_IMAGES`) | 19: 17 programs, the options, the log | 20. **`MAX_IMAGES` stays.** The shell is given every image not named, so `usbput` must be named (`user/src/bin/root.rs`) |
| Shell's and `usbroot`'s places | | One each, slot 5 of both, for the save endpoint. The root task holds two more only until both have started |
| Domains (16) | 15 at most | The same: `usbput` takes `usbread`'s place |
| `usbroot`'s places (64), fewest free | 33 | **32**, measured |
| Root's places (64), fewest free | 29 on the same machine | **28**, measured: the shell's capability for the save endpoint, until the shell has it |
| `usbroot`'s pages (6 144) | `usbread` 1 024 | `usbput` needs about 2 048, 1 024 of them the file: 7 168 in `full-save` |
| `xhci` sessions (3) | 3 | The same |

With tables of 64 places the doubt of the first version is gone, and with it its fallback, to put the writer into
`usbread`: **`usbread` keeps having no write code.** The read-back is compared a piece at a time, so the file is not
held twice.

**ABI 6.0** (print capability; `LIMITS`): `usbput` gets a print capability as `usbread` does, for its few lines, and
the share of `usbread`: 1 domain, 4 threads, no DMA space. It never runs beside `usbread`, so `usbroot`'s share is
as it is. Nothing here needs a new call.

## 5. Build and tests

`full-save` is `full` with `usbdisk`'s `write` feature and `usbput`; not with `full-nvme-write`, a crash build but
its own (`full-save-crash`), or `usb-write` (`usbfat`). `kmain.rs` goes on refusing `full` with `usb-write`. `kernel/build.rs` and
`scripts/test-matrix.py` learn the one new kernel that may carry the write marks, and `full` must still carry none.

- **Host:** the new messages from both sides with hostile answers (as `stick/` has), `usbput`'s choice and refusals
  over volumes built by hand, a fuzz target for its server.
- **Boots (x86, QEMU),** each comparing every stick's whole image, so that nothing but the new file changes: a save
  that works, then `files NAME:` and `copy` from it still work; no mark; name taken; EFI system partition; write
  protected; full; pulled during the transfer and during the write; `usbput`, `usbdisk` and `xhci` ended or hung;
  another stick exchanged between `SAVE` and the switch (**never written**, marked or not); a program that holds a
  folder of the stick (refused, and the program reads on); keyboard typing throughout.

They are six: `x86-full-save`, `-refused`, `-pull`, `-two` (another marked stick waits), `-many` (several files) and `-crash`
(`scripts/test-matrix.py`). In `full-save-crash` the
name of the file says what is to fail (`user/src/bin/usbput.rs`, `harm`). Not tested there: that the program which
holds a folder reads on after the refusal (it runs on, and keeps its grant), a stick that cannot flush (host test
only), `usbdisk` or `xhci` hung rather than ended, an exchanged stick without the mark (the one there is has it), and
a real stick.

## 6. Stages

| | Stage | Lines, code + tests |
|---|---|---|
| 1 | The messages (`SAVE`, `BEGIN`, `PUT`, `COMMIT`, `QUIT`) in `stick/`, and `usbput`'s logic on `choose` and `create` in `report/`. Host only | 400 + 450 |
| 2 | `usbput`, the switch in `usbroot`, `full-save`, the shell's `copy`. After ABI 6.0. The places, measured | 350 + 100 |
| 3 | The boots of section 5 | 0 + 400 |
| 4 | A run on the laptop. The owner starts it | |
| 5 | Only if wanted: larger files. `Volume::create` takes all the data at once; it would take it in pieces, and a source that fails before the commit would have to leave the volume clean | 150 + 250 |

`usbput`'s logic is in `report/` and not in `stick/`, so that what `usbread` is built from has no write in it.

## 7. What the check of 2026-12-31 changed

| | First version | Now |
|---|---|---|
| Laptop | Nothing to save there | The Nacre partition's files can be read |
| Command | `save file NAME` | `copy file NAME:FILE.TXT` |
| Images, places | 18 of 17; the last free place | 20 of 24; about 30 free. No fallback into `usbread` |
| A program with folders of the stick | There were none | The save is refused while one holds them |
| A stick exchanged before the switch | Written if it is marked too | Never written: tied to the connection and to the volume's identity |
| Who takes the file | `usbput` on the stick endpoint, where a captured `usbread` could have answered for it | An endpoint and a buffer of its own (2026-12-31, after the review of stage 1) |
| A stick put in again since the last command | Not said | Refused once, as `docs/design-volumes.md` 5.4 has it |
