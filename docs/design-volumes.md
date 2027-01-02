# Telling volumes apart

Status: **accepted** by the owner, 2026-12-29, second version, with the recommended
answers of section 13. The stages of section 12 are being built; stages 1 to 4 are. Written
against `18444c96` (`master`) and `8f5fb65d` (`posix-1a`).

**The owner's direction (2026-12-29):** a stick is not treated differently, it is
just another volume. Sticks are told apart so that swapping them does not give the
same name: at first by the partition's name and something unique about the stick,
and with aliases. The first version, with the names `disk` and `stick`, is replaced.

Claims about the code were read in the source at those commits. Claims about other
systems cite section 14 as [n]. **(unverified)** marks what was not checked,
**(memory)** what is general knowledge. Nothing was built or run.

## 1. Summary

- **Every volume gets its name the same way**: its label, cleaned, and four digits
  made from its identity: `NACRE-4F2A`. The same stick has the same name each time;
  another stick has another one.
- **The owner can give an alias**: `alias photos NACRE-4F2A`. It is bound to the whole
  identity, not to the four digits, and no label can become or hide one.
- **A path may begin with either**: `photos:NOTE.TXT`. A name that is not there is an
  error. It never means another volume, nor a file.
- **A path with no name is on the default volume**, the pool the shell started with.
- **One set of commands for all volumes.** They differ only in rights and state. A
  FAT volume is read-only today because Nacre does not write FAT, and it says so.
- **An identity names and does not prove.** It can be copied. So work under way is
  tied to the volume as it was put in, and no right ever follows from a name.
- No change to the kernel's ABI or the disk format, and no new capability for the
  shell.

## 2. What is there today

| Thing | Today | Where |
|---|---|---|
| Files on the pool | `files`, `show`, `write`, `remove`, `folder`, `rename`, `fetch` | `console/src/shell.rs` |
| Files on a stick | `stick [folder]`; `copy` from the stick to the pool only | `user/src/bin/shell/stick.rs` |
| Which stick | One is served at a time; a second waits until the first is out. It must hold exactly one FAT32 volume that is not an EFI system partition | `user/src/bin/root/usb.rs`, `fat/src/volume.rs` |
| A changed stick | Each reader of a stick has a session number of its own, and a call with an older one is refused. **So a copy cannot go on to another stick** | `stick/src/server.rs` |
| Between two commands | The next command takes whatever stick is there and says nothing | the same |
| The pool's identity | 16 bytes, made from the clocks when it was formatted. No request gives it out | `user/src/bin/files.rs` |
| The pool's label | The format has a name for a pool's volume. The service writes `ram` into each, and no request reads it | `fs/src/format.rs`, `user/src/bin/files.rs` |
| A stick's label, serial, partition GUID | On the stick. The label and the serial are not read today; the partition's GUID and name are read and not passed on | `fat/src/`, `gpt/src/lib.rs` |

## 3. What a volume is

A volume is one tree of files that one service answers for. It has:

- an **attachment**: this volume, from when it was put in until it goes. The system
  sees this itself. For a stick it is the reader's session number; for the pool, the
  whole boot, also when its driver is replaced;
- an **identity**, read from the medium (section 4.1). It is the same next time;
- a **label**, read from the medium;
- **rights** and a **state**, with the reason for it.

**Only the attachment decides whether work may go on.** The identity decides what a
volume is called.

Not a volume: a drive; a partition nothing here can read; a pool, which *holds*
volumes (one each today, `docs/filesystem.md`); a grant on a folder, which is part of
one. The computer's other partitions, Windows' among them, are not volumes: nothing
hands them out, and this note does not change that.

## 4. The name

### 4.1 Identity

| Kind | Identity | Why these |
|---|---|---|
| Nacre pool | Pool identifier (16 bytes) and the volume's number in it | Written at formatting, never changed |
| FAT32 | Volume serial (4 bytes), number of sectors and sector size, and, on a GPT disk, the partition's own GUID | The serial alone is short and is often made from the time of formatting [1]. The GUID is made to be unique for each partition [2]. Most sticks have no GPT (memory), so it cannot be the only part |

