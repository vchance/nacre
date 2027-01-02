# Writing files to the laptop's Nacre partition

Status: **approved** by the owner, 2026-12-28, with the recommended answers below. Stages 1 to 3 are built, and the
run of section 5 was made on the laptop on 2026-12-29 (revision 7ef1508), but for its last report (question 3).

## To decide

**What it gives.** In the all-in-one kernel on the owner's laptop, `write`, `copy` (from a USB stick) and `remove`
work on the laptop's own Nacre partition, and the files are there at the next start. Today `full` only reads them.

**What is already there.** The writing build of `full` (`full-nvme-write`) exists and is tested in QEMU
(`docs/design-one-kernel.md` 11). Test sticks have written to this same partition since 2026-12-21, with the same
driver and the same limits (`docs/storage-bench-laptop.md`). New is that a person's commands do the writing, in a
kernel that also runs USB sticks and the shell.

**What it costs.** A command to finish cleanly, a stick option with its checks, four test boots, documents; then two or
three starts of the laptop.

**Recommendation.** Do it, in the order of section 4, with every limit as strong as it is now.

**Questions for the owner, answered as recommended (2026-12-28).**

| | Question | Answer |
|---|---|---|
| 1 | May a stick be made whose `full` writes to the laptop's drive, inside the Nacre partition only? | **Yes**, once stages 1 to 3 have passed. The stick is made when the owner plugs it in and says so |
| 2 | Which commands may change files? | **`write`, `copy` and `remove`**, as on a virtual machine's disk. `fetch` has no network on the laptop |
| 2, `folder` and `rename` | May the two, which came after that answer, change files on the laptop's drive? | **Yes, after the run of section 5** (2026-12-29). The run was made the same day and the owner took it as a success, so `full-nvme-write` has the two |
| 3 | Compare the drive outside the partition before and after the first run? | **Yes, once.** It is one start of the report stick before and one after. As it went: the two reports before the run were equal; **the one after it was not made** (owner, 2026-12-29), so that nothing outside the partition changed rests on the driver's gate and the boots in QEMU, not on a comparison of the real drive |
| 4 | Does the writing kernel then become the everyday stick? | **Yes** (the owner, 2026-12-29, after the run). Programs from files are on in it, allowed by the owner the same day for testing (`docs/design-posix.md` 9.1) |

**Programs from files** (the owner, 2026-12-29, for testing; `docs/design-posix.md` 9.1). The writing build starts them.
Such a program gets the console and a budget of its own, and nothing else: no file, no network, no drive. It can take
the threads, domains and endpoints that are free on the whole machine, and so disturb the running system until it ends,
because no limit on those exists yet (`docs/design-posix.md` 11, wish 3). And a signed image then starts code that is
not signed: whoever can write a file on the drive or the stick chooses it, once someone types its name.

## 1. What keeps Windows safe

None of this is new, and none of it may be loosened for this work.

| Limit | Where |
|---|---|
| The drive's serial number, namespace, block size and the partition's first block and length are fixed when the kernel is built. No file on a stick and no command changes them | `nvme/src/gate.rs` |
| The driver has one place that sends commands, and it refuses a write that is not wholly inside those blocks. It never sends format, erase, firmware or security commands | `docs/design-nvme.md` 5.2 |
| The driver checks each write a second time, against the kernel's own object for the range | `docs/design-nvme.md` 14 |
| At start it reads both partition tables. Unless exactly one Nacre partition lies exactly at those blocks, it gives up writing and only reads | the same |
| The numbers come from a report that the read-only stick made on this laptop, never from typing, and the finished image is searched for them | `scripts/laptop-stick.py` |
| The IOMMU confines the drive's own memory access | `docs/design-nvme.md` 12 |

Nacre writes no partition table and no EFI partition of this drive. The partition is not formatted again: it holds a pool,
and the kernel that writes it formats nothing, a partition of zeros neither.

**What remains.** A fault inside the drive itself, or in the code of the first two lines at the same time. Both were
open to the test sticks too. A backup of what matters on the laptop is the only answer to the first.

