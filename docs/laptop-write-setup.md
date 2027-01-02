# Preparing the laptop's drive for the first writes

Owner's decision of 2026-12-21 (`design-nvme.md` decision 4c): the first writes
on real hardware go to a Nacre partition made in Windows, in space freed by
shrinking C:. Nacre does not write the partition table, here or later.

**Do these in order. Stop at any step that does not look as written.**

## 0. Before anything

1. The read-only report stick (`laptop-measurements.md`, "The NVMe report
   stick") has run, and `NVMEREPORT-<rev>.TXT` shows the drive's serial
   number, block size and partition table. Keep that file.
2. A full backup of what matters on the laptop, to something that is not on
   it.
3. The BitLocker recovery key is saved somewhere other than the laptop
   (`manage-bde -protectors -get C:` as administrator shows it; so does the
   Microsoft account page). Suspending BitLocker is not needed.
4. The laptop is on mains power and will not be used for anything else while
   this runs.

## 1. Shrink C:

Disk Management (`diskmgmt.msc`), right-click C:, Shrink Volume, and shrink by
the size you want for Nacre (20480 MB, 20 GiB, is plenty to start). Windows may
offer less than you ask for when files sit at the end of the volume; take what
it offers (at least 10 GiB), or stop. Nothing else is changed. The space now
shows as **Unallocated**, after C: (a recovery partition may follow it; that is
fine).

## 2. Make the partition (administrator command prompt)

    diskpart
    list disk
    select disk <N>

Choose `<N>` as the disk that matches the report (the same size as the
report's namespace, and the internal drive; it is normally Disk 0). Then:

    list partition
    detail disk

`detail disk` must show the C: volume on it. If it does not, `exit` and stop.
The unallocated space is not listed as a partition. Then:

    create partition primary size=<the MB you freed>
    set id=48b6bc8e-8ee2-4916-8b74-dcfd944aabca
    gpt attributes=0x8000000000000000
    list partition
    detail partition
    exit

- `set id=` gives the partition Nacre's type, so Windows treats it as unknown
  and offers nothing for it.
- `gpt attributes=0x8000000000000000` is "no default drive letter".
- `detail partition` must show the Nacre type and **no** volume or letter. If
  Windows assigned a letter, run `remove` while the partition is selected. If
  Windows asks to format a disk at any point, answer **Cancel**.

Do not create a filesystem on it, and do not touch the other partitions.

## 3. Read it back with the report stick

Boot the NVMe report stick again (or the stick of `--nvme-save`, one start, whose file is `NVMEREP.TXT`;
`docs/design-usb.md` 10.8: wherever `NVMEREPORT-<rev>.TXT` stands below, that file serves). The report now lists the new partition
(type `48b6bc8e-...`, first and last block). Keep this file as the **before**
report (below): it holds hashes of the drive's other parts, which the later
runs are compared with. The write and zeroing sticks are built only from it
(`scripts/laptop-stick.py --nvme-zero NVMEREPORT-<rev>.TXT <revision>`, and
`--nvme-write` likewise): the script takes the drive's serial number,
namespace, block size and the partition's first block and size out of the file,
and refuses if there is not exactly one partition of the Nacre type, if the
partition table's checksums are not both right, if any other partition
overlaps it, or if it reaches the backup partition table at the end of the
drive. It then checks that what it built holds those numbers and nothing else's
(`scripts/test-write-stick.py` tests this).

## 4. What Nacre will and will not do with it

- The write stick's driver is compiled for that serial number, block size,
  first block and count, and refuses any command outside it in every build
  (`design-nvme.md` section 5.2). The window cannot cover LBA 0 to 33.
  What it sends: Identify, queue creation, Read, Flush and Write inside the
  window. It never sends Write Zeroes, Dataset Management (trim), Format,
  Sanitize, Security, Firmware or Namespace Management commands.
- **It reads the drive's partition tables before it writes.** After Identify
  it reads the primary and backup partition tables and checks that the
  window it was built with is the one partition of Nacre's type, to the
  block, with both tables' checksums right and nothing else overlapping it.
  If anything differs, it serves the disk read-only and says on the screen
  `nvme: WRITE GATE WITHDRAWN: <why>`. The tables are read at every start of the
  driver, so the line can come after earlier writes: nothing is written from then
  on. Stop and send the screen.
- Its kernel range of the disk is read-only; writes go through a second
  range that covers the window alone. The driver also checks every write, from any
  client, against the window before it builds a command, and no client can ask the driver to shut down.
- The partition holds old encrypted data from C:, so `files` refuses to
  format it (correct). Nacre zeroes the window once and makes the volume, with a
  separate stick (below), inside the gate (decision 5), only if the window is
  exactly the partition read in step 3, and only after a person typed a line.
- Windows updates and firmware updates do not touch a partition of an
  unknown type (typical; unverified here).
- To undo: delete the partition in Disk Management (it shows as "Healthy,
  Unknown Partition"), then Extend Volume on C:.

## 5. Clear the partition and make the volume, once

    python3 scripts/laptop-stick.py --nvme-zero NVMEREPORT-<rev>.TXT <revision>

Copy `target/laptop/nvmezero-<rev>/EFI` to a FAT32 stick and boot it. It starts
no file service and serves nothing. **Starting it erases nothing**: it shows
what it would erase and waits for a typed line. (Sticks made from a revision
before 2027-01-02 erased as soon as they were started; the script refuses to
make one. Delete any that is left.) On the screen, in order:

- `nvz: nacre-gate: ...` and `nvz: window: ...` (check them against the report);
- `nvz: partition table: both GPTs agree, and the one Nacre partition is the
  window`; if it says `the partition table does not say this is the window`,
  nothing was written;
- `nvz: no Pearl label at either end of the window`; if the window holds a
  volume of the present format it stops (`the window holds a formatted pool;
  nothing was written`), so it never wipes one. A volume from before format
  version 3 is erased like anything else, and the question says that it is there;
- the question: the drive's model and size, the partition's size and blocks,
  what it holds, and the line to type, which is the size and `ERASE`. Three wrong
  lines, Ctrl-C, or ten minutes without a line end it with nothing written;
- `nvz: zeroed ...` and `nvz: verified ...` as it goes (20 GiB takes some
  minutes), then `nvz: flushed, and every block of the window read back as
  zero`;
- `nvz: a new, empty Nacre volume of format version 3 was made and opened` and
  `nvz: complete`;
- `nvz: the drive reports shutdown complete: safe to power off`.

Only after that last line, hold the power button. If the power goes before it,
start the stick again: it asks again, or, if the volume was finished, says that
the window holds a formatted pool, and then the work is done.

## 6. The write stick

    python3 scripts/laptop-stick.py --nvme-write NVMEREPORT-<rev>.TXT <revision>

Boot it. It prints `nvme: partition table: both GPTs agree, ...` and `nvme:
write gate: ...`, runs the file service's test on the window, and ends with
`nvme: shut down: flushed, and the drive reports shutdown complete: safe to
power off`. Power off only after that line. Boot the report stick once more
and compare (below).

### The bench stick (S0)

    python3 scripts/laptop-stick.py --nvme-bench NVMEREPORT-<rev>.TXT <revision>

The same gate, window and checks as the write stick, with the storage bench
as the client (`docs/storage-bench.md`). Before the run it makes an empty file
`BENCH-RUN.MRK` on the stick (a stick that cannot take it does not run the
bench). When the run has ended it prints `bench report: SAVED in firmware
memory; BootNext is this stick` and, after twelve seconds, restarts **once, into
this stick again** (the firmware's `BootNext` is set to the boot option that
started it, and is used once), never into Windows. The second boot does not start
the driver or touch the drive: it writes `BENCH-NVME-<rev>.TXT` to the USB stick
(the FAT volume it was loaded from, and nowhere else), removes the marker, and
shows the report page after page until you hold the power button. Take the
stick out after the line `written: BENCH-NVME-...`. The drive's power-off line
(`nvme: shut down ...`) comes before the restart.

If the screen says **`will not restart by itself`** (the firmware would not say
which boot option started the stick), hold the power button and boot the stick
from the firmware's boot menu again: that boot writes the file. Do not let it
start Windows in between.

A boot that finds the marker and no report (the firmware lost the variable, or
the run never ended) says `NOT RUN`, removes the marker and stops: it does not run
the bench by itself. Boot the stick again to run it. A report left by a stick of
another revision is written under that revision's name and then this one's bench
runs. If the run hangs there is no file: the figures are on the screen only.

## 7. Did anything else change? The before and after comparison

**Do not boot Windows between the before and the after report.** Windows may
legitimately change C:'s tail and the recovery partitions on any boot, and the
comparison could not tell that from a stray write. The before report must also
come from a report stick built from this revision: `laptop-stick.py` refuses one
without the hash lines of LBA 0 to 33, the backup table, the recovery partitions
or the blocks around the window, or with a damaged hash line, and `--full-write`
also refuses one without those of the EFI system and reserved partitions.

The report stick also hashes the parts of the drive that must not change: the
backup partition table (the last 33 blocks), each Windows recovery partition,
the EFI system partition and the reserved partition whole (up to 8 GiB each:
what Windows needs to start), and 64 blocks just before and just after the Nacre
partition, besides LBA 0 to 33. After step 3 keep that file as `before`; after
the zeroing and again after the write stick, run the report stick and compare:

    python3 scripts/laptop-stick.py --compare BEFORE AFTER

It reads both files with the rules of the writing sticks, and refuses them if
they are not two runs of one build on one drive: the same file or the same run
twice, two revisions, two drives, an incomplete or damaged report. It then asks
for every hash line the partition table calls for, in both, and compares them,
the partition table's lines, the namespace and the window. Each line that is
missing or differs is named; it prints how many were compared, never the serial
number, and exits 0 only if all are equal. A recovery partition larger than
8 GiB is not read: it is named as not compared. It cannot tell which of two
reports was made first, and the result is the same either way round.

A difference in any line is a write outside the window: stop, keep both files,
and do not boot Windows. The laptop's firmware may itself write to the EFI
system partition when it starts: a difference in that one line says only that
something wrote there.

On the laptop's layout the EFI system and reserved partitions are 276 MiB, which
adds a few seconds at most to a report.

## 8. The everyday kernel that writes the partition

`full`, the kernel with the shell, built so that its NVMe driver can write
(`docs/design-laptop-write.md`, approved 2026-12-28). **This stick writes to the
drive**, inside the Nacre partition and nowhere else, under the limits of section
4. It is made when the owner says so, not before.

    python3 scripts/laptop-stick.py --full-write NVMEREPORT-<rev>.TXT <revision>

The report is one the read-only report stick wrote on this laptop (section 3);
nothing in it is typed. The script refuses:

- a report whose partition table's CRCs are not right, or that does not show
  exactly one Nacre partition, as for the write stick;
- a report that does not say `pearl: formatted pool`: the partition must hold a
  pool already (section 5 is how the pool's partition was made ready). The kernel
  formats nothing either: a partition that holds no pool by the time it starts
  gives `files: none` and `files: refusing the data partition: it holds no pool,
  and it is not to be formatted this way`;
- a partition line of the report that does not parse;
- a source folder that is not a copy of exactly the revision asked for (`GIT_DIR`
  and the other `GIT_*` variables are not passed to git);
- an image that is not `full-nvme-write` of that revision with the report's gate
  exactly once, whose file service could format, or that holds another gate text,
  any compiled-in boot options (`nvme=off` among them), code that writes a USB
  stick or a test's hooks or stop; `--nvme-off` with it is refused.

Variables of the caller's that change the build are not passed to it, and a
cargo configuration that would change it refuses the build. It prints the drive's
serial number, the partition and its size, and leaves
`target/laptop/fullwrite-<rev>/EFI` and `target/laptop/nacre-fullwrite-<rev>.img`.
**Both hold the serial number: they are not published or committed.**

At its start the shell prints `built from revision <rev>;` and `files: on the
NVMe drive; files on it can be written`. `read-only` means that the file service
was not given the right to write. `nvme: WRITE GATE WITHDRAWN: <why>` means that
nothing is written from then on; it can come when the driver is started again,
after files were written, and the shell's line does not change then. A file that a
command reported done is on the drive whenever the power goes. The file service
may also write with no command typed: once the clock is confirmed it looks every
60 seconds for history old enough to drop, and writes what it dropped. A machine
left idle is not one that writes nothing.

`files on it can be written` is said of the range the file service is given, not
of the pool. A pool whose newest root does not read, or that has a feature this
build only knows how to read, is opened read-only (`files: the newest root does
not read; opened READ-ONLY at an older one`): the shell's line still says it can
be written, and every write is refused. The first run on the laptop, with the report stick before and after
it, is `docs/design-laptop-write.md` section 5.

### The everyday version: `--everyday`

    python3 scripts/laptop-stick.py --everyday WASMRUN.BIN TRANSLAT.BIN NVMEREPORT-<rev>.TXT <revision>

`--full-write` with the WebAssembly runner and translator (from
`stick-programs.yml`) **that also writes Pearl USB sticks**
(`docs/design-laptop-write.md` 7). It leaves `target/laptop/everyday-<rev>/`
(`EFI`, `WASMRUN.BIN`, `TRANSLAT.BIN`, `STARTCHK`) and
`target/laptop/nacre-everyday-<rev>.img`. Everything above holds for it: the
gate, the report, what is refused. Besides, it is refused unless the image holds
the marks of exactly the two writers, the drive's and the Pearl stick's: no FAT
stick writer, nothing that formats or writes a partition table. On a stick it
writes only inside a Pearl partition that holds a volume already.

**Which report serves.** One made by the read-only report stick on this laptop,
complete, with all its hash lines, that shows exactly one Nacre partition and
says `pearl: formatted pool`. The report the present everyday stick was made from
passes: none of those rules has changed. Its `formatted pool` was said of the
volume of that day, which may be of the earlier format and is erased in section
10: the line is a condition for making the stick and is not relied on
afterwards, because the kernel formats nothing. What must still be true is the
**partition table**: the same drive, and the Nacre partition at the same blocks.
If Windows or anyone changed the partitions since, make a new report. If it was
missed, nothing is lost: both sticks read the table at every start and write
nothing when it does not agree.

## 9. hexyl and jaq on the everyday stick

`gh workflow run stick-programs.yml --ref <branch>` (see the workflow's own header) builds, besides the runner and translator, two programs of other
people (docs/third-party.md, "Known tools"), each from a crate pinned by SHA-256, and two small files for them to read. Put these on the stick beside
`WASMRUN.BIN` and `TRANSLAT.BIN`, from the same artifact (they belong together; `sha256sum -c SHA256SUMS`):

| File on the stick | What it is |
|---|---|
| `HEXYL.WSM` | hexyl as its authors ship it: a plain `.wasm`, translated by the laptop at its first run and kept (left out by the script, with a line, if it were over what the translator takes) |
| `HEXYL.CWM` | the same, compiled on the runner: no translation on the laptop |
| `JAQ.CWM` | jaq, compiled only (its `.wasm` is over what the translator takes); built for size, 6.5 MiB |
| `SAMPLE.BIN`, `ORDERS.JSN` | 14 bytes of text for hexyl; a small JSON for jaq (`{"a":41,"b":[1,2,3]}`) |
| `NOTE-HEX.TXT`, `NOTE-JAQ.TXT` | the licence texts of each program and of the crates it was built from |

Keep `TRANSLAT-NOTICES.TXT` of the artifact with the notes (the Rust standard library's licence texts, which both programs contain).

The commands, once the shell is up. First `volumes`: a stick's name is its label, cleaned, and four digits made from the stick itself (for
example `NACRE-4F2A`); **write the name that `volumes` shows for the stick in place of `STICK` below** (the boot that proves these commands has an
unlabelled stick, which is `VOLUME-0000`; a real stick is not). A computer with 512 MiB or more of memory free at start gives the shell 64 MiB,
which jaq and the translation of `HEXYL.WSM` need; `HEXYL.CWM` runs on 16 MiB.

```
volumes
wasm setup
folder bin
copy STICK:WASMRUN.BIN bin/wasm-run
folder in
copy STICK:HEXYL.WSM hexyl.wsm
copy STICK:HEXYL.CWM hexyl.cwm
copy STICK:JAQ.CWM jaq.cwm
copy STICK:SAMPLE.BIN in/sample.bin
copy STICK:ORDERS.JSN in/orders.json
run --read /in /hexyl.wsm --plain /in/sample.bin
run --read /in /hexyl.cwm /in/sample.bin
run --read /in /jaq.cwm ".a + 1" /in/orders.json
run --read /in /jaq.cwm -M -c ".b | map(. * 2)" /in/orders.json
```

`wasm setup` copies the runner and translator to where the shell finds them for a plain `.wasm`; a compiled file is run by `/bin/wasm-run`, so the
runner is copied there as well. If `bin`, `in` or `/bin/wasm-run` are there from before, `folder` says there is one of that name, which is fine, and
`copy` replaces the old runner, which is wanted. Nothing says `--mem`: the shell gives hexyl 8M and jaq 12M. `-M` keeps colour codes out of jaq's
answer. Expected, as the boot saw it: each `copy` says `copied N bytes from STICK:NAME to ...` with the sizes of the table (`SIZES.txt` of the
artifact); the first `hexyl.wsm` run says `first start of this file: translating it (783 KiB) and keeping the result`, then `translated in 9 s and
kept (1575 KiB)` (9 s on the runner's emulated computer; the second start takes the kept one), then prints `48 65 6c 6c 6f 2c 20 4e   61 63 72 65 21 0a`
and `hexyl.wsm exited with code 0`; `hexyl.cwm` prints its offset, those bytes, and the text in its side panel (`Hello, N` and `acre!_`), then
`hexyl.cwm exited with code 0`; jaq prints `42`, then `[2,4,6]`, each followed by `jaq.cwm exited with code 0`.

## 10. The change to format version 3: the steps

Nacre of 2027-01-02 and later reads volumes of format version 3 only. The laptop's Nacre partition and the Pearl stick hold volumes of the earlier
format: **everything in the two is erased by these steps**, and nothing copies it over. Windows and its partitions are not touched. About half an hour.

**What the Mac has made beforehand** (two folders in `target/laptop/`; both hold the drive's serial number and stay private):
`nvmezero-<rev>/`, the clearing stick, and `everyday-<rev>/`, the everyday version. And, from `pearl-stick.yml`, the folders `pearl/kernel`, `pearl/tool`.

**What is needed:** one or two ordinary FAT32 sticks (here `NACRE`; with one, its files are exchanged between A and B), and the Pearl stick.

### A. Clear the laptop's partition

1. Windows: shut it down fully, `shutdown /s /t 0`. Not sleep, not restart. Put the charger in.
2. On the Mac: keep the stick's `EFI/BOOT/NACRE.CFG` aside, take its `EFI` folder off, copy the folder `EFI` of `nvmezero-<rev>/` on it, and put `NACRE.CFG`
   back into `EFI/BOOT/`, unchanged: a line in it may be one that the drive or the ports need. Eject the stick.
3. Stick into the laptop, in a port that is not Thunderbolt; power on; F12; choose the stick.
4. The screen ends with a question. **Compare before you type:**
   - `the drive:` is the laptop's own drive, its model and size (not a stick, not another drive);
   - `the partition:` is `the Nacre partition, 20.0 GiB`;
   - `it holds:` is `a Nacre volume of an earlier format, ...`.

   If one of them is different, type nothing and switch the laptop off: nothing was written. (Only when this stick was already told to erase and the power went:
   `it holds:` may then also be `zeros at both ends: no volume`, `data that is no Nacre volume ...` or `a Nacre volume whose making was cut short ...`. That is right.)
5. Type the line it shows, exactly, `20.0 GiB ERASE`, and Enter. It says `erasing: leave the computer on`, then `zeroed` and `verified` in ten steps
   each, some minutes.
6. Wait for these three: `a new, empty Nacre volume of format version 3 was made and opened`, `nvz: complete`, `safe to power off`. Then hold the power button.

**Stop, and send a photograph, if** it says `STOPPED`, `nothing was written`, or ends without `nvz: complete`. Two of these are harmless: `that is not the
line` (type it again, three times in all), and, when the stick is started once more after it was finished, `the window holds a formatted pool` (the work is
done; go on with B). If the power went or the laptop was switched off in the middle, start the same stick again and answer the question again. Go on with B only
after `nvz: complete`, or after `the window holds a formatted pool` on a start that came after you had typed the line.

### B. The first start of the everyday version

1. On the Mac: take the `EFI` folder off the stick, and copy everything in `everyday-<rev>/` on it: `EFI`, `WASMRUN.BIN`, `TRANSLAT.BIN`, `STARTCHK`, in
   place of the old ones. Put the kept `NACRE.CFG` back into `EFI/BOOT/`. Eject it.
2. Stick into the laptop, F12, choose it. At the shell:

   | Type | Expected |
   |---|---|
   | `help` | among its lines `files: on the NVMe drive; files on it can be written`, and `built from revision <rev>` at the start |
   | `files` | `nothing there`: the volume is new |
   | `write hello.txt written on the laptop` | `wrote 22 bytes to ...hello.txt` |
   | `wasm setup` | `the runner of this Nacre (...)`, `the translator of this Nacre (...)` |
   | `off` | `the files are finished`, `the drive is flushed and shut down`, `safe to power off` |

3. Power off, start the same stick again: `files` lists `hello.txt`, `show hello.txt` gives `written on the laptop`. Then `off`.
4. Start Windows once and see that it starts as usual.

**Stop if** the shell says `files: none` or `read-only`, or a line `WRITE GATE WITHDRAWN` stands on the screen: nothing was written. Type `off` and send the
screen. Settings, aliases, allowed policies and `wasm setup` were files of the old volume: they are set again by hand (section 9 for hexyl and jaq).

### C. Make the Pearl stick again

On the Mac. `docs/making-a-pearl-stick.md`, "The first real stick", steps 1 and 2, with one thing before it: the program refuses a stick that a computer can
start from, **its own among them**, and nothing switches that off. So the stick is emptied first, and the refusal is used to be sure which disk it is:

Two people do this: the **helper** (an assistant at the Mac's command line) runs the `diskutil` commands, and the **owner** holds the stick and says yes. The
owner runs `nacre-fs` in a Terminal window of their own: it asks for the Mac's password and takes its line from a terminal only.

1. Owner: unplug every other stick and external drive, and plug in the Pearl stick. If the Mac says it is not readable: Ignore, never Initialize.
2. Helper, reading only:

       diskutil list external physical
       diskutil info /dev/diskN

   Go on only if **all** of these hold: the first command lists exactly one disk, and it is `diskN`; it has two partitions, one of type
   `EFI` of about 67 MB (its name is `NACRE` on a stick made before 2027-01-02, `PEARLBOOT` on a later one) and one of a type the Mac does not know. The everyday
   stick is called `NACRE` too, but has no second partition; and the second says `Whole: Yes`, `Device Location: External`, `Protocol: USB`,
   `Removable Media: Removable`, `Virtual: No`. No disk, two disks, or one line different: stop.
3. Helper: `diskutil unmountDisk /dev/diskN`. Owner: `sudo pearl/tool/nacre-fs mkstick /dev/diskN --device --boot-file pearl/kernel/BOOTX64.EFI`. It must
   **refuse**, with `it holds something a computer boots from (...)`, and name in the brackets `an EFI system partition` and `a Pearl partition`: this is a Pearl stick.
   If it names anything else, or asks a question, type nothing and stop.
4. Helper: show the owner the disk's name, its model (`Device / Media Name`) and its size (`Disk Size`, GB and bytes) as `diskutil info` gave them, and ask:
   *"`diskutil` will erase this disk at once, without asking again. Is this the stick in your hand, and may I?"* **The owner compares** the size with the one
   printed on the stick (32 GB printed is about 32 GB here), the model with its maker, and that nothing else is plugged in. Only a yes to this question counts,
   not an earlier one.
5. Helper, after the yes: the two commands of step 2 **again**. Still exactly one external disk, the same `diskN`, the same model, the same size **in bytes**. If the
   stick was unplugged since step 2, or anything differs, begin at 2. Then, with that name and by itself, not in a script or with another command:

       diskutil eraseDisk MS-DOS EMPTY MBR /dev/diskN

   **From here the stick's old files are gone.** It must end with `Finished erase on diskN`. If it ends with an error, do not try another disk or another command: stop.
6. Helper: `diskutil list /dev/diskN` must show one partition, `EMPTY`; then `diskutil unmountDisk /dev/diskN`. Owner: the command of step 3 again, with
   `--config-file pearl/NACRE.CFG` and `--pearl-dir pearl/files` if wanted. Now it asks. It must show the same name, model and size, and a FAT32 volume with the
   label `EMPTY`. The owner types the line it shows (`diskN <size> ERASE`).
7. Wait for `Ejected: finished, you can pull it out`. If it says `NOT ejected`, the helper runs the `diskutil eject` it names before the stick is pulled.

If step 6 shows a Pearl partition and the warning `It already holds a Pearl partition: that may be somebody's files`, step 5 did not reach this disk: type
nothing, and begin at 2.

Then on the laptop, with the everyday version running (its own stick may be pulled once the shell is up): put the Pearl stick in, wait a few seconds,
`volumes` must say `Pearl, USB stick` and `read and write`; `copy hello.txt PEARL-XXXX:hello2.txt` with the name it shows; `files PEARL-XXXX:`;
`eject PEARL-XXXX`, wait for `safe to remove`, pull it out.

### What no test shows

The boots do all of A and B, and the Pearl stick of C, on QEMU with a drive laid out as the laptop's (`x86-everyday-laptop`, `x86-clear-stick`,
`x86-nvme-zero`). They do not show: the laptop's own drive taking 20 GiB of writes at once, and how long that takes; a drive whose cache loses what it said
was flushed; the question on the laptop's own screen, or its end after ten minutes; a drive of 4096-byte blocks; either stick with the laptop's own `NACRE.CFG`
(the boots have none); the Pearl stick's making on a real stick with the erasing of step 5 before it. **No report compares the drive before and after**
unless the owner wants one: it is one start of the report stick before A and one after B, before Windows starts (section 7), and it is the only way to see
on the real drive that nothing else changed.

## 11. What is new in the everyday version since 598e2f12

- **Volumes of the earlier format are not read.** A drive or stick that holds one is left as it is and not used.
- **Pearl sticks can be written**, with `copy`, `folder`, `rename` and `remove` on the stick's name, and are put away with `eject NAME`. Before, the everyday
  version read them only. Programs still get folders of the drive alone to write, and downloads go to the drive first.
- **A stick can be named by its label alone** (`files pearl:`, `eject pearl`) as long as only one volume can be meant, and only for reading and `eject`. What changes
  something wants the whole name, and the answer says it. A mistyped name gets a suggestion, which is never acted on.
- **Programs may have more memory.** What the shell has for programs grows with the computer's memory; `help` and `stats` say how much and how much is
  free. The translator gets up to 192 MiB, so that larger `.wasm` files are translated; a result over 4 MiB is still refused.
- **With two Nacre partitions on one drive** the one that holds a volume is read. The everyday version still writes nothing then: its gate wants exactly one.
- The desktop is **not** in this version (`--full-desk` is a stick of its own).