- **The drive's and the USB device's serial numbers are never used, shown or
  stored.**
- The label is not part of it. A stick that is given a new label keeps its alias.
- Formatting makes a new volume, with a new identity.
- A digest of the boot sector, which the report writer uses for one boot, will not
  do: another computer sets a "not put away" bit in it (`fat/src/boot.rs`).
- The disk signature of an MBR is left out: another system may change it (memory).
- **With a serial of zero and no GUID** there is nothing to tell the stick by. Its
  name ends in `-0000`, `volumes` says that it has no identity, and it gets no alias.

### 4.2 The four digits

The identity is hashed (SHA-256, `sha256/`), and the first four hexadecimal digits are
shown. For the pool and for a FAT volume the form is the same, and nobody reads a
serial number off the screen.

Two volumes with the same label have the same four digits by chance once in 65,536.
More digits would not stop a forger, who can copy the whole identity, and would be
typed every time. The way the hash is made is fixed with test values, because a
change would rename every volume.

### 4.3 The label

The volume's own label; if it has none, the name of its GPT partition; if that is
missing too, the word `VOLUME`. `ram`, `NO NAME` and `Basic data partition` count as
none, since programs write them and not people.

A label is hostile: any bytes. It is cleaned before anything else sees it:

- letters `A` to `Z` and digits stay, small letters become capitals;
- every run of other characters, `:` and `/` and blanks among them, becomes one `-`;
  none stays at either end;
- it is cut after 16 characters. If nothing is left it is `VOLUME`.

`volumes` also shows the label as it is, in quotes and through `print_bytes`, when
cleaning changed it. Names are matched in either case.

### 4.4 Two at once with one name

| Case | What is done |
|---|---|
| Different identities, same four digits | `NACRE-4F2A` is refused, and the answer gives both with eight digits, which always work |
| The same label and all that is shown (a cloned stick, two with no identity, or eight digits made to match) | `NACRE-4F2A+1` and `NACRE-4F2A+2`, in the order they came. The name without a mark, and an alias for it, are refused: `there are two of NACRE-4F2A` |

**It is never silently one of them.** `volumes` also shows the USB port of each, so a
person can tell which is which. A mark belongs to the attachment and is not used again
before the next start. Today only one stick is served at a time, so neither case can
come up between two sticks yet.

A clone put in *after* the first one is taken out has the same name. Nothing on it
tells it apart. The shell does see that it is a new attachment (section 5.4).

### 4.5 Typing it

| Option | Verdict |
|---|---|
| A beginning that is enough today (`nacre:`) | **Refused.** With another stick in, the same line would mean that one, which is what names are to prevent |
| The label alone (`pearl:`), when it can mean only one volume that is there now | **The short form, 4.6**: to read and to eject, not to change or to start from |
| A mistyped name: `nacre: did you mean NACRE-4F2A?` | **A suggestion, 4.6**: only of volumes that are there, and never acted on |
| The Tab key completes it on the line, where it is seen before Enter | **Later.** The console edits the line and knows no names, so it needs an addition to the console's protocol |
| An alias | What is meant for daily use |

### 4.6 The short form, and mistyped names

**Why.** Four hexadecimal digits are typed wrongly (an owner read `PEARL-88D0` as `PEARL-8800`: a `D` looks like a `0`). The digits are there so that a
swapped stick does not get the name of the one it replaced (4.2); but to *read* a stick, being the wrong one costs little.

**The short form.** A name with no digits (`pearl:`) is taken when it can mean only one volume that is there **now**: exactly one volume has that label,
no alias is called so (names and aliases go first, as before), and no other volume's label begins with it. With two (`pearl:` and another `PEARL` or
`PEARL2`) nothing is done and both whole names are said (`two volumes are pearl: type PEARL-88D0: or PEARL-1234:`).

- It is resolved anew at **each command**, to an identity, before anything is done. Nothing that is kept holds it: aliases, policies, libraries, the
  default volume, run records and settings hold identities, and a stored name without its digits is not taken (the library's names are looked up with
  the short form refused).