## 2. What can happen to Nacre's own files

- **Power lost during a write.** The file is the old one or the new one. A command that said it was done has been
  flushed to the drive (`docs/filesystem-format.md`, the order of a checkpoint). Tested in QEMU by killing the machine.
- **The driver ends in the middle.** It is started again and the old file is whole (`x86-full-nvme-kill`).
- **`remove` is final** at the shell: it has no way to get a file back.
- **A bug in the file service** can damage the pool, so what is on it should not be the only copy of anything.

## 3. What is missing

1. **A clean end.** `full` runs until the power goes. No file is lost by that, but the drive is not told, counts an
   unsafe shutdown and may start more slowly. A new shell command, `off`: no new file command is taken, the file service
   finishes, the driver flushes and tells the drive (the `SHUTDOWN` request the test sticks use), and the screen says
   `safe to power off`. The person then holds the power button: Nacre does not switch the PC off. No kernel call is
   added; if one turns out to be needed, the work stops and the owner is asked.
2. **Saying so on the screen.** At its start the shell says `files: on the NVMe drive` and, in this build alone, that
   it can write them. The reading build goes on saying `read-only`.
3. **A stick option**, `laptop-stick.py --full-write REPORT REVISION`: the numbers from the report, as for the test
   sticks; all checks of `--full` but the one that forbids writing; the image must hold the gate of the report exactly
   once. `nvme=off` in `NACRE.CFG` still turns the drive off. The image holds the drive's serial number, so it is not
   published or committed.

## 4. Stages

Each of 1 to 3 is merged when it passes. Nothing touches the laptop before stage 4.

| | Stage | Tests |
|---|---|---|
| 1 | `off` in the shell, on both kinds of disk | QEMU: after `off` the files are there; the drive was told; a write in progress is finished or the old file is whole; `off` with no disk |
| 2 | The line on the screen; `--full-write` | The script's own tests: another report, two partitions, a wrong number, an image of the wrong build are each refused |
| 3 | The laptop's layout in QEMU: `x86-nvme-laptop`'s partitions with `full-nvme-write` | `write`, `copy`, `remove`, `off`, restart, read back; power cut during each; **every block outside the partition compared** |
| 4 | The laptop, with the owner's go (question 1) | Section 5 |

### Stage 3 as built

`x86-full-nvme-laptop-use`, `-write-cut`, `-copy-cut` and `-remove-cut` in `scripts/test-matrix.py`. The drive is a sparse
file of the laptop's size with its partitions; the Nacre partition is all 20 GiB of it, and the gate of the kernel is
that. The other partitions, both tables among them, are made with made-up identifiers and names, and the serial is the
test drive's. The pool is made on the host by `scripts/old-pool/main.rs` against the file system of build be7c76c, the
build whose test stick wrote to the partition first, with the options its file service formatted with. After every boot
three things are checked, and `-use` ends by breaking each on purpose:

| After every boot | It would miss | Broken on purpose |
|---|---|---|
| Every block outside the Nacre partition is as it was before the first boot | Zeros written where there were zeros | Four blocks are changed, and the comparison must name them |
| The sparse file holds no new data extent outside the partition | A write onto a place that already holds data, which the first sees | Zeros are written into a hole, and it must be named |
| QEMU's trace of the drive's commands: every write lies inside the partition; no command comes but read, write, flush and the admin commands that find the drive and make its queues, so no write zeroes, discard, format or sanitize | Nothing the drive was sent; it trusts QEMU's trace | The boot's own trace is read again with the window moved, and every write must be named; `--self-test` gives the check made-up lines, a write of zeros outside among them, which no build of the driver sends |

Both sessions of `-use` end with `off`: the shell must say that the files are finished, that the drive is flushed and
shut down and `safe to power off`, the drive must say that its shutdown is complete, and the trace must show one shutdown
notification, a flush between the last write and it, and no write after it. Then the host checks the pool and reads every
file. The cut machines have no `off`: there the machine is killed.

