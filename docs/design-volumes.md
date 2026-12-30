# Telling volumes apart

Status: **proposal**, 2026-12-29. Nothing here is built. Written against
`18444c96` (`master`) and `8f5fb65d` (`posix-1a`).

The question: Nacre's own partition and a USB stick both hold files, and the shell
tells them apart only by which command is typed. How should a person, and a
program, say which one is meant, and know which one answered?

Claims about the code were read in the source at those commits. Claims about other
systems cite section 14 as [n]. **(unverified)** marks what was not checked,
**(memory)** what is general knowledge. Nothing was built or run.

## 1. Summary

- **A volume is one tree of files that one service answers for.** Today: the
  volume in the Nacre pool, and the FAT32 volume on a stick.
- **Names belong to the shell**, not to the system: `disk`, `stick`. In the shell a
  path may begin with one: `stick:NOTE.TXT`. A name that is not known is an error,
  never taken for part of a file's name.
- **A path with no name always means `disk`.** There is no command that changes this
  at first, so nothing is removed on the wrong volume because of an earlier line.
- **`stick` is whichever stick is in. `stick1` is one stick, from when it was put in
  until it is taken out.** Numbers are not used again before the next start.
- **Work under way is tied to that one time in the port**, not to a name or a serial
  number. It fails when the stick goes and never goes on to another.
- **A stick's own label is shown, quoted, and never used as a name.**
- **Programs get `/disk/...` and `/stick/...`**, and only what was handed over.
- No change to the kernel's ABI or the disk format, and no right that is not there
  today.

## 2. What is there today

| Thing | Today | Where |
|---|---|---|
| Files on the pool | `files`, `show`, `write`, `remove`, `folder`, `rename`, `fetch`; none says which volume | `console/src/shell.rs` |
| Files on a stick | `stick [folder]`; `copy` from the stick to the pool only | `user/src/bin/shell/stick.rs` |
| Which stick | One at a time. A second one waits until the first is taken out | `user/src/bin/root/usb.rs` |
| A changed stick | Each `usbread` has a session number of its own; a call with an older one is refused. **So a copy cannot go on to another stick** | `stick/src/server.rs` |
| Between two commands | Each command opens a session of its own, so the next one takes whatever stick is there, and says nothing | the same |
| Two protocols | The pool: `files/src/proto.rs`, 8 sessions, 32 handles each. The stick: `nacre-stick`, five read-only calls, one session | |
| The word "volume" | A tree **inside a pool**. Format version 1 has exactly one | `docs/filesystem.md`; `docs/filesystem-format.md` section 5 |
| A name in the pool | **The format has one already**: the volume record holds a name of up to 255 bytes. The service writes `ram` there and no request reads it | `fs/src/format.rs`, `user/src/bin/files.rs` |

The last row matters: naming a pool's volume needs **no format change**, only a
request in the service (section 4.4).

## 3. What a volume is

A volume has:

| Part | Pool | Stick |
|---|---|---|
| **Kind** | Nacre | FAT32 |
| **Attachment**: this volume, from when it was put in until it goes | The service's pool, for the whole boot. A driver that is replaced keeps it (`REWIRE` checks the partition) | `usbread`'s session number |
| **Mark**: what it might be known again by at another time | The pool identifier and the volume's number in it | A digest of size, first block and boot sector, as the report writer has it (`report/src/look.rs`) |
| **Rights** | What the grant and the pool allow | Read |
| **State** | there, read-only, off, failed, none | there, not readable (and why), none |

**Attachment and mark must not be mixed.** The attachment is what the system itself
saw, and only it decides whether work may go on. The mark is read from the medium:
a copied stick has the same one, and a hostile stick can have any. It may help a
person and never grants anything. It is compared and never printed. The *drive's*
serial number is not part of either and is not shown or stored.

**Not a volume:**

- a **drive** or a **partition**: places where a volume may be. One the system
  cannot read is a state to report, not a volume;
- a **pool**: a store that holds volumes. One each today, so the difference does not
  show, but the words stay apart;
- a **grant on a folder**: a part of a volume. It keeps the volume's attachment and
  has fewer rights (`DERIVE`, `docs/design-posix.md` 4.3);
- the programs inside the kernel image: `run demo` names no file.

A virtual disk is the pool again. A volume in memory is one too, and must say that
it is gone at power off. No kernel with the full shell makes one today (unverified).

## 4. Names

### 4.1 Where a name comes from