- **Only a command that changes nothing and starts nothing takes it**: `files`, `show` and the other reading commands of one volume, and `eject`. The answer
  begins with `pearl: is PEARL-88D0:` and `eject` says the whole name in what it shows. **`copy`, `write`, `remove`, `rename`, `folder`, `restore`,
  `run` (`--read` and `--write` too), `policy`, `alias`, `default`, `fetch`** refuse it, and the answer gives the whole name to type
  (`pearl: this is PEARL-88D0, but a command that changes something or starts a program wants the whole name: type PEARL-88D0:`).

**What a swapped or evil stick with the same label gains.** The digits stop a *mix-up*, not a forger: they are made from the identity, and a forger who
copies the whole identity (for a FAT stick the serial, the sizes and the partition's GUID, not the files) has the exact name already (4.2, and a copy
that is there with the real one is "two of the same", 4.4). What the short form adds is for a stick that has only the *label*, and not the identity. A stick with the *label* of another and a different identity, put in **in place of** the real one
(which is pulled), is what `pearl:` then names. With the short form refused for everything that changes or starts, what it gets is that a person who typed
the label **reads** its files instead of the real stick's, and is told at once the whole name it took, which is not the one they know. That is a reading of
a stranger's files by someone who looks at the screen; it cannot write to it, make a program of it run, or leave its name in a policy, an alias or the default.
If the real stick is plugged in too, there are two and nothing is done. **Writing by the short form is not acceptable** for this reason: a `copy` that takes
the label of a swapped stick would put the person's files on a stick of the attacker's, with the whole name said only after it was done; so it is refused,
and the refusal is the one more typing the person needs (the whole name, or an alias, which is made to be the short way for daily use).

**A mistyped name** (`MY-STIK:`, `PEARL-8800:`, `PEARL-88D:`) gets `did you mean PEARL-88D0:?`. It is looked for only among the volumes that are there (the
label, and the name with four and with eight digits), as **one character wrong, missing or added, or two next to each other swapped**, or as any letters and
digits that look alike in the font (**`0 D O`, `8 B`, `5 S`, `1 I`, `2 Z`**); none for a name of fewer than three characters, and none when two volumes
would be guessed. **A guess is never acted on**: the command is refused and the name is said.

**New names.** Digits that cannot be confused would change every name that exists, or differ between volumes that have the same identity, and a name that
exists never changes (4.2): so the hexadecimal digits stay, and the suggestion above is what helps. This is left open for the day a format changes anyway.

### 4.7 Sticks that wait

One stick is served at a time (4.4). A second one plugged in was said only in the boot's log (`a second stick; it waits until the first is taken out`), and
`volumes` showed nothing, which looks like a fault. `volumes` now ends with a line for each stick that is there and is not the one served, from the USB
supervisor's own list (`nacre_stick::list`, `docs/plan-more-programs.md` 5.2):

| State | The line |
|---|---|
| Waits for the one in use | `USB port 3: a stick (0781:5581) waits: one stick at a time; take PEARL-88D0 out (eject it first)`; for a FAT stick in use: `... take NACRE-4F2A out when nothing is being copied` |
| Not used, with the reason if it is known | `... is not used: it is on a port that is not named`, `... on the keyboard's port`, `... this kernel serves no stick` |
| Port turned off until it was empty (after an eject or faults) | `USB port 1: turned off until it was empty (after an eject or faults): take out what was in it, wait a few seconds, put the stick in again` |
| Not served yet | `USB port 3: a stick (0781:5581) is not served yet` |