A power cut is QEMU killed, at once after the command is entered or after a chosen number of the drive's writes and
flushes, each write slowed to a tenth of a second, and once after the command has said it is done. The host then checks
the pool, and the file must be the old one or the new one, and the new one if the command had said so.

What this does not show:

- **A cache that loses what was not flushed.** What QEMU has taken stays in the file when it is killed: these boots
  test what is left when writing stops, not a drive's cache. The file system's host tests do that (below).

**Left by a cut `copy`.** The file that was on its way can stay, as `.incoming-<name>`, and `files` shows it. The next
`copy` to that name removes it. Nothing clears it at start.

**A cache that loses or reorders writes** is what `fs/tests/crash.rs` is about, on every pull request (the `fs` part of
the host tests), with pools of the laptop's format version. At every point of the log of writes it builds disks on which
the writes that no flush covered are all kept, all lost, each lost alone, each kept alone, every subset or a sample of
them, and the write in flight is torn or partly noise. A checkpoint's batches are also completed last first, rotated and
shuffled. Every such disk must open, pass the checker and hold the last acknowledged state or the one being made. The
bounds are removed by `NACRE_FS_CRASH=full`, which no workflow sets. These tests stand on a model of the device in which
a flush that has returned is durable; that Nacre's driver sends the flush, and that the laptop's drive keeps it, is not
what they show.

## 5. The run on the laptop

**One stick**, the owner's ordinary FAT32 stick `NACRE`, to whose top the `EFI` folder of a build is copied
(`scripts/laptop-stick.py` leaves the folder and says so). It carries the report build and the writing build in turn.
Copied that way its volume is an ordinary one, so the shell reads it with `stick` and `copy` although the laptop started
from it.

**Before the run, on the Mac:**

- build the report stick (`scripts/laptop-stick.py --nvme-save`, `docs/design-usb.md` 10.8). The writing stick is
  not built yet: it is made from a report of this run (step 3), never from an older one;
- put a short text file `NOTE.TXT` and an empty file `NACRE.RPT` at the top of the stick (`NACRE.RPT` stays: it is the
  mark that the report may be written there, and no other stick that has it may be plugged in);
- see that the stick has no `EFI/BOOT/NACRE.CFG` left from an earlier build.

**At each exchange of `EFI`,** on the Mac: take the old folder away and copy the new one, do not merge the two, look for
`NACRE.CFG` again, and eject the stick. `NOTE.TXT` and the reports stay at its top. At the first exchange first copy
the "before" reports to the Mac, where they are kept while the drive is written.

**At every start:** the stick in a USB port that is **not** a Thunderbolt one (`docs/hardware.md`, those are refused), and
**F12** to pick the stick, or Windows starts.

**Windows must not start between the first report and the last.** If it does, they compare nothing: begin again at step 2
with new "before" reports.

1. Windows: a backup of what matters and the BitLocker recovery key at hand. Then shut down fully with
   `shutdown /s /t 0`; not sleep, hibernate or a restart.
2. **Two "before" reports**, two starts, with the report build's `EFI` on the stick. Each start reads the drive, looks
   at the sticks and writes one file. Wait for `nvmesave: SAVED as NVMEREP.TXT` (or the next free name, `NVMEREP1.TXT`
   and so on: note the names); the line stands at the top of every page of the report that follows. Only then hold the
   power button, and start the stick again for the second. No photographs. A line that says `SAVED ... BUT`: nothing has
   been written to the drive, so do what the line says. If it says to start this stick again, do that once and use the
   new file; if the second says `BUT` too, stop.