| Option | For | Against |
|---|---|---|
| The volume's label | Familiar; Amiga and VMS do it | A stick chooses its own name and can say `disk` |
| A letter or number for each | Short | `D:` today is another thing tomorrow |
| **By kind, given by the shell** | Two words to learn; no medium has a say | Two sticks need more: 4.2 |

**Recommended: by kind.** `disk` is the volume in Nacre's own pool, on a virtual or
a real drive. `stick` is a USB stick. Names are small letters, digits and `-`, and
are matched in either case.

### 4.2 Two sticks, and a stick that is changed

This follows the Amiga, where a device name means whatever is in the drive and a
volume name means one disk [1]. Here:

- each stick that is put in gets the next number: `stick1`, then `stick2`. **A
  number is not used again until the next start**;
- `stick` with no number means the only one there. With two it is refused:
  `stick: there are two; say stick1 or stick2`;
- `stick1` after that stick has gone answers `stick1 was taken out`. It never means
  another one.

A stick taken out and put back gets a new number. So does one whose reader was
restarted after a fault, because the shell cannot tell the two apart. That is a
nuisance and is on the safe side.

Only one stick is served at a time today, so the rule for two waits for that limit
(section 8). The numbers are of use before: they show that a stick was changed.

### 4.3 When a stick is changed

| Moment | What happens |
|---|---|
| During a copy | The call fails, the part is removed, the old file stays. As today |
| A program has a file open | Every later call fails (`EIO`), also when a stick is back in |
| Between two commands that read | The new stick answers. The first command that finds it changed says so: `stick is now stick2` |
| Between two commands, the second of which **changes** the stick | Refused once: `stick is another one now (stick2, "HOLIDAY"); type it again if you mean it`. Needed only when sticks can be written |

A capability given to a program needs the same care. The endpoint for sticks lives
for the whole boot, so a program holding it would reach the **next** stick too. A
grant for a program must therefore carry the attachment, and the reader refuses any
other (section 8).

### 4.4 Names given by the owner

| Option | Verdict |
|---|---|
| None at first | **Recommended.** There are two volumes |
| A name in the shell until the next start (`name photos stick1:DCIM`), like Amiga's assigns [2] and VMS's logical names [3] | Worth having when there are more volumes. It can name a folder |
| Kept in a file on the pool, found again by the mark | Later, if wanted. Whoever can write that file can redirect a name, and a copied stick passes for the real one, so such a name must never bring a right with it |
| Written into the pool's volume record | Possible without a format change. It needs a new request, and gives nothing while there is one pool |

### 4.5 Labels from a hostile stick

A label is at most 11 bytes on FAT (memory), any bytes at all. It is printed with
`print_bytes`, always in quotes, and always after the shell's own name:
`stick1  "disk"`. So it cannot move the cursor, and cannot be taken for a name. It is
not accepted where a name is typed. The program that reads the stick reads the
label, and the shell checks its length.

## 5. Syntax

### 5.1 The form

| Option | For | Against |
|---|---|---|
| **`stick:NOTE.TXT`** | Seen at once; old paths stay as they are | A colon is allowed in names in the pool |
| `/stick/NOTE.TXT` | The same as in programs | `/` is documented as the top folder of the disk today, and `/bin/lua` is how `run` names a file. `files /` and `rename a /` would change their meaning |
| `--on stick` | No new syntax | Long; two are needed for `copy` |

**Recommended: `name:path` in the shell, `/name/path` in programs.** Redox had
`file:path` everywhere and gave it up for `/scheme/file/path`, because software from
Unix did not cope [4]. That is a reason not to give programs colons. It is not one
against them at a prompt.

### 5.2 The rules

1. If the part of a path before its first `/` holds a `:`, what stands before the
   first `:` is a volume's name. Everything after it is the path.
2. **An unknown name is an error:** `there is no volume "stikc"`. It is never tried
   as a file. Otherwise `remove stick:a` with no stick in could remove a file of the
   disk that is called `stick:a`.
3. A file of the pool with a colon in its first name is reached with `/` in front,
   `/a:b`, or with the volume, `disk:a:b`. Both follow from rule 1 and from the
   leading `/` being dropped as today.
4. `disk:` alone is the top folder. `disk:/a` is `disk:a`. A blank after the colon
   ends the word.
5. Quotes go round the whole word, as today: `"stick:MY NOTES.TXT"`.
   `stick:"MY NOTES.TXT"` is refused with a message that shows the right form.