What a line holds is what the USB supervisor already has of the device: its port, and the maker's and the product's numbers the device says of itself. **No volume
name, label, identity or size is given for a stick that waits: none was read** (nothing is bound or opened for it, beyond today's rules), so nothing on a
stick that waits can reach the screen or a name. The question is **one read-only call on the stick endpoint**, which the supervisor alone receives on
(a stick's reader has an endpoint of its own, whose capability the supervisor hands the shell: `docs/plan-more-programs.md` 5.2), so that it is answered
while one serves; for the **shell alone** (a capability to send that no program is given), bounded at
eight sticks (an answer says when there are more, and `volumes` then says so), 2 s for the first answer and 0.3 s for each after it. Every answer is checked by the shell (`nacre_stick::list::decode`); when the supervisor does not answer (its `xhci` is
being started again, or there is none), `volumes` says what it knows and no more.

The supervisor cannot wait on the endpoint and on its own events at once, so it **wakes every 0.5 s to look at it, also
while a stick is served** and nothing else happens (before, it slept until its next 3 s look at `xhci`).

## 5. Aliases

### 5.1 The rules

- An alias is 1 to 16 small letters, digits and `_`, beginning with a letter. **A made
  name always holds a `-` and an alias never does.** So no label can become an alias,
  hide one, or be mistaken for one, and no alias looks like a made name.
- It is bound to the **whole identity**.
- A volume has at most one alias, and an alias one volume. To move it, drop it first.
- Messages use the alias where there is one.

| Command | Does |
|---|---|
| `alias photos NACRE-4F2A` | Makes it. The volume must be there |
| `alias` | Lists them, those of absent volumes too |
| `unalias photos` | Drops it |

**When its volume is absent**, an alias answers `photos is not here; it is NACRE-4F2A`.
A path never falls through to another volume.

An alias for a folder of a volume, like the Amiga's assigns [3], can come later.

### 5.2 Where they are kept

| Option | For | Against |
|---|---|---|
| In memory | Nothing to protect | Gone at the next start |
| **A file in the pool, `.nacre/aliases`** | Uses what exists | It must be kept from programs |
| An attribute of the pool's top folder | Not a file | A new request and a new right in the file service |

**Recommended: the file.** Who may write it:

- **The shell's alias commands only.** `write`, `copy`, `fetch`, `remove`, `rename` and
  `folder` refuse a path in `.nacre`, as they refuse names that begin with `.incoming-`
  today. `show` and `files` work.
- **Programs cannot.** What the shell runs gets no files today. When it can be handed
  folders, the shell **does not hand over the top folder of that volume for writing**,
  nor `.nacre`, only folders below. The service then keeps a program inside its folder.
  Two rules follow for the folder grants of `docs/design-posix.md`: no way up from a
  granted folder, and no `rename` out of it into a folder that was not granted.
- Somebody who can write the drive from another system can change it, as they can
  every file.

It is written whole or not at all, as `copy` writes. It holds at most 64 aliases, as
text, with a version.

**If it is damaged**, none of it is used: half a list could send a name to the wrong
place. The shell starts, says `the aliases cannot be read; none is in use`, and
`alias` refuses to write over it. `unalias all` puts it aside under another name and
begins a new one.

**If the pool is read-only or missing**, the aliases that are there work, and a new one
lasts until the next start and says so.

A file that does not read (`CORRUPT`) is as a damaged one: none of it is used, and
`unalias all` puts it aside. **A file that was not read, because it is damaged, because
the service did not answer or because `off` came first, is never replaced** without that,
and `alias` says that it was not read. A file (not a folder) that is called `.nacre` is
in the way of saving: it can be renamed.

### 5.3 What a forged stick can do

Anybody who has had a stick in their hands can make another with the same label and
identity. It then has the same name, **and gets the alias meant for the real one.**

| | What can go wrong | What cannot |
|---|---|---|
| **Now, reading** | `show photos:list.txt` shows another's text. `copy photos:TOOL bin/tool` brings another's file, over the old one, and if it is a program and is started, it is another's program. The alias makes the stick look trusted | It gets no right. It reads nothing, and it reaches no other volume. A copy that was under way does not go on to it |
| **Later, if Nacre writes sticks** | `copy plans.txt photos:` hands the file to whoever made the stick. `remove photos:plans.txt` removes the copy, and the real stick still has it | It reaches nothing on other volumes |

No check on a stick closes this, for a stick is a store that can be copied whole.
Only encrypting its files for their owner would, and that is another piece of work.
**An alias is a convenience and must never be described as a proof.**

### 5.4 When something about it has changed

The alias also keeps the label it was made with. The shell remembers, for this boot,
which attachment each name was last used with.

| What is seen | Reading | Changing (only once sticks can be written) |
|---|---|---|
| Another label, same identity | One line, and it goes on: `photos: its label is now HOLIDAY` | Refused until the alias is made again |
| Taken out and put in again since the last command | One line: `photos was taken out and put in again` | Refused once: `type it again if you mean it` |

**No question is asked for reading.** A careful forger copies the label as well, so a
question would stop only mistakes, and people learn to answer yes. Before a change the
cost of a mistake is higher, and one refusal is worth it.

A reader that was restarted after a fault looks like a stick put in again. That errs
on the safe side.

## 6. Paths at the prompt

1. If the part of a path before its first `/` holds a `:`, what stands before the first
   `:` is a name or an alias. Everything after it is the path.
2. **An unknown one is an error**, never tried as a file. Otherwise `remove photos:a`
   could remove a file of the default volume that is called `photos:a`.
3. A file whose own first name has a colon is reached with `/` in front, `/a:b`.
4. `photos:` alone is the top folder.
5. Quotes go round the whole word: `"photos:MY NOTES.TXT"`.
6. The address of `fetch` is not a path.

Redox had names with a colon everywhere and gave them up, because software from Unix
did not cope [4]. So the colon is for the prompt, and programs get ordinary paths
(section 10).

### 6.1 The path with no name

It is on the **default volume**: at each start, the pool the shell was started with.
`volumes` marks it. If there is none, or it has gone, such a path is refused; it does
not fall through to another.

May the owner change it? The danger is `remove a` after a line typed an hour ago.

| Option | For | Against |
|---|---|---|
| Never | A line always means the same | A stick is then not quite "just another volume" |
| **`default photos`, until the next start** | Less typing for long work on one volume | Needs the rules below |
| Kept for later starts | | A stick that is absent leaves a shell with no default; hard to notice |

**Recommended: the second, as a later stage**, with these rules:

- the prompt shows it for as long as it is not the usual one: `photos> `;
- it is tied to the attachment. When the stick goes, the default is gone and not the
  pool again, until `default` is typed with a name or with nothing;
- **`remove`, `rename`, `write`, `folder` and `fetch` refuse a path with no name while
  the default has been changed.** `files`, `show` and `copy`'s source use it.

## 7. Commands

| Command | On any volume |
|---|---|
| `volumes` | Name, alias, kind, state and reason. The default is marked |
| `files`, `show` | If it may be read |
| `write`, `remove`, `folder`, `fetch` | If it may be changed |
| `rename` | Within one volume. Across two it is refused: `copy it, look at the copy, then remove the old one` |
| `copy` | From any that may be read to any that may be changed, also within one. One file, never a folder, never onto itself |
| `run` | A program from any that may be read (section 9) |

A refusal gives the volume's own reason: `NACRE-4F2A is read-only: Nacre does not write
FAT`, `VOLUME-7C1E is read-only: the drive takes no writes`. Every other message names
the volume too: `wrote 12 bytes to VOLUME-7C1E:note.txt`.

**`stick` is dropped**, and so is the old meaning of `copy` with no names, which took
the first word to be on the stick:

- `stick` answers for a while: `type volumes, then files NAME:`;
- `copy NOTE.TXT note.txt` is first refused: `say where NOTE.TXT is`. Once files can be
  copied within a volume (stage 4) it means the default volume, as in every command.
  The gap is on purpose, so that the habit does not quietly do something else.

`write a:b text` made a file and is now refused with a message that shows `/a:b`.

- **Nothing is changed or started after a Ctrl-C typed before it began**, though asking
  a stick what it is may take long; after a second `waiting for the stick` is said.
- The pool's identity and label are kept from the last time it said them. While it
  cannot be asked, or after `off`, its name still means it, and says why it is not
  reached. A pool that has not said them since the start may have any name: then no
  stick is taken for a name, except after `off`, when nothing of the pool can be
  reached and the line says that it was not asked.
- A stick that cannot be read gives its reason, not that there is no such volume.
- `run --read` takes nothing under `/vol` that is not a volume's file.
- A `"` goes before the whole path (`"v:my notes"`); inside one it is refused, except
  in what `remove` and `rename` take away.

`volumes` prints the pool before it asks a stick, which can take 100 seconds to fail.
Something in the port that cannot be read is listed too, with no name and the reason:
`USB port 3: exFAT, which is not read`.

## 8. Services and rights

- **Two protocols stay at first, joined in the shell.** Both learn to say label and
  identity: a new request in the file service, and more in the answer to the stick's
  `OPEN` (its version goes from 2 to 3). The reader of the stick only passes on what is
  there. The shell cleans, hashes and names, in code with no system calls that is
  tested on the host.
- **When programs get files**, the stick's reader speaks the file service's protocol,
  so that programs need one library. The file service itself never parses FAT: the
  program that holds the owner's files must not read hostile sticks.
- **A grant for a program carries the attachment.** The endpoint for sticks lives for
  the whole boot, so a program that held it as it is would reach the *next* stick. The
  shell can put the attachment and the rights in the badge, and the reader refuses any
  other.
- **Limits.** The file service has 8 sessions; a command holds one on each volume it
  touches. A second stick needs two more domains, and `full` already uses 15 of 16 with
  two programs running. So two sticks at once wait for the kernel's limits
  (`docs/limits.md`). A stick with several FAT32 volumes, refused today, can come before
  that: one reader could serve each as a volume of its own.

**Nothing gets wider:**

- The shell holds the two capabilities it has today, **and one more while a stick is served as a Pearl volume**
  (`docs/design-pearl-sticks.md` 5; decided by the owner's coordinator for PS2a). Why: a Pearl partition is a pool of
  the file service's own kind, not FAT, so the stick's reader (which parses hostile FAT) does not speak for it and
  the shell must reach the service that does. It is one send-and-grant capability on that service's endpoint,
  badged for the shell, which the root task derives for each `OPEN` on the stick endpoint (answer `Pearl`) and
  revokes when the stick or its service goes; the shell keeps one at a time (`user::stick::grant`). It reaches
  nothing but that stick's partition, which the service was given as a read-only range of the driver alone. The
  shell treats it as it treats a FAT stick today, and more strictly for now: read-only, no program is started
  from it or handed folders of it, nothing is copied from it (`show` and `list` only). Two protocols never share
  one endpoint: the stick endpoint still speaks the reader's protocol, and its `OPEN` answers `Pearl` with the
  grant instead of a session. A name is text.
- **Writing to a stick stays off in `full`.** Nothing in it holds a way to do it,
  whatever the shell says. `docs/design-stick-write.md`, accepted 2026-12-31, is for a
  kernel of its own, `full-save`: its command is `copy`, and its rules (the mark
  `NACRE.RPT`, new files only, top folder only) become reasons: `read-only: it has no NACRE.RPT`. A copy to the pool
  replaces a file of that name, and one to a stick then does not; `help` must say so.
- The read-only build refuses in the service and the driver as before. The gate of the
  laptop's drive is not touched and no name reaches it.
- The report builds have no shell and no volumes.

## 9. Starting programs from any volume

It follows from the principle: a program is a file, and a volume that may be read has
files.

- **Authority: nothing changes.** The program gets a console and a budget, wherever it
  came from. The volume it came from is not handed to it.
- **The file is read whole before it is checked and started**, so pulling or changing
  the stick later changes nothing in it.
- **Where code comes from changes in one way.** Today it takes two commands, `copy` and
  `run`, to start code from a stick, and a copy stays in the pool to look at. Then it
  takes one, and nothing stays. Whoever hands over a stick can already offer a program,
  but a forged stick under a known alias now comes one step closer to running.
- The risk that remains is the one `docs/design-posix.md` 9.1 names: such a program can
  use up the machine's threads and domains.

**Recommended: allow it.** The shell says where the program came from when it starts
one from a volume that is not the default: `started tool from photos (NACRE-4F2A)`.
It is a decision for the owner (section 13), because the laptop's writing build was
allowed programs from files for testing, with a copy to the pool in mind.

## 10. Programs' paths

| Option | For | Against |
|---|---|---|
| `/photos/DCIM` | Short | A folder `photos` of the default volume has the same path |
| **`/vol/photos/DCIM`** | Cannot be mixed up with `/src` from the default volume; `/vol` lists what was handed over | Four characters more |

**Recommended: `/vol/`.** It fits `docs/design-posix.md` 4.3 with no change to its
examples:

- `--read /src` gives `/src`, from the default volume, as there. `--read photos:DCIM`
  gives `/vol/photos/DCIM`, and `--read NACRE-4F2A:DCIM` gives `/vol/NACRE-4F2A/DCIM`.
  The alias or the name, as it was typed, but in its own letter case.
- With an alias the path stays the same when a stick gets a new label.
- A folder `/vol` of the default volume cannot be handed over under that name.
- `run` prints what it handed over. Arguments stay text and grant nothing. So far single
  files are handed over this way (`run --read`), a volume's as `/vol/<name>/<path>`;
  folders are stage 5.
- The current folder is `/`, a list of what was handed over. `chdir` changes text.
- `rename` between volumes gives `EXDEV`, writing where it is not allowed `EROFS`, and a
  volume that has gone `EIO`, also when a stick with the same name is put in.

## 11. What others do

| System | How | Taken | Left |
|---|---|---|---|
| **Amiga** | A disk's label is its name, wherever it is put in; if it is missing the system asks for it. `ASSIGN` gives names to folders [3] | Label as the start of a name; the colon; aliases; "not here" instead of another disk | The label alone: two disks can have the same |
| **VMS** | `device:[directory]file`; `MOUNT` makes a volume accessible to one's process; logical names, kept in tables of the process or the system [5] | Aliases that belong to the person | Names that translate into further names |
| **Linux** | `fstab` may name a volume by label or UUID, because device names change with the order of detection [6] | Identity rather than order | Labels as proof of anything |
| **DOS, Windows** | A letter for each; a current folder on each drive [7] | | Letters that move; hidden state |
| **Unix** | One tree with volumes in folders | Ordinary paths, for programs | A path does not show which volume it is on |
| **Plan 9, Fuchsia** | Each process group [8] or component [9] has its own names; Fuchsia has no global root | A program sees what it was handed | Several folders laid over one place |
| **Genode** | File-system sessions given by the parent, and a virtual file system in each process [10] | One protocol for all kinds of store | |

## 12. Stages

New line names are proposals.

| Stage | Content | Host tests | Boots |
|---|---|---|---|
| **1. `volumes`** | Both services say label and identity; names; the command `volumes`. Nothing else changes | Cleaning of labels (every byte, empty, long, `:` and `/`); fixed test values for the digits; no identity; clashes. The stick's messages with hostile answers | `x86-full-volumes`: two sticks in turn with the same label have different names; the first has its old name when it is back, and after a restart |
| **2. Names in paths** | `name:path` in all commands; the volume in every message; `show` on a stick; `stick` and the old `copy` go | Section 6, rule by rule; an unknown name never reaches a file command | `x86-full-volumes-paths`: an absent volume's name is refused, and a file called `NACRE-4F2A:a` is left alone. The `x86-full-stick`, `-copy`, `-shell-files`, `-shell-folders`, `-off` lines, and those on the NVMe drive |
| **3. Aliases** | `alias`, `unalias`, the file, section 5.4 | A label that tries to be an alias; a damaged file at each byte; a read-only pool | `x86-full-volumes-alias`: kept over a restart; a clone gets the alias and the shell says it was changed; `write .nacre/aliases` refused |
| **4. The rest of the same commands** | `copy` within a volume; `run NAME:path`; `default` | Same file, other letter case; the rules of 6.1 | `x86-full-volumes-copy`, with a power cut; `x86-full-volumes-run` |
| **5. Volumes for programs** | With stage 3 of the POSIX layer: one protocol, grants tied to an attachment, `/vol` | A grant for an earlier stick is refused | `x86-full-posix-volumes`: a stick is changed for a clone under a program |
| later | Tab; several volumes on a stick; two sticks; writing sticks (its own decision) | | |

What it looks like after stage 3:

```
> volumes
VOLUME-7C1E         Nacre pool, NVMe drive   read and write   default
NACRE-4F2A          FAT32, USB port 3        read-only: Nacre does not write FAT
> alias photos NACRE-4F2A
photos is NACRE-4F2A
> files photos:
> copy photos:NOTE.TXT docs/note.txt
copied 120 bytes from photos:NOTE.TXT to VOLUME-7C1E:docs/note.txt
> remove photos:NOTE.TXT
photos is read-only: Nacre does not write FAT
      (the stick is changed for another one, also labelled NACRE)
> files photos:
photos is not here; it is NACRE-4F2A
> volumes
VOLUME-7C1E         Nacre pool, NVMe drive   read and write   default
NACRE-91B0          FAT32, USB port 3        read-only: Nacre does not write FAT
```

## 13. Decisions of the owner

All three answered **yes**, as recommended (2026-12-29).

| # | Question | Recommended | What follows |
|---|---|---|---|
| 1 | May a program be started straight from any volume that can be read, a stick among them, on the laptop too? | **Yes.** It gets no more than any other program | Code from a stick is one command away and leaves no copy. If no: copy it first |
| 2 | May `copy` also copy within the laptop's own Nacre partition? The answer of 2026-12-28 was about copying from a stick | **Yes** | One more command that writes there, inside the same partition and gate |
| 3 | May the default volume be changed? | **Yes, until the next start**, and what changes files then needs a name | Safe removal; a little more typing. If no: a path with no name is always the pool |

## 14. Sources and what is not verified

Read in December 2026.

1. `mkfs.fat`, option `-i`: <https://manpages.debian.org/testing/dosfstools/mkfs.fat.8.en.html>
2. UEFI 2.10, chapter 5: <https://uefi.org/specs/UEFI/2.10/05_GUID_Partition_Table_Format.html>
3. AmigaDOS: <https://wiki.amigaos.net/wiki/AmigaOS_Manual:_AmigaDOS_Working_With_AmigaDOS>, <https://wiki.amigaos.net/wiki/AmigaOS_Manual:_AmigaDOS_Command_Reference>
4. Redox: <https://redox-os.org/news/this-month-240131/>, <https://doc.redox-os.org/book/scheme-rooted-paths.html>
5. OpenVMS User's Manual, chapters 6 and 11: <https://docs.vmssoftware.com/vsi-openvms-user-s-manual/>
6. `fstab`: <https://man7.org/linux/man-pages/man5/fstab.5.html>
7. Windows: <https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file>, <https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/cd>
8. Plan 9: <https://9p.io/sys/doc/names.html>, <https://9p.io/magic/man2html/1/bind>
9. Fuchsia: <https://fuchsia.dev/fuchsia-src/concepts/process/namespaces>
10. Genode: <https://genode.org/documentation/genode-foundations/24.05/components/Common_session_interfaces.html>, <https://www.genode.org/documentation/release-notes/14.05>

**Checked while stage 1 was built** (2026-12-30), in the source of util-linux
(`libblkid/src/superblocks/vfat.c`) and FreeBSD (`sys/fs/msdosfs/bootsect.h`,
`sys/geom/label/g_label_msdosfs.c`), not in the FAT specification: a FAT32 serial is
bytes 67 to 70 of the boot sector, the boot sector's copy of the label bytes 71 to 81,
and the label is also the root folder's entry with the volume attribute. util-linux
shows the root's; FreeBSD looks at the boot sector's first. **Nacre takes the
root's alone**: the other is left behind by some that change a label.

**Not verified:**

- Whether sticks sold in one batch share a serial. If they do, they behave as clones,
  and formatting one again helps.
- That nothing but formatting changes a FAT volume's serial or a partition's GUID.
  There are tools that do it on request.
- Which identity and label the owner's own stick has, and so its name.
- Two pools formatted on machines with no wall clock could in theory get the same
  identifier, since it is made from the clocks.
- Whether the shell can learn the USB port of a stick without a new message from the
  USB supervisor.
- That the file service will keep a program inside a granted folder: it has no folder
  grants yet.
- How many test lines look for words that stage 2 changes.