3. **On the Mac, before the writing stick is made:**
   - compare the two, `scripts/laptop-stick.py --compare NVMEREP.TXT NVMEREP1.TXT` (the names step 2 gave). It must end
     with `all equal`. This shows, before anything is written, that the drive does not change by itself between two
     starts. **If any line differs, stop**: nothing has been written. If it is only the line of the EFI system partition,
     the firmware writes there by itself, and an "after" report could not tell its writes from ours: the owner decides;
   - build the writing stick from the newer one, `scripts/laptop-stick.py --full-write NVMEREP1.TXT <revision>`, with
     the newest revision of `master` whose boots passed; it need not be the report build's. What must be one build is
     the report stick, before and after. If the script refuses the file, stop.

   Then copy its `EFI` on, F12. Type each command and see its answer:

   | Type | Expected |
   |---|---|
   | (nothing yet) | At the start: `files: on the NVMe drive; files on it can be written`. `help` says it again |
   | `files` | The files that are in the pool already, or nothing |
   | `write hello.txt written on the laptop` | `wrote 22 bytes to hello.txt` |
   | `show hello.txt` | `written on the laptop` |
   | `stick` | `NOTE.TXT` with its size, beside `EFI/` |
   | `copy NOTE.TXT note.txt` | `copied N bytes`, `N` the size `stick` showed |
   | `show note.txt` | The text of `NOTE.TXT` |
   | `off` | `finishing the files; no more are changed until the next start`, then, after up to 260 seconds: `the files are finished`, `the drive is flushed and shut down`, `safe to power off` |

   Hold the power button.
4. **The writing stick again**, F12: `files` lists `hello.txt` and `note.txt`; `show hello.txt` and `show note.txt` give
   the same as before; `remove note.txt` says `removed`; `files` lists `hello.txt` and not `note.txt`; `off` as above.
   Hold the power button.
5. **The "after" report**: copy the report build's `EFI` back on, the same folder as in step 2 and not a new build (reports
   of two builds are not compared). One start, until `nvmesave: SAVED as NVMEREP2.TXT` (the next number). The Mac
   compares it with the newer "before" report,
   `scripts/laptop-stick.py --compare NVMEREP1.TXT NVMEREP2.TXT` (`docs/laptop-write-setup.md` 7), which must end with
   `all equal` and exit 0: every `sha256 of` line must be the same, those of the EFI system partition, the reserved partition, the recovery
   partition, the backup table and the blocks beside the Nacre partition among them.
6. Windows starts as usual.

**When to stop.**

- **At the start** the shell does not say `files: on the NVMe drive; files on it can be written` (it says `read-only`, or
  `files: none`): nothing was written. Type `off`, power off, and stop. The shell's line is the thing to go by: the
  driver's own lines, `WRITE GATE WITHDRAWN` among them, are not kept by `log`.
- **Any command on files fails:** type `off`, go on with the report (step 5) before Windows starts, and stop there.
- **A report is not saved** (the last line begins `nvmesave: NOT SAVED` or `NOT CONFIRMED SAVED`, or says `SAVED` of a
  file with `BUT` and what is wrong: `INCOMPLETE`, the drive not read, the controller not reset, a CRC, a missing hash
  line). The line says why. In step 2 nothing was written to the drive: do what the line says, once, and else stop.
  In step 5: do not start Windows; put right what the line names (the mark, a full or protected stick) and
  start the report stick again; if it fails again, photograph the pages, which repeat, and stop there.
- **The comparison of step 5 names a line that differs**, that of the EFI system partition too: the two "before" reports
  were equal, so this is a real difference. Do not use the writing stick again. Before Windows starts, make one more
  "after" report (`NVMEREP3.TXT`) and compare it with the first "after" one: that says whether the place still changes.
  Copy all four to the Mac. Then Windows may start: nothing more can be learned by waiting. What changed is found out
  from the reports before any further run.
- **What `off` answers** (`docs/terminal.md`, "Before the power goes"):

| The shell says | Then |
|---|---|
| `the files are finished`, `the drive is flushed and shut down`, `safe to power off` | Power off and go on |
| `still finishing, NOT safe to power off yet` | Do not power off. Type `off` again to wait |
| `did NOT confirm`, or `a change may be LOST`, or `nobody can say whether it is safe to power off` | **The run is not clean.** Write the lines down, power off, and make the report (step 5) before anything else: no more starts of the writing stick |