6. The address of `fetch` is not a path; its second word is.

FAT allows no colon in a name [5], so rule 3 is about the pool alone.

### 5.3 What goes on working

Everything typed today, with one exception and one delay:

- `write a:b text` made a file and is now refused, with a message that names `/a:b`.
- `copy NOTE.TXT note.txt` means from the stick to the disk today. **It keeps that
  meaning until files can be copied within the disk** (stage 3). From then on a
  source with no volume is refused: `say where from: stick:NOTE.TXT or disk:NOTE.TXT`.
  It must not quietly come to mean something else.
- `stick [folder]` stays as a short form of `files stick:folder`.
- `run /bin/lua` stays, and is the disk.

## 6. Commands

| Command | Disk | Stick |
|---|---|---|
| `volumes` | Lists both, each with kind, label, rights and state | |
| `files`, `show` | Yes | Yes. `show` is new for a stick |
| `write`, `remove`, `folder`, `rename`, `fetch` | Yes | Refused: `stick: read-only; Nacre does not write sticks` |
| `copy` | To and, from stage 3, within | From. To: section 9 |
| `rename` across volumes | Refused: `rename stays on one volume; copy it, look at the copy, then remove the old one` | |
| `run` | Files of the disk | Refused: copy it first. Starting programs from a stick would be new reach |

`copy` copies one file, never a folder. A copy onto itself is refused.

**Every message says which volume it is about**, with the name the shell uses:

```
wrote 12 bytes to disk:note.txt
removed disk:docs/old
copied 120 bytes from stick1:NOTE.TXT to disk:note.txt
disk: no such file or folder
stick: there is no stick, or it is still being started
```

Refusals that today speak of "the file system" and "the stick" get the name in front
and keep their text, so that what the test lines look for is mostly still there.

`volumes` prints a line for the disk before it asks the stick, which can take up to
100 seconds to fail. After `off` the disk's state is `off until the next start`.

## 7. The current volume

| Option | For | Against |
|---|---|---|
| **None: no name means `disk`, always** | A line means the same whatever came before it | Six more characters for a stick |
| `use stick` | Less typing for long work on a stick | `remove a` depends on a line typed an hour ago. DOS keeps a current folder for each drive too [6], which is worse |
| Name always needed | No doubt | Breaks every habit and test |

**Recommended: none.** If there is no disk, a path without a name is refused; it does
not fall through to the stick.

If `use` is wanted later: the prompt shows the volume (`stick1> `); it holds one
attachment, so that taking the stick out leaves a current volume that is gone, not
the disk; and `remove`, `rename`, `write` and `fetch` go on needing a name when it is
not the disk.

## 8. Services

| Option | For | Against |
|---|---|---|
| The file service also reads FAT | One service | The program that holds the owner's files would parse hostile sticks. **Refused** |
| **Two protocols, joined in the shell** | Little work | Programs would need both |
| **`usbread` speaks the file service's protocol** (the part that reads; everything else `UNSUPPORTED` or `READ_ONLY`) | One library for programs; rights enforced by the service; folder grants work the same | More work, and more code in the program that meets hostile sticks |

**Recommended: the second now, the third when programs get files** (stage 3 of
`docs/design-posix.md`). Only the shell uses volumes until then.

For the third:

- **The grant names the attachment.** The shell's capability to the stick endpoint
  has no badge, so it can derive one that has: the attachment, and the rights. The
  reader refuses a badge that is not its own. A folder or a file needs `DERIVE`, as
  on the disk.
- Its buffer is the service's memory, where the stick's protocol uses the caller's.
  The file client already lives with a service that dies.
- One session for the shell and one for each program with a stick: four are enough.

**Limits.** One session on each volume a command touches, closed after it, as today;
the file service has 8. A second stick needs a `usbdisk` and a `usbread` more. `full`
uses 13 of 16 domains and its shell 2, so **two sticks at once do not fit** until
the kernel's limits are raised (`docs/limits.md`), which is planned for other reasons.

**What changes:** user space only. The label and the size need new words in the
stick's `OPEN`, so its version goes from 2 to 3; both sides are built together.
Neither the kernel's ABI nor the disk format changes.

## 9. Writing to a stick

`docs/design-stick-write.md` is not decided, and nothing here decides it. Until it is:

- `volumes` says `read only: Nacre does not write sticks`, which is a property of the
  build, not of the stick;
- the refusal comes from the shell, and behind it there is still no program that
  could write: `usbdisk` in `full` has no write command.

