# Writing files to the laptop's Nacre partition

Status: **approved** by the owner, 2026-12-28, with the recommended answers below. Stages 1 to 3 are being built. The
stick is made after they have passed, when the owner has plugged it in and says so.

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
| 3 | Compare the drive outside the partition before and after the first run? | **Yes, once.** It is one start of the report stick before and one after |
| 4 | Does the writing kernel then become the everyday stick? | **Decide after the first run.** Until then the reading one stays the default |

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

Two sticks besides the report stick: the **writing stick** (`scripts/laptop-stick.py --full-write`,
`docs/laptop-write-setup.md` 8), which the laptop starts from, and a **data stick**, an ordinary one with one FAT32 volume
holding a short text file, here `NOTE.TXT`. `copy` reads that one: the writing stick itself cannot be copied from, as its
volume is an EFI system partition. The commands are those of `docs/terminal.md`.

1. Windows: shut down fully (not sleep or hibernate), with a backup of what matters and the BitLocker recovery key at
   hand.
2. The report stick (question 3). It only reads, and saves its report to the stick.
3. The writing stick, with the data stick in another port. The shell says `files: on the NVMe drive; files on it can be
   written`. Type:

        files
        write hello.txt written on the laptop
        show hello.txt
        stick
        copy NOTE.TXT note.txt
        show note.txt
        off

   Wait for `safe to power off`, then hold the power button.
4. The writing stick again: `files`, `show hello.txt` and `show note.txt` (both are there), `remove note.txt`, `files`,
   `off`. Wait for `safe to power off`, then hold the power button.
5. The report stick again. The Mac compares the two reports (`docs/laptop-write-setup.md` 7): the partition tables, the
   Windows recovery partition and the blocks on each side of Nacre's must be the same.
6. Windows starts as usual.

**At the start:** if the shell says `read-only` or `files: none`, or the log says `WRITE GATE WITHDRAWN`, nothing was
written: stop there.

**What `off` answers**, and what to do next (`docs/terminal.md`, "Before the power goes"):

| The shell says | Then |
|---|---|
| `the files are finished`, `the drive is flushed and shut down`, `safe to power off` | Power off and go on |
| `still finishing, NOT safe to power off yet` | Do not power off. Type `off` again to wait |
| `did NOT confirm`, or `a change may be LOST`, or `nobody can say whether it is safe to power off` | **The run is not clean.** Write the lines down, power off, and make the report (step 5) before anything else: no more starts of the writing stick |

The report does not cover the whole Windows partition: comparing it would mean reading about 930 GiB twice, and Windows
changes it at every start. What covers it is section 1.

## 6. Not proposed

Writing to any other partition; making, moving or formatting partitions; reading Windows files; a build for a drive that
is not named; a shorter wait between commits (20 ms today, a separate decision); saving from Nacre to a stick
(`docs/design-stick-write.md`, which waits for this).