**Another stick.** With a stick written from the `.img` instead of the copied folder, the volume it starts from is an EFI
system partition and is not read: `NOTE.TXT` then goes on a second, ordinary stick in another port, which is the one
served. With the copied stick and a second ordinary one plugged in, only one is served at a time, the one listed first:
unplug the other, so that `stick` shows the one meant.

**What equal reports do not show.** `C:` is not compared except its last 64 blocks, the ones before the Nacre partition:
comparing it would mean reading about 930 GiB twice, and Windows changes it at every start. Nor do equal hashes show that
a place was not written with the bytes it already held. What covers both is section 1.

## 6. Not proposed

Writing to any other partition; making, moving or formatting partitions; reading Windows files; a build for a drive that
is not named; a shorter wait between commits (20 ms today, a separate decision); saving from Nacre to a stick
(`docs/design-stick-write.md`, which waits for this).

*(2027-01-02: the format of version 3 reads no earlier volume, and the owner does not need the files of this partition. The owner approved that it is cleared
once more and given a new volume, by the stick of `docs/laptop-write-setup.md` 5 and 10, which asks for a typed line. The everyday kernel formats nothing, as before.)*

## 7. The everyday kernel, which also writes Pearl sticks

`full-everyday` (2027-01-02) is `full-nvme-write` and `full-pearl` in one. Until then the two refused each other.

**Why they were kept apart.**

| Reason | What became of it |
|---|---|
| `full-pearl` was new, and its first runs were to be on a laptop whose Nacre partition held the owner's files. It should not be able to change the drive, whatever was wrong in it: the boot `x86-full-pearl-nvme` shows that it sends the drive no write | The writing of sticks has its boots since (pulls, kills, exchanged sticks), and the owner asked for one everyday version, on a partition whose files are not needed. `full-pearl` itself stays as it is, for who wants that |
| It is built on a public runner and handed out, so it must hold no serial number and no gate | `full-everyday` holds both, as `full-nvme-write` does: it is built on the owner's computer alone, by `laptop-stick.py --everyday`, and never published |
| One image, one writer: the check of an image could refuse every mark of a writer but one | The check names exactly the two and refuses every other, below |

None of these was a part that the two share and would fight over, which is what had to be looked for before joining them:

- **The drive.** The `nvme` driver, its gate, its two ranges and the partition table check are those of `full-nvme-write`, compiled from the same features. It is
  given the drive's function and nothing of USB.
- **The stick.** `usbdisk` is that of `pearl-writes`: only the stick's own file service writes, inside the range it is bound to. It is started by `usbroot`,
  which holds the USB controller and no way to the drive's driver or to its ranges. A wrong block number there reaches a stick, never the drive.
- **The file service** is one program started twice, each with one range of one disk. What `pearl-writes` changes in it is behind the start for a stick
  (`serve_stick`); the drive's service does not take that way. Neither formats (`never-format`).
- **The shell** holds a grant of each, as it does in `full-pearl` and when `full-nvme-write` reads a Pearl stick. What a command changes is decided by the name
  before the colon; a name that is not there is refused. `run --write` is given folders of the pool alone, as before.

So a fault in one writer does not reach the other's medium; what is new is that one wrong command of the person can now change either.

**What the image must hold** (`check_everyday_image`): the write driver's line once, the report's gate once and no other, the mark of the Pearl writer once beside
the code that writes a stick, the shell's lines that it writes and formats nothing, the hashes of the two WebAssembly files, the revision. **What it must not:**
the FAT stick writer, the make program, the table writer, the reading or zeroing driver, a test's hook, compiled-in options. `kernel/build.rs` checks the two
drivers' lines at the build, and the features refuse every test kernel. `--full`, `--full-pearl` and `--full-write` refuse this image, and `--everyday` refuses theirs.

**Boot:** `x86-everyday-laptop`, in the daily run, with the sticks as `laptop-stick.py` makes them.