If it is accepted, its `save <file> <name>` becomes `copy disk:build.log
stick:BUILD.LOG`. All its rules stay: the mark `NACRE.RPT`, a new file only, the top
folder only, an 8.3 name, never an EFI system partition. The state then says which
rule applies, for example `read only: it has no NACRE.RPT`. One difference must be
said in `help`: a copy to the disk replaces a file of that name, and one to a stick
never does.

## 10. The read-only build, the report builds and the laptop

Nothing gets wider:

- **The shell gets no new capability.** It holds the disk's grant and the stick's
  endpoint today. Names are text in the shell, over the same two.
- **The read-only build** goes on refusing in the service and the driver. `volumes`
  shows `read only`. The shell is told today *that* the disk is read-only, not *why*;
  the reason (this build, the drive, an unconfirmed driver) needs a few more bits in
  its start argument.
- **The laptop's gate** (serial number, first block and length, fixed when the kernel
  is built) is not touched, and no volume name reaches it. `volumes` says `the NVMe
  drive` and no number of it.
- **Report builds** have no shell and no volumes.
- **One thing to notice:** `copy` within the disk (stage 3) is one more command that
  writes on the laptop's drive. It is inside the same partition and uses the code of
  today's `copy`, but the owner's answer of 2026-12-28 was about copying from a stick.

## 11. Programs

This fits `docs/design-posix.md` 4.3 without a change to its examples:

- **The program's path is what was typed, with `name:` turned into `/name/`.**
  `--read /src` gives `/src` as there. `--read stick:DCIM` gives `/stick/DCIM`, and
  `--read stick1:DCIM` gives `/stick1/DCIM`.
- Two that give the same or a nested path from different places are refused, for
  example a folder `/disk` of the disk beside `disk:`.
- `run` prints what it handed over, since the path in the program differs from what
  was typed: `stick:DCIM (stick1) is /stick/DCIM, read`.
- Arguments stay text. `run /bin/tool stick:a` passes `stick:a` as it is and grants
  nothing.
- **The current folder is `/`**, which is only the list of what was handed over. A
  relative path is joined to it as text. `chdir` changes that text and gives no
  right. An option to start elsewhere can come later.
- `rename` between volumes gives `EXDEV`, on which programs like `mv` copy (memory).
  Writing on a read-only volume gives `EROFS`. A volume that has gone gives `EIO`.
- `stat` gives each volume a small number that is only the program's own.

## 12. How others do it

| System | How | Taken | Left |
|---|---|---|---|
| **Amiga** | `DF0:` is what is in the drive, `Workbench:` is that disk wherever it is. If it is missing, the system asks for it [1]. Assigns name a folder [2] | The two kinds of name; the colon; assigns later | Finding a disk by the label it gives itself |
| **VMS** | `device:[directory]file`. `MOUNT` makes a volume accessible **to one's process**. Logical names stand for devices and folders [3] | Names in tables of the person or the process | System-wide tables; names that translate to further names |
| **DOS, Windows** | A letter for each, a current drive, a current folder on each drive [6] | The short form | Letters that move; the hidden second state |
| **Unix** | One tree; a volume appears in a folder. A volume in use cannot be taken away, unless detached "lazily" [7] | Prefixes, for programs | The global tree. A path does not show when it crosses to another volume, or that nothing is mounted there |
| **Plan 9** | Each process group has its own tree, made with `bind` and `mount` [8] | Names belong to who uses them | Several folders laid over one place: one cannot see which answered |
| **Fuchsia** | Each component gets a namespace of prefixes and handles; no global root [9] | The model for programs | |
| **Genode** | File-system sessions given by the parent; each process has its own virtual file system [10] | One session protocol for all kinds of store | Configuration files for it |

## 13. Stages

Each is useful alone. New line names are proposals.

| Stage | Content | Host tests | Boots |
|---|---|---|---|
| **1. Names** | `name:path` for all commands of today; `volumes` with what the shell knows now; the volume in every message; `stick` and unnamed `copy` as before | Rules 1 to 6 one by one; an unknown name never reaches a file command; every old line parses to what it was | `x86-full-volumes`: with and without a stick, with no disk, and a file called `stick:a` that `remove stick:a` leaves alone. The `x86-full-stick`, `-copy`, `-shell-files`, `-shell-folders` and `-off` lines again, and a read-only one |
| **2. This stick, not that one** | Label and size from `usbread`; numbers; `stick is now stick2`; `show stick:` | Hostile labels, `disk` and escape sequences among them; numbers never used twice. The messages' tests in `stick/` | `x86-full-volumes-swap`: a second stick with the same label and serial, exchanged between commands and during a copy |
| **3. Copy within the disk** | `copy disk:a disk:b`; a source with no volume refused | Same file, same name in another case, folder | `x86-full-volumes-copy`, with a power cut |
| **4. Volumes for programs** | With stage 3 of the POSIX layer: `usbread` speaks the file protocol; grants tied to one attachment; prefixes | A grant for an earlier stick is refused; fuzzing of the server's requests | `x86-full-posix-stick`: a program reads a stick, which is then exchanged |
| later | Writing a stick (its own decision); two sticks (after the limits); names by the owner; `use` | | |

Stage 1 changes only the shell. Its help text, `docs/design-shell-files.md` and the
README change with it, and `docs/filesystem.md` keeps its definition of a volume, to
which section 3 adds the stick.

What it looks like:

```
> volumes
disk    Nacre, on the NVMe drive     read and write    paths with no name are here
stick1  FAT32, 32 GB, "HOLIDAY"      read only: Nacre does not write sticks
> files stick:
> copy stick:NOTE.TXT disk:docs/note.txt
copied 120 bytes from stick1:NOTE.TXT to disk:docs/note.txt
> show docs/note.txt
> remove stick:NOTE.TXT
stick1: read-only; Nacre does not write sticks
> copy "stick:MY NOTES.TXT" docs/
```

Numbers, size and label come with stage 2; before it the line says `stick  FAT32`.

## 14. Decisions for the owner, and sources

| # | Question | Recommended | What follows |
|---|---|---|---|
| 1 | How is a volume written at the prompt? | **`stick:NOTE.TXT`** | A file whose own name has a colon needs a `/` in front |
| 2 | What does a path with no name mean? | **Always the disk.** No "current volume" | A little more typing for sticks; no removal on the wrong one |
| 3 | Do sticks go by their labels? | **No.** `stick`, and `stick1`, `stick2` in the order they were put in. The label is only shown | A stick that is put back has a new number |
| 4 | May `copy` also copy within the disk, on the laptop's drive too? | **Yes**, in stage 3 | From then on `copy` wants to be told where from |
| 5 | May a program be started straight from a stick? | **No.** Copy it first | One more step; nothing new can start code |

Read in December 2026.

1. AmigaDOS, working with volumes: <https://wiki.amigaos.net/wiki/AmigaOS_Manual:_AmigaDOS_Working_With_AmigaDOS>
2. AmigaDOS, `ASSIGN`: <https://wiki.amigaos.net/wiki/AmigaOS_Manual:_AmigaDOS_Command_Reference>
3. OpenVMS User's Manual, chapters 6 and 11: <https://docs.vmssoftware.com/vsi-openvms-user-s-manual/>
4. Redox, the change of path format: <https://redox-os.org/news/this-month-240131/>, <https://doc.redox-os.org/book/scheme-rooted-paths.html>
5. Windows, reserved characters in names: <https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file>
6. Windows, `cd` and the current folder of each drive: <https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/cd>, and [5]
7. Linux, `umount`: <https://man7.org/linux/man-pages/man2/umount.2.html>
8. Plan 9, name spaces: <https://9p.io/sys/doc/names.html>, <https://9p.io/magic/man2html/1/bind>
9. Fuchsia, namespaces: <https://fuchsia.dev/fuchsia-src/concepts/process/namespaces>
10. Genode, file-system session: <https://genode.org/documentation/genode-foundations/24.05/components/Common_session_interfaces.html>; virtual file system in each process: <https://www.genode.org/documentation/release-notes/14.05>

**Not verified:**

- That the volume's name in the pool can be changed in place. It is a field of a
  record that checkpoints write again, which is from reading, not a test.
- That FAT allows no colon is from Windows' rules, not the FAT specification. A hostile
  stick can hold a colon in a name anyway; `stick:a:b` still reaches it.
- How many test lines look for words that stage 1 changes.
- Whether the pool identifier is always different for two pools: the service makes
  it from the clocks at the time of formatting, where the format note says random.
- Whether two sticks need more than domains: capability places of the USB supervisor
  and the controller's sessions were not counted again.
- The current rule that one stick waits for the other is from the code and
  `docs/design-one-kernel.md` 3.6, not from a run.
