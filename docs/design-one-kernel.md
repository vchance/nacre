# One kernel with everything

Status: **approved**, 2026-12-26, written against `bfa7552`. Stage 1 is built; where the
code turned out different from the proposal, the section says so. Citations of lines are
still of `bfa7552`.

Wanted: one x86-64 kernel with the shell, the file service on a disk, the
supervised network, the USB keyboard and USB sticks, and shell commands that
list a stick's files and copy one into Nacre's own files. The stick is read only.

Claims about the code cite `file:line` at `bfa7552`. Counts were made by reading;
none was measured. Line counts of future code are estimates.

## 1. Questions for the owner

**No change of the kernel ABI, the disk format, or a security or durability rule
is needed.** Two choices are the owner's. The plan below stands without an
answer: it takes the recommendation.

1. **The laptop has no disk for this kernel.** Files need virtio-blk. The laptop has an
   NVMe drive, which Nacre may write only in its window. So on the laptop this kernel
   gives the shell, the USB keyboard and the list of a stick's files, and `copy` says
   that there is no file system. Should NVMe come in? Recommended: **no, not here.**
   A kernel that writes the owner's drive is built for one window on one drive
   (`kernel/Cargo.toml`, `nvme-write`), and that is a decision of its own, as
   `docs/design-shell-files.md` 3 says.
   *Changed (owner, 2026-12-27): NVMe is in, tested in QEMU alone (section 11).*
2. **Long file names.** `docs/design-usb.md` 13, decision 6, has 8.3 names only. A
   PC's `Meeting notes.txt` is then listed as `MEETIN~1.TXT`, and is copied by that
   name. Recommended: **keep it for now**, and add long names to the list later as a
   small stage of their own (stage 6), if the short ones annoy. **The owner approved stage 6;
   it is built (section 8).**

**To know:** a system may have 16 programs' domains (`core/src/scheduler.rs:97`).
This one uses 13 and leaves one spare, so the shell can run **two programs at
once**, not eight (section 4.3).

## 2. The shape

```
root ── console
  ├──── netroot (root's program again) ── vnet or igb, net
  ├──── usbroot (root's program again) ── xhci, usbkbd, usbdisk, usbread
  ├──── block, files                      (root's own thread, for the whole boot)
  └──── shell
```

- **A second supervisor, as the network has.** Root has one thread, and with a disk it
  never comes back from supervising it: `virtio` returns only when the shell ends
  (`user/src/bin/root.rs:944-949`, `supervise_storage.rs:572-582`), and USB comes after
  it (`root.rs:954-962`). `docs/design-usb.md` 4.5 asked for a thread of its own. A
  **program** of its own is better: root's 32 places do not hold both
  (section 4.1), and the pattern exists (`hand_over`, `root.rs:1696-1731`). The image is
  the one `netroot` already is; the argument's low byte says which supervisor it is
  (`root.rs:1891`).
- **One new program, `usbread`**, parses FAT. All else exists.
- **One new feature, `full`**, which implies `shell`.

### 2.1 Who holds what

| Program | Gets | Does not get |
|---|---|---|
| `root` | As today in `shell-net` | Keeps nothing of USB after the hand-over |
| `usbroot` | The boot information; the controller's function (`CONTROL`) and BAR; the console capability that may send `KEYS` and nothing else, only where `usb-keyboard=` names a port (`KEYS` carries scan codes as a keyboard's: its holder types at whatever has the console, and can read nothing and write nothing else); the stick endpoint, all rights; the images `xhci`, `usbkbd`, `usbdisk`, `usbread`, `options` | Device control: it can claim nothing else. No console output, files, network, entropy or clock |
| `xhci`, `usbkbd`, `usbdisk` | As today (`docs/design-usb.md` 3.2) | |
| `usbread` | One block session on its `usbdisk`, with a badge that reads; `RECEIVE` on an endpoint of its own; a signal that says it is alive | Any device, the console, files |
| `shell` | As today, and a capability to call the stick endpoint, in slot 4 (free today: `user/src/link.rs:201-209`) | What it runs gets none of it, as with files and the network |

Root claims the controller itself, with `claim` as it is (`root/usb.rs:96`), and gives
function and BAR away, as it does for the network. `usb::run` (`root/usb.rs:186`) is cut
in two there: claim, and supervise. The BAR's size fits in the argument (at most 256
pages, `root/usb.rs:50`), so no greeting call is needed.

### 2.2 The order of the start

1. The console. The `KEYS` capability is derived before anyone else has the console, as
   today (`root.rs:929-936`).
2. The network: claim, `netroot`, and root forgets its images.
3. USB: claim, `usbroot`, and root forgets its images. Before the disk, since a disk may
   take 90 s to be given up.
4. The disk and the file service.
5. The shell, with up to three grants. Then root supervises the disk, for good.

Keys typed on the USB keyboard before the prompt go to the console's line, as those of the
PS/2 keyboard do.

### 2.3 When a part fails

| Fails | What happens | The others |
|---|---|---|
| `usbread` | Ended with its `usbdisk`, both started again. A command in progress fails: a call it has taken ends at once; one still queued is answered when `usbroot` next refuses callers or a new `usbread` takes it | Keyboard goes on |
| `usbdisk` | As today: started again, after the limit the port is off | Keyboard goes on |
| `usbkbd` | As today | The stick goes on |
| `xhci` | As today: its class drivers end, all start again; after the limit USB is off until the next boot | Disk, network, shell: untouched. Serial and PS/2 still type |
| USB given up, or none | `usbroot` ends and the stick endpoint closes: the shell says that USB is off | Untouched |
| `usbroot` itself | What it started runs on, and nothing starts it again, as with `netroot` (`docs/design-shell-net.md` 2). An unplugged stick is not followed by the next | Untouched |
| `block`, `files`, `net`, driver | As today. A copy that the file service's end cuts ends with "the file system was restarted; try again"; one whose pool was opened again, with "the file system failed and was opened again; nothing was changed", as the driver's end and a failure of the disk are not told apart | USB untouched |

## 3. Reading a stick

### 3.1 The program `usbread`

A stick is hostile input. It is parsed by `usbread` alone, never by the shell, the file
service or a supervisor. A wrong `usbread` can lie about one stick and nothing more:
its only capabilities are that stick and the shell's calls.

**It takes the place `usbfat` has in the write build.** The supervisor already has
the seam: one program for each `usbdisk` that serves, both ended together, one endpoint
for the whole boot, and an answer from the supervisor while there is no stick
(`root/usbsaver.rs`). A second file there, `usbreader.rs`, starts `usbread`, where the
kernel carries it, and makes nothing where it does not. With it
`self.reports` is there, so the supervisor runs neither the pattern test of the first
stick nor the pattern check of later ones (`usbsupervise.rs:599`, `:744`), which must not
meet an ordinary stick.

- **A new `usbread` for each stick.** Nothing one stick did to it reaches the next.
- **It cannot write.** `usbdisk` is built without `write`, so the command is not in the
  image (`user/src/bin/usbdisk.rs:8-11`); `usbread`'s block device answers every write
  with a fault; the range it gets reads only. `nacre-report`, which can send `WRITE`, is
  not used.

### 3.2 The interface

Calls on the reader's endpoint; one session, the shell's. (Since `nacre-stick` version 5 each stick's reader has an endpoint of its own,
which ends with it; the stick endpoint is the supervisor's, and gives the shell the way to the reader: `docs/plan-more-programs.md` 5.2.
The table below says what `OPEN` answers; what `usbroot` answered there for a reader, it now answers to `TAKE`.) The shell brings a buffer of 16
pages, **its own memory**, so that a `usbread` that dies takes nothing from under the
shell. `usbread` touches it only through `user::guarded`.

| Call | Says | Answer |
|---|---|---|
| `OPEN` | The buffer | A session number, whether the volume was put away cleanly, the USB port, and in the buffer what tells the volume from others (`docs/design-volumes.md` 4: label, serial, sectors, the partition's GUID and name; version 4); or why it cannot be read (NTFS, exFAT, several volumes ...), and the port |
| `LIST` | A folder's path in the buffer, the entry to start at | Entries in the buffer (short name, long name if any, size, folder or not, `findable` or not), and where to go on |
| `FILE` | A file's path | Its size; it is now the open file |
| `READ` | An offset | At most 64 KiB in the buffer: one run of clusters, so one call to the disk |
| `CLOSE` | | The buffer is not touched any more |
| `GRANT` | The paths of 1 to 4 folders in the buffer, and a number the shell chooses, above all before | The number: the badge of a program that may read below them (`docs/design-posix.md` 8.2) |
| `UNGRANT` | That number | |
| `ATTACH` | The buffer, by a badge of a grant | The program's session |

- **A piece of a `LIST` may be empty** and still say where to go on: one call reads a
  bounded part of a folder. Only the absence of that place ends the list.
- **`findable`** says whether the entry's name asks for it (`docs/fat.md`, names). One
  that is not can be listed and not copied.
- Every call but `OPEN` carries the session number, which is new for each `usbread`. So a
  copy can never go on with **another** stick.
- `usbroot` answers `TAKE` with why there is no reader when no `usbread` runs: no stick, or it is still being
  started.
- **A volume that cannot be read** does not end `usbread`: it stays, and `OPEN` says
  why. Nothing is counted against the port.
- **Time.** A disk call has 45 s. `usbread` begins no further one when a request has
  taken 45 s, and says that it gave up; the shell waits 100 s for an answer. A good stick
  comes nowhere near that. Ctrl-C is heard between calls, as with files. A `usbread` that is
  silent for 150 s is ended, as `usbfat` is (`root/usbsaver.rs:33`).
- The shell copies each piece out of the buffer once, then looks at it. Names are
  printed with `print_bytes` and `print_listed` (`console/src/shell.rs`), so a name cannot drive the
  terminal.

### 3.3 The commands

| Command | Does |
|---|---|
| `stick [folder]` | The names in a folder of the stick, with sizes |
| `copy <file on the stick> <file>` | Copies it into Nacre's files. A file of that name is replaced, whole |

The shell splits a command at blanks. **A name with a blank goes in double quotes**
(`stick "my dir"`, `copy "MY NOTES.TXT" notes`): a `"` that begins a word, to the next `"` that
ends one, with a blank between them, around the whole path. Quotes with no blank between them are
part of the name. A quote that is not closed, or with more of a word after it, is refused. The same
for every command that takes a name, `write` included (`docs/design-shell-files.md`).

**No half file under the final name.** `copy` uses `Incoming`, which `fetch` has
(`user/src/bin/shell/storage.rs:205-292`): the bytes go to `.incoming-<name>`, 512 KiB
a transaction, and the last transaction, a durable one, removes the old file and gives
the new one its name. It is finished only when as many bytes came as `FILE` said.

| In the middle of a copy | What is left |
|---|---|
| The stick is pulled, or its driver or `usbread` ends | A call `usbread` has taken ends at once (`GONE`), or is answered that the stick failed, when the drive went before `usbread` did; one still queued is answered when `usbroot` next refuses callers or a new `usbread` takes it (the session is not known). `abandon` removes the part; the old file stays |
| Ctrl-C | The same |
| A sector cannot be read | The same, and the shell says so |
| The file service is restarted | "try again"; the part is removed in a new session, as `fetch` does |
| A power cut | The old file or the new one. `.incoming-<name>` may be left; the next copy to that name replaces it |

### 3.4 What `fat` needs

Today it reads a **whole file** into memory (`fat/src/volume.rs:80`), lists only the
root's names (`fat/src/dir.rs:206`), and takes only letters and digits in a name
(`fat/src/dir.rs:30`), so it could not open `MEETIN~1.TXT` or `MY_FILE.TXT`. New, for
reading only:

- the entries of any folder, from a place on;
- a file opened as its checked chain and size, and a read at an offset;
- all characters FAT allows in a short name, **for finding a file**. New files keep the
  strict rule.

### 3.5 Limits

| What | Limit | Where from |
|---|---|---|
| File system | One FAT32 volume on the stick, not an EFI system partition | `Volume::open`, `fat/src/volume.rs:45`. Unchanged: a stick made from `laptop-stick.py`'s image is refused |
| Names | Short (8.3) and long (stage 6). A short name's bytes that are not ASCII are shown as `\xNN` and cannot be typed; such a file is copied by its long name, where it has one. A name with a space goes in quotes (3.3) | `docs/fat.md`, names |
| Depth | 16 | `fat/src/volume.rs:16` |
| Entries of a folder | 65 536; listed a piece at a time | `fat/src/dir.rs:14` |
| A file | 64 MiB; larger ones are listed and refused by `copy` | `fat/src/volume.rs:14`; bounds the chain's list to 512 KiB |
| Folders in Nacre | Must exist; `copy` makes none | `docs/design-shell-files.md` 1 |

### 3.6 Which stick

Today only a stick on port 2 is driven, a constant of the tests (`root/usbdisk.rs:35`).
The rule itself binds sticks on any port, read only (`docs/design-usb.md` 5.2). In this
kernel:

- **Any port but the one `usb-keyboard=` names.** The port becomes a field of the
  supervisor's state.
- **One stick at a time**, for want of capability places (4.2). The one listed first is
  served; another is listed with "waits until the first is taken out".
- **A stick that cannot be read makes way** for one that waits. Otherwise the stick the
  computer was started from, with its EFI partition, would keep the others out.

**The keyboard rule does not change.** Only the port in `usb-keyboard=` types, whatever
is on it. A stick is never a keyboard: a device that shows both gets its keyboard
interface bound only on the named port, and there its storage is not driven.

## 4. The counts

These counts are of capability tables of 32 places, which every program had
until ABI 4.5 (2026-12-27). A table has 64 now: what was measured with the
change is in 10.4.

### 4.1 Root's 32 places

Held before anything starts: information, control, entropy, clock (the seed is
given up first, `root.rs:1899`), the budget, and 16 images: **21**. Starting a program
takes four more for a moment (budget, domain, memory twice: `user/src/spawn.rs:115-145`).

| Moment | Held | With a start |
|---|---|---|
| Console: 7 of its own (`root.rs:793-828`) | 28 | **32** |
| The same, the network driver not needed forgotten first | 27 | 31 |
| `netroot` | 26 | 30 |
| `usbroot` | 24 | 28 |
| First `files`, with `store` | 25 | 29 |
| The shell, beside the supervised disk | 27 | **31** |
| From then on | 22 | 26 |

- The shell's start took 31 in the former `shell-net` too, by the same count: the stick's
  grant takes the place of the empty device tree page (`kernel/src/kmain.rs:535-557`).
- **Two easy gains**: which network card there is, is looked at before the console starts,
  and the other driver is forgotten; and entropy and clock are deleted after the
  network's hand-over, as the write build does (`root/usb.rs:209-212`). The shell's start then
  peaks at 29.
- The line "N slots are free beside the shell" counted too many: the library did not know
  of places the kernel filled until it hit them (`user/src/slots.rs:8-13`). Stage 1
  reserves them at the start, so that the line is true and a test can hold it.

**Built in stage 1.** The library reserves what `Boot::read` mapped, root its control,
entropy and clock, and `netroot` what it was handed. A PC's empty device tree page is
not reserved but deleted: it holds nothing and no program reads it. Both easy gains are
in. The line now also says the fewest places free up to then. Measured on the
disk-and-shell kernels, the same with `virtio-net` carried or not:

| Kernel, boot | Free beside the shell | Fewest up to then |
|---|---|---|
| `shell-net`, a card | 12 | 4 |
| `shell-net` with no card, `shell-files` | 12 | 5 |

These are of the kernels before stage 7; the boots of `x86-full-shell-files` and
`x86-full-shell-net*` hold `full`'s (8.1). With no reservations the
same boots counted 15 and 16.

**Measured in stage 3** (`full`, x86), in place of the counts above where they differ:

| Boot | Free beside the shell | Fewest up to then |
|---|---|---|
| A card, a controller and the disk | 12 | 3 |
| A card and the disk, no keyboard driven | 12 | 4 |

The boots of `x86-usb-kbd`, `-kbd-kill`, `-root-ends` and `x86-full-shell-net*` measured
these; what the boots hold now is in 8.1.

### 4.2 `usbroot`'s 32 places

| | Places |
|---|---|
| Information, budget, 4 images (`options` is deleted once read) | 6 |
| Function, BAR, `KEYS`, stick endpoint | 4 |
| The list's lock, two notifications for signs of life, a reply object | 4 |
| `xhci` (`usbsupervise.rs:319`) | 6 |
| `usbdisk` and `usbread`, two each | 4 |
| **Running, no keyboard** | **24** |
| `usbkbd` running: two more | 26 |
| `usbkbd` being started: 4, and 4 for the start | **32** |

That is full. And a keyboard and a stick that start **together**, the usual case at boot,
would need 33. So:

- the two notifications for signs of life become one, with a bit each;
- **one program is started at a time**: no bind while another driver has not reported.

The most is then 31. `usbread` reports by a signal, not by an endpoint of its own. A
second stick would take four more: that is why there is one.

**Measured in stage 3**, with `xhci` and `usbkbd` alone: 15 places free once the keyboard
types, 10 at the fewest, while `usbkbd` is started; so 22 held at the most. The keyboard's
boots hold the 10. Stage 4 adds two images, the stick endpoint and at most four places for
its two programs: 29, under the estimate above, to be measured then.

### 4.3 The other limits

Stage 3 has 11 domains and the shell's 2, 13 of 16; `usbroot`'s budget is 4 096 pages until
stage 4 brings `usbdisk` and `usbread`.

- **Images: 16 of 17** (`abi/src/lib.rs:1262`): console, shell, demo, crash, block, store, files, vnet, igb,
  net, netroot, xhci, usbkbd, usbdisk, usbread, options. (Since: `usbnet`, section 10,
  and `nvme`, section 11: 18 of 18. Since: `crash` left `full`, whose place the
  entry `log` has, the kernel's log, `docs/terminal.md`: 18 of 18.)
- **Domains: 13 of 16**: root, console, shell, block, files, netroot, a network driver,
  net, usbroot, xhci, usbkbd, usbdisk, usbread. The shell's limit is 8 programs
  elsewhere (`shell.rs:31`). With all of 16 taken, a stick put in could not be served, and
  that would be counted as the stick's failure until its port is off. So **the shell's limit
  is 2 in this kernel**: 3 would make exactly 16, with nothing spare. It also keeps the
  shell's own places enough for a copy.
- **Sessions of `xhci`: 2 of 3** (`user/src/link.rs`, `SESSIONS`).
- **Memory**, budgets in pages of 4 KiB:

| | Pages |
|---|---|
| Console 256, shell 4 096 (`root.rs:732`) | 4 352 |
| `block` 1 024, `files` 6 144 (`root.rs:968`) | 7 168 |
| `netroot` and all it starts (`root.rs:1734`) | 3 072 |
| `usbroot`: itself 1 024, `xhci` 2 560, `usbkbd` 256, `usbdisk` 1 024, `usbread` 1 024, spare 256 | 6 144 |
| Together | 20 736, **81 MiB** |

  The former `shell-net` had 57 MiB. The boots have 256 MiB.
- **CPU.** The shell kernels set no priority and no share; every program is best effort.
  That stays. `usbroot` sleeps, and wakes every 2 to 3 s for its looks.

## 5. The devices

- **Disk**: virtio-blk, or where there is none an NVMe drive (section 11).
- **Network**: both `vnet` and `igb` are carried. Before stage 1 the image chose
  (`root.rs:1568`). Root now looks which card is there before the console starts and forgets
  the other driver, so that the rest of the code still sees one image
  (`choose_network_driver`; the rule is `nacre_igb::device::driver_for`, with host tests).
  A card that may be handed out (confined, not trusted) decides before one that may not, so
  that a refused virtio-net does not keep a good Intel card out; where none may, the cards
  that are there decide, so that the refusal names what is wrong. A virtio-net counts if it
  is one `vnet` takes: a transitional one does not keep an Intel card out, and one that shares
  its group may not be handed to `vnet`. Both drivers' claims follow the same rule: the first
  card that may be handed out, and where there is none, the first, for its refusal.
  `netsup.rs` needs no change.
- **USB**: the first controller that may be handed out, as today (`root/usb.rs:94`); the
  others are named in the log and left alone. A second one would be two more domains at least,
  and a port number would no longer say which connector is meant. On the laptop
  only one can be claimed (`docs/design-usb.md` 10.6).

## 6. A trap: the boot options

This kernel must carry the `options` image, for `usb-keyboard=`. Root's storage code takes
that image as the sign of a **test kernel**: with it the driver traces its writes, and
`driver-stuck=`, `files-rewire=`, `files-group=` and `kill-seed=` are obeyed
(`supervise_storage.rs:144`, `:165`, `:263`, `:525`, `:539`). A line in a file on the boot
stick could then have the file service killed.

There is a second one. A forgotten image is unmapped, but `Boot::image` still returns
its old address and length (`user/src/boot.rs:102`). Storage would read `options` after the
hand-over to `usbroot`, and root would fault.

So, first of all: `Boot` forgets an image when root does, and the storage code reads
options only in a `restart-test` kernel, by feature. In `full` only `usbroot` reads them, and
only `usb=off` and `usb-keyboard=`. (`netroot` is not given the image, so it has none.)

**Built in stage 1.** `Boot::forget` deletes the capability; from there `image` has the
name as empty and `entries` leaves it out, so that a slot used again is never taken for
the image. `user` has a feature `restart-test`, which `kernel/build.rs` turns on for the
kernel's, and `supervise_storage::test_options` is the one place the storage code (the
driver's trace among it) reads them. The network's supervisor is left as it was: it reads
them as root in the `net-restart-test` kernel, and as `netroot` has none.

**Built in stage 3.** `usbroot` is given the `options` image and reads `usb-keyboard=` from
it. The root task reads one thing more than the text above says: `usb=off`, before the
claim, since a claim is not undone and switches off what shares the controller's group. It
reads it with the same parser, which knows no other word. The boot `x86-usb-kbd` carries the
test kernels' words in its options file and shows none of them obeyed.

## 7. The features

| Feature | Becomes |
|---|---|
| `full` | New: this kernel. x86-64 only |
| `shell-usb`, `shell-usb-crash` | Go away. Their boots run on `full` and `full-crash` |
| `shell-files`, `shell-net` | Go away as kernels in the last stage; their boots run on `full` |
| `shell-net-crash` | Becomes `full-crash`: the network's and the keyboard's faults in one test kernel (8.1) |
| `igb` | Stays for the network test kernels. `full` has both drivers |
| `shell` | Stays: AArch64 has it, and it is the smallest |
| `usb`, `usb-restart-test` | Stay: the tests of the USB programs, with their pattern sticks |
| `usb-write`, `usb-save`, `usb-report` and their tests | **Stay apart.** Each writes a stick, or is a report of its own |
| `block`, `nvme-*`, `storage-bench`, `hw-report`, `restart-test`, `net*`, the fault tests | Stay apart |
| `full-nvme-write`, `full-nvme-crash` | `full` whose NVMe driver can write, and its test kernel (section 11) |

`full` does not build with `usb`, `usb-write`, `nvme-write`, `nvme-zero` or any restart
test (`compile_error!`, as at `kmain.rs:37-46`). The script already refuses a kernel that
carries the marks of the code that writes sticks (`scripts/test-matrix.py:677-685`), and
that check covers `full` with no change.

## 8. Stages

Each is one pull request that is useful or testable alone, in this order. Stage 2 depends on none
of the others.

| | Stage | Lines, code + tests | Boots |
|---|---|---|---|
| 1 | **Room in root**: `Boot` forgets; options by feature; the true count of places; the network driver by card, where both are carried | 150 + 60 | `x86-virtio-blk-shell`, `-shell-net`, `x86-shell-net-restart`; one storage restart line, one `x86-igb` line, one `x86-net` restart line |
| 2 | **`fat` reads**: folders, a file at an offset, all short names | 250 + 300 | None: host tests and the fuzz target `fat_volume` |
| 3 | **`full` with the keyboard**: `usbroot`, the feature, the claim cut from the supervision, one start at a time | 300 + 200 | `x86-usb-kbd` and `-kbd-kill` on `full`, with disk and network; the shell-net script on `full`, once with virtio-net and once with `igb`; new: `xhci` given up while files and network go on. `x86-usb-list` and `-kill`, as the shared code changed |
| 4 | **`stick`**: `usbread`, its interface and client, `usbreader.rs`, any port, one stick at a time and the one that makes way | 700 + 300 | New: `x86-full-stick`: folders and odd names listed; an NTFS stick and one with an EFI partition, said; a stick on the keyboard's port not driven; the stick's traffic captured, with no write command, and its image unchanged. Again `x86-usb-read`, `-cycle`, `-join-report` |
| 5 | **`copy`** | 150 + 300 | New: `x86-full-copy`: files of 0 bytes, one cluster, 5 MiB, one too large; the host reads the disk and compares. `x86-full-copy-pull`: pulled in the middle, another stick put in, `usbread`, `usbdisk` and `xhci` ended by the seed: the old file is whole each time, and the next copy works |
| 6 | **Long names** (question 2; the owner approved it) | 150 + 200 | `x86-full-stick`, `x86-full-copy` |
| 7 | **Folding**: `shell-files`, `shell-net` and what is left of the old kernels go; README; a stick of `full` for the laptop | 100, and as much removed | All shell lines on `full`; the check of the stick's image |

**Built in stage 4: `usbread`, its interface and the shell's client.** No kernel carries
the program yet, so nothing of it has run on Nacre.

- `stick/` (`nacre-stick`): the messages, their encoding and limits, what `usbread` does
  with a call, its block session, which has no write, and the shell's checks of every
  answer. Pure, with host tests of both sides over volumes built by hand.
- `user/src/stick.rs`: the shell's calls and buffer (`user::stick::open`), and the slots.
- `user/src/bin/usbread.rs`: the program. A call it is not asked for by `CALL` is
  dropped; a buffer that is not 16 pages of memory is refused.

A name with a `/` in it cannot be in a path: `/` is between names, and no file is found
by such a name. A disk call that is not answered in 45 s fails that request
(`the stick failed`); the block buffer is left alone until the block session was opened
again.

**Built in stage 4: joined into `full`.** `usbroot` starts one `usbread` for each `usbdisk`
that serves (`root/usbreader.rs`), and the shell has `stick [folder]`. As the sections above
say, with these differences and choices:

- **The endpoint.** Root makes it, gives `usbroot` `RECEIVE` alone and the shell `SEND` and
  `GRANT`, and keeps nothing.
- **Which stick.** `nacre_supervise::usbstick::Choice`. That a volume cannot be read is for
  `usbread` to say: at its start it looks (`Server::probe`) and signals a second bit on a
  notification of `usbroot`'s, slot 3. A drive with no medium, and a stick whose driver
  refuses it, make way too. A wrong `usbread` can so set its own stick aside; by signalling without end it can also keep
  `usbroot` awake and cut short the half second it waits to tell a pulled stick from a driver that
  ended, so that a pull is counted against the stick.
- **Places.** A stick is known by its place, a controller's port or a hub's (`2`, `6.1`): two
  on one hub are two, and one behind a hub on the keyboard's port is not the keyboard's place.
  `xhci` says which of its own ports are off; `usbroot` remembers the hubs'. The times of the
  controller's DMA faults are kept in one record for the controller (10, "DMA faults turn off one
  port at a time"), so after three in ten minutes each further one turns a port off at once, a
  stick's before any other.
- **One start at a time.** The keyboard is looked after before a stick is bound, and the
  report of a stick's driver is not taken while a keyboard starts. `xhci` lists one device
  after another, so while a named keyboard is not in the list, a stick's driver waits until
  the list has been still for a second. A keyboard put in while such a driver hangs as it
  starts still waits for it, a minute at the most.
- **The command** prints at most 500 names and then says that the list is cut. A command
  that is refused or interrupted leaves its session without `CLOSE`: the buffer is revoked
  under `usbread`, and the next `OPEN` takes the session's place.
- **Test only,** in `full-crash`: a `LIST` of `CRASH.ME` ends `usbread`, and one of
  `KILL.DSK` has `usbroot` end its `usbdisk` (slot 5).

**Measured**, in the boots of the keyboard, `x86-full-stick` and `-kill`:

| | Fewest places free |
|---|---|
| `usbroot`, the keyboard alone (the keyboard's boots; 10 in stage 3, before the two images) | 6 |
| `usbroot`, keyboard typing and a stick served, or its driver started again beside the stick's two programs | 2 |
| `usbroot`, the driver of an empty reader waiting while the keyboard is plugged again | 1 |
| Root, `full` (its console's start, with 16 images: 4.1) | 1 |

So `usbroot` holds 31 at the most. No place is left for a second stick or a third program.

**Built in stage 5: `copy`** (`user/src/bin/shell/stick.rs`), by 3.3 and its table, with
`fetch`'s `Incoming`. The stick's file is found before anything is made on the disk. How far it
is, is said every 2 s. In `full-crash` a file named `END.RD`, `END.DSK` or `END.HC` has
`usbread`, its `usbdisk` or `xhci` ended a megabyte into the copy, and bytes that begin with
`END.FS!` end the file service when they are written: in the boot, not by a seed. A file over
64 MiB is met by an entry that says so.

`shell-usb` goes in stage 3, when `full` passes its boots. The first run on the laptop comes after
stage 4 and is the owner's to start: it reads the stick, touches no drive, and holds the Wi-Fi
function off as the run of 10.6 did.

**What could go wrong.** The places are tight in both supervisors; stages 1 and 3 print
the lowest number of free ones, and a boot line holds it. The start of `usbroot`
moves code that the USB test kernels share, so their lines are run again.

**Built for stage 5, the fault test.** `x86-full-faults` boots `full-crash` once and goes
three rounds (`x86-full-usbnet-faults` the same over a USB network adapter) in which the file service, the storage driver, `net` or `vnet`, `usbkbd`,
`usbread`, `usbdisk` and `xhci` end or hang while files are fetched or copied from the stick, two
or three of them under one file, and the stick is pulled and put back. Each file is read back on the host,
and the free places of the supervisors and of `files` are the same after every round. Two
words make ends that had none, in `full-crash` alone (`files.rs`): a write that begins
`END.FS!` ends the file service, one that begins `END.DRV!` has the root task end the
storage driver. A write that meets the driver's end is not run again (`docs/restart-w2.md`);
the shell says that the file system failed and was opened again when the request committed nothing,
and that the change may or may not be on the disk when that cannot be known. Kernel memory is not compared: no call says how much is free.

**Built in stage 3.** As the row says, with these differences. The USB supervisor is a
domain named `usbroot`; its image is the one `netroot` has. The keyboard's two boots of
`shell-usb` are on `full` and `full-crash`; `x86-usb-root-ends` (the options word
`usbroot-ends`, in `full-crash` alone) ends the supervisor once the keyboard types, and
`x86-full-cards` boots with more than one card. The limit of two programs has no boot: of
the programs `full` carries, none runs on once the console is taken from it.

**Built in stage 6: long names.** Only reading; no program gained a right.

- `fat` reads them (`docs/fat.md`, names) and finds by either name. Reading a folder is
  bounded as before; a piece of a listing never cuts a long name's entries in two.
- The interface is version 2: an entry carries both names, a path is at most 1024 bytes
  of UTF-8, and a piece holds as many entries as fit 64 KiB at their longest (83).
- The shell prints a long name in ASCII, any other character as `\u{…}`, which `stick`
  and `copy` take back. It prints the short name beside it when a character had to be
  written so, when the name and its folder's path are over half a command line, when it
  looks like a name listed above (ASCII case apart), and for a long name with a space
  that a short name could be. A short name that an earlier entry has, or that holds bytes
  which cannot be typed, is not offered; the line says so. A name that begins with a space, has two in a row or
  holds `" ["` is put in quotes, so that it is not read as what is printed around it.
- **Not covered.** Case is ignored for ASCII letters only. Accented letters in composed
  and decomposed form are two names (they show differently). `\u{…}` is not a way to
  make a name: no name holds a `\`.

### 8.1 Stage 7: the shell kernels folded into `full`

The features `shell-files`, `shell-net` and `shell-net-crash` are gone, with the
aliases `cargo x86-shell-files` and `x86-shell-net`. `cargo x86-full`, with the
same `DISK=` and `NET=1`, replaces both. `shell` stays, on both architectures.
`igb` stays for the network test kernels alone. `full`'s own guard now names what
it took from `shell-files`'s: `block`, `scale`, `nvme-report`, `net` and
`net-service`.

Every user of the three features, and what covers it now:

| What used them | Now |
|---|---|
| `x86-virtio-blk-shell` (`shell-files`): files written, shown and removed, read after QEMU is killed; a partition that is not ours and a disk with no table left as they were; no card | Moved to `full`: `x86-full-shell-files`. No line on `full` had this. The fewest places of root's that it wants are 1, the fewest of any line on `full`, not 5: `full` carries more images. This line itself measures 2 |
| `x86-virtio-blk-shell-net` (`shell-net`): the network commands, hostile answers, the host's reading of the disk; a second boot with no card | Removed: `x86-full-shell-net` runs the same script and both boots |
| `x86-shell-net-restart`, `-vnet-restart`, `-net-giveup` (`shell-net-crash`) | Moved to `full-crash`: `x86-full-net-restart`, `-vnet-restart`, `-net-giveup`. `x86-full-faults` ends `net` and `vnet` too, but under copies, without these checks |
| `x86-ports-shell-net` | Moved to `full` with `qemu-port-bars-test` |
| `x86-ports-restart` | Moved to `full-crash` with `qemu-port-bars-test`. That kernel also has the USB test hooks, so the matrix's check of hooks lets this build have them |
| The machines the `x86-full-*` lines are made from | The same, on `full` from the start |
| CI: clippy of `shell-files`, `shell-net`, `shell-net-crash`, `shell-net,igb` | Removed. `full` and `full-crash` are in the same list, and `full` has `igb`'s program; `net-service,igb` still covers the feature |
| The daily run's pool test (`--only x86-virtio-blk`) | No longer runs the two shell lines with it; the matrix job runs their successors |
| `daily.yml`'s example, `.cargo/config.toml`, `README.md` | The new names |
| `scripts/run-x86_64.sh` | Unchanged: `DISK=` and `NET=1` mean the same under `x86-full` |
| `docs/design-shell-files.md`, `-shell-net.md`, `-net-supervisor.md`, `-laptop-network.md`, `-signed-boot.md` | The new names. Signed boot's list loses the two and does not gain `full` |
| Comments in `console`, `net` and `user` that name the two design documents | Unchanged: the documents stay |

No check was found that has no successor. No program's code was used by the old
kernels alone: what runs where an image is absent is still needed by `shell` and
the network test kernels.

## 9. What it does not do

- Write a stick, in any way. Reports stay in their own kernels.
- Write an NVMe drive, in the build without a window (section 11).
- exFAT, NTFS, FAT12 and FAT16; more than one volume on a stick.
- Two sticks at once, a second USB controller. (Hubs are done, and a USB network adapter is section 10.)
- Show a stick's file without copying it, copy a folder, or copy to a stick.
- Tell a good file from a bad one: what is copied is whatever the stick said.
- AArch64: it has no confined devices.

## 10. A USB network adapter

`full` carries `usbnet` (`docs/design-usb.md` 7.4, which also has what crosses between the two
supervisors and what counts as a failure). This section is the rest. **No change of the kernel interface and no
security rule made looser.**

### 10.1 Who holds what

The root task makes one endpoint for the two supervisors, gives each its half and deletes its own, so that either
end of it going is seen: `netroot`'s calls are answered "gone" once `usbroot`, the only receiver, has ended. A
`usbroot` that cannot be started after `netroot` runs leaves the link gone at once: no adapter for this boot.

| Program | Gets for this | Rights | Does not get |
|---|---|---|---|
| `root` | The link endpoint, until both are started | All, then nothing | Anything of the adapter |
| `usbroot` | The link endpoint; a bit in its argument that says there is a network | `RECEIVE` | Any capability of `netroot`'s; the `usbnet` image |
| `netroot` | The link endpoint; the `usbnet` image in place of the card driver's; `vnet`'s service endpoint as now; no function and no BAR | Link: `SEND`, without `GRANT` (a reply may carry capabilities without it) | `BIND`, `UNBIND`, `PORT_OFF`; `usbroot`'s list |
| `netroot`, while there is an adapter | From `HERE`: `xhci`'s endpoint with the session's badge; its doorbell | `SEND`, `GRANT`; `SIGNAL` | A receive on either |
| `usbnet` | Those two; the service endpoint; a report endpoint; a signal of life; its budget | As `docs/design-usb.md` 7.4 | Any device, DMA space, console, files |

`net` is unchanged: it holds its link to the service endpoint and cannot tell `usbnet` from `vnet`.

### 10.2 When a part ends

| Ends | What happens | Keyboard, stick |
|---|---|---|
| `usbnet` | `netroot` reaps it and reports it; `usbroot` unbinds and, after its back-off, offers a new session; at the limit the port is off. `net` stays, detached, and is told `REATTACH` to the next | Untouched |
| `net` | As now: restarted by `netsup`'s policy, and attaches to the same `usbnet`, which saw the memory go and waits. With no adapter at that moment, it is started when there is one. Its restarts used up: the adapter's connection is set aside (below) | Untouched |
| `xhci` | `usbroot` restarts it and names the port again. Its session and pools go with it, so `usbnet` ends or is ended. `netroot` is answered `NONE`, not counted; `net` stays; then `HERE`, `usbnet`, `REATTACH` | As today: started again |
| `usbroot` itself, or gives USB up | `netroot`'s calls are answered "gone"; it asks no more. While `xhci` lives `usbnet` keeps working until it ends by itself; `netroot` probes `xhci` once a second, and when it is gone ends `usbnet` and has `net` say the link is down (`docs/design-usb.md` 7.4). No adapter for the rest of the boot, and `net` stays, detached | As today (2.3) |
| `netroot` | `usbnet` and `net` run on and serve while the adapter is there; nothing restarts either. `usbroot` is not told: the session stays bound until the adapter leaves | Untouched |

`net` with no adapter in all these rows serves its clients as after a lost driver.

### 10.3 Images and the choice of network

- `kernel/build.rs` adds `usbnet` to `full`. The root task gives its image to `netroot` alone, and names it among
  those `start_shell` leaves out: the shell is given every image that is not named there.
- **One network, chosen before the console starts**, as between the two card drivers: `usbnet`, `vnet` or `igb`,
  and the other two images are forgotten.
- **A failed first start** of the network ends it as today. Waiting for an adapter is not one: with no card there
  is no function and no BAR to hand over, and `netroot` starts `usbnet` and then `net` when one comes.
- **`usb-net=` wins for that boot.** The owner named a port. The card is not claimed, so it stays as the firmware
  left it and switches off nothing in its group; the log says
  `root: usb-net= names a port: the network card is not used`. No adapter there: no network until one is plugged
  in. A card is never a fall-back for an adapter that fails or is pulled: the machine would move to another network
  by itself, with another address.
- The card is used, and the log says why, when `usb-net=` cannot be meant: it is not a port path or is given twice
  and differs (the existing sentences), `usb=off` is given, or there is no USB controller that would be handed out.
  The last is looked at before any claim. A claim that then fails leaves no network for this boot.
- The root task reads `usb-net=` as it reads `usb=off` (section 6), since the choice is before the claim. So a line
  on the boot volume chooses the network. Whoever can write that file already chooses which port types at the shell.

I see no better rule. "The card while its link is up" needs both drivers started and `net` moved between two MACs,
which ends every session.

**DMA faults turn off one port at a time** (decided by the owner, 2026-12-27). Nothing says whose transfer
faulted. `usbroot` keeps one record, for the controller, of when `xhci` ended with new DMA faults, whatever was
bound (`Faults`, `supervise/src/usbstick.rs`). From the third end in ten minutes on, each end turns off one
port: the stick's, else the adapter's, else the keyboard's, the first of them that had a session bound in that
instance of `xhci`. With all three bound the 3rd end takes the stick, the 4th the adapter, the 5th the
keyboard, and `xhci` is started again after each of these; its own limit (the 6th end in ten minutes) is as it
was. All three ports are off before it only with one stick, no end of `xhci` from another cause in those ten
minutes and no device that comes back; else all USB may be off first. Such an end is not also
counted as a failure of any device's driver. The IOMMU confines as before: a faulting access stays blocked.

What it costs, and what remains possible:

- A hostile adapter or keyboard costs the healthy devices before it in the order their ports first: a hostile
  adapter the stick, a hostile keyboard the stick and the adapter. A hostile stick costs nothing but itself only
  while it is the only stick and stays bound. The turn goes to the port of the stick bound last: with a second
  stick, or after a hostile one that cannot be read has made way, that may be a healthy one's. A fault made while
  no session of the hostile stick is bound is charged as if it were not there.
- A device that disconnects itself for 3 s and comes back is on again, and can take the turn again and so shield
  the devices after it in the order, up to `xhci`'s limit, when all USB goes off.
- Plugging out and in does not clear the record, so a device put in within the ten minutes goes off at the first
  further end, in the same order. A healthy stick put back while a hostile adapter is in goes off again before it.
- A device that had a session in an instance is taken for bound at its end, also if it was pulled just before. A
  turn so spent on an empty port gives a hostile device after it one more end, and one more for each such device
  before it.
- The order is by what was bound, not by who is hostile: a fault made while no session of the faulting device is
  bound is charged to the others.

**`net` given up is given up for the adapter's connection, twice; the third time for the boot.** A `usbnet` that
answers `ATTACH` wrongly ends `net` just as a fault of `net`'s own does, and `netroot` cannot tell which it saw:
`net`'s word is not evidence against the adapter, or a wrong `net` could get a healthy one's port turned off. So
nothing is turned off and nothing counted against the port. When `net`'s restarts run out (5 in 10 minutes: the 6th
failure), `netroot` ends `usbnet`, keeps the session and starts nothing on it; `net`'s clients are answered that the
network is gone. The session ends when the adapter leaves its port (or with `xhci`), and `net` starts again, with
its restarts anew, on the next: the same adapter plugged in again, or another.

The third time in a boot that they run out, the network is given up until the next boot (`LEAVE`, as with a card
whose `net` is given up). So at most 18 starts of `net` on the adapter end in counted failures that use up its
restarts. This does not bound all starts. Failures under 6 in 10 minutes never use them up. Nor does a failed
`ATTACH` of an adapter that ends its session or disconnects within a second of it and comes back: that restart is
not counted. Those are bounded only by `xhci`'s port limits (`docs/design-usb.md` 5.1) and `net`'s instance numbers
(2^19). `net` stays confined throughout, whatever the number. Both ways were there before `net` could be set aside.
A card is chosen before the console starts (10.3) and is no way back.

What is left of "until the connection ends": a reset of the device on the same connection ends the session too (and
counts against the port, as ever), and where `usbnet` is already gone when the restarts run out there is nothing to
hold, and `net` starts anew on the next session at once. Either is one of the three. With `usbroot` gone no further
connection is heard of: the log says so and nothing is tried. `netroot` also says `LEAVE`, and ends, when `net` has
no instance number left.

### 10.4 Room

| What | With the adapter |
|---|---|
| Images (17 at most then, `abi/src/lib.rs`) | **17: full.** 18 of 18 with the NVMe driver (section 11); at most 24 since ABI 4.5 |
| Domains (16) | 15 with two programs of the shell's, by count: `usbnet` takes the card driver's place |
| `xhci` sessions (3) | **3: full** (keyboard, stick, adapter) |
| Root's places (64), fewest free | **31**, measured (33 before `tls`; 1 of 32 before ABI 4.5). The link endpoint is one more only between `netroot`'s start and `usbroot`'s |
| `usbroot`'s places (64), fewest free | **33**, measured, with an empty card reader, a keyboard and the adapter and then a card in the reader; 34 with a keyboard and a stick, 38 with the adapter and a keyboard (1, 2 and 6 of 32) |
| `netroot`'s places (64), fewest free | 38, measured (6 of 32) |
| The shell's places (64), fewest free | 33, measured in the `shell` kernel (1 of 32) |
| Pages | `netroot` 3 072, `xhci` 2 560, unchanged: `usbnet` in the card driver's 1 024 |
| First stack, deepest use measured | `root` 10 120 of 16 384 bytes; `usbroot` 11 000 and `netroot` 7 288 of 65 536 (7 608, 9 464 and 5 784 with tables of 32: the arrays of what a new domain is given have an entry a place) |

A create or derive that fails ends USB, the keyboard with it, so no place may be counted on that is not there.
`usbroot` keeps `xhci`'s notification and not also a doorbell of its own, deriving one for the length of each
call, and it answers the link with the reply object its drivers' reports already have.

### 10.5 Boots

On `full` and `full-crash`, x86, with QEMU's `usb-net` (ECM in its second configuration; NCM has host tests only,
and its link cannot be taken down there). What is fetched is compared on the host; the card's capture is
checked to be empty where it is not to be used.

| Boot | Does |
|---|---|
| `x86-full-usbnet` | No card. DHCP, a fetch over the adapter; the host compares the file |
| `x86-full-usbnet-card` | `usb-net=` and a virtio-net: the card is said to be unused, not claimed, and its capture is empty. A second boot without `usb-net=`: the card is used, the adapter is listed and not bound |
| `x86-full-usbnet-pull` | Nothing plugged at boot: a network command says there is no adapter. Plugged in: it works. Pulled during a fetch: the fetch fails, `net` is not restarted; put back: rewired, a fetch works. Six pulls do not turn the port off. Put back with another MAC: the cascade, said |
| `x86-full-usbnet-kill` | `full-crash`: `xhci`, `usbnet` and `net` each ended during a fetch, and the next fetch works; `usbnet` ended until the port is off, said, and the keyboard still types |
| `x86-full-usbnet-hub` | The adapter behind a hub, named by its path, with the keyboard and a stick beside it: fetch, `stick`, typing; the hub pulled and put back |
| `x86-full-usbnet-ends` | `full-crash`: `usbroot` ended: the network goes on; then `xhci` ended (F6): the link is said down, no adapter. In another boot `netroot` ended: keyboard and stick go on. In another `xhci` ended until USB is given up, one of them during a fetch |
| `x86-full-usbnet-reader` | An empty card reader from the start, with the adapter: the network comes up. Then with keyboard and stick too, where `usbroot` has fewest places |
| `x86-full-usbnet-lost` | `usbroot` held more than 5 s in the bind: the `HERE` is not received, the session is unbound, the next offer works |
| `x86-full-usbnet-macs` | More than five changes of MAC in ten minutes: the network still works |
| `x86-full-usbnet-off` | The port turned off, then a new connection: it works. Another boot with `net` given up: keyboard and stick go on, and a replug brings the network back. The same with `full-crash`'s `usbnet-refuses`, a `usbnet` that refuses every `ATTACH`: no port is turned off |
| `x86-full-usbnet-dma` | `full-crash`: DMA faults made five times (F5) with stick, adapter and keyboard bound: after the 3rd the stick's port is off, after the 4th the adapter's, after the 5th the keyboard's, and what is left works each time |
| `x86-full-usbnet-seed` | No seeded generator: `net` ends at each start and is given up on for that; the port is not turned off |
| `x86-full-usbnet-said` | `usb-net=` not a path, given twice and differing, or with `usb=off`: the card is used and the log says why |

## 11. An NVMe drive

The owner approved on 2026-12-27: the NVMe driver in `full`, tested in QEMU
alone. Nothing here has run on a PC.

**Which disk.** The image holds both drivers, and root keeps one before the
console starts (`choose_disk_driver`): virtio-blk's where there is a virtio-blk
function, **also when an NVMe drive is beside it**, which is then not claimed
and not touched; else NVMe's where there is an NVMe function that is confined by
the IOMMU. With neither, virtio-blk's runs and finds nothing, as before. The one
NVMe function driven is the first of class 01:08:02; with several drives, root
cannot tell them apart and the others are left alone.

**`nvme=off`** in the boot options (`EFI/BOOT/NACRE.CFG`): no NVMe drive is
claimed or driven, and there are no files unless a virtio-blk disk is there. It
is read by the root task, as `usb=off` is, and by no other kernel's. So does any other word
with `nvme` in it, in any case, but `nvme=on`; a byte order mark hides no
word; and `nvme=off` compiled into the image holds whatever the file says
(`laptop-stick.py --full --nvme-off`), with Secure Boot on or off. The root task
is given the file's words with a word for a file that was not opened
(`nacre-options=secure-boot`), cut or unread (`iommu::config::root_text`; no
change of the ABI). Where the drive is used although such a word, or one nothing
reads, is there, the shell says so at its start, and it says which disk its files
are on and whether they are read-only.

**Two builds.**

| Build | The driver | On a drive |
|---|---|---|
| `full` | Has no Write command (`docs/design-nvme.md` 5.2); the kernel's range is read-only too | Reads files from a pool that is there. `write`, `copy` and `fetch` to a file are answered `the file system takes no writes` |
| `full-nvme-write` | The write build of `block`'s `nvme-write`: the serial, namespace, block size, first block and count are fixed at build time (`NACRE_NVME_*`), checked against the drive and against both partition tables | Writes inside that window alone. On another drive it serves nothing; where the tables do not have one Nacre partition exactly at the window, it withdraws the gate and serves read-only |

`full-nvme-write` does not build with `nvme-write`, `nvme-zero`, `nvme-report`,
`restart-test`, `full-crash`, `scale`, `block` or
a test that faults, nor with anything `full` does not build with.
`full-nvme-crash` is its test kernel, whose driver ends at a marked block; its
build refuses a serial that does not begin with `NACRE-QEMU-`.
On 2026-12-28 the owner approved a stick of `full-nvme-write` that writes the
laptop's Nacre partition and nothing else (`docs/design-laptop-write.md`), made
when the owner says so: `scripts/laptop-stick.py --full-write`
(`docs/laptop-write-setup.md` 8). Its shell says `files: on the NVMe drive;
files on it can be written`; with the gate withdrawn it says `read-only`, as
`full` does; the file service may also write with no command typed (retention,
every 60 s once the clock is confirmed). No stick is made of
`full-nvme-crash`.

**Formatting.** Nothing is initialised: no partition table is written, and no
partition is made. One thing is formatted, as by `block` and by `full` on
virtio-blk: a partition of the Nacre pool type whose every byte is zero, by
`files`. On an NVMe drive none is: the write build (`full-nvme-write`, and
`full-nvme-crash` with it) opens a pool that is there and formats nothing, on a
virtio disk beside the drive neither.

**When there are no files.** The shell, the network and USB work; `files` says
`there is no file system`, and the log says why:

| The drive | The log |
|---|---|
| Not the one the build names | `nvme: its serial number is not the one this build names` |
| No partition of the pool type | `store: the disk has no partition of the Nacre pool type` |
| Two or more of the pool type, and none holds a volume | `store: 2 partitions of the Nacre pool type: none of them is formatted`, and a line for each |
| No partition table, or one the gate cannot check | `nvme: WRITE GATE WITHDRAWN: ...`, `store: WRONG, the partition table was refused` |
| A pool-type partition that holds other data | `files: refusing the data partition: it holds data and no Nacre label` |
| A blank one, under `full` | `files: refusing the data partition: it takes no writes, and holds no pool` |
| A blank one, under the write build | `files: this kernel formats no disk`, `files: refusing the data partition: it holds no pool, and it is not to be formatted this way` |
| Not confined by the IOMMU | `root: there is an NVMe drive that is not confined by the IOMMU: it is not driven` |
| None | `root: no file system; the shell starts without one` |

A driver that ends before the partition table has been read (a drive it
refuses, or none) is heard at once by root, which then starts the shell: it does
not wait out the storage manager's call to it.

As with virtio-blk, `store` wants an EFI system partition that the table lets
be written, and refuses a drive with none. It hands an NVMe drive's out
read-only.

**Restart.** The supervisor is `block`'s and virtio-blk's: a driver that ends is
reaped and started again on the function root keeps, and the file service goes
on. Without `off` nothing shuts the drive down (`full`'s shell runs until the power
goes): what a command reported written was flushed, and a drive with a volatile cache
is left as for a power cut.

**`off`** in the shell (`docs/terminal.md`) finishes the files; `full-nvme-write`
then flushes the drive and sends it the shutdown notification, with the `SHUTDOWN`
request that only the root task can make, and says `safe to power off` once the drive
has said that it is done.

Plain `full` sends the drive **no shutdown notification** (`CC.SHN`), also at `off`,
which says so. The
drive is not told that power is about to go: it counts the next start as after
an unsafe shutdown and may take longer to come ready. That build has nothing of
the owner's to lose by it, as it writes no block. It may send **Flush**, which
asks the drive to make durable what is in its cache and changes no data.

**The builds' environment.** `kernel/build.rs` asks which features are on with
`cfg!` alone, and fails unless `nvme` holds exactly the build line they call
for and `usbdisk` can write a stick only under `usb-write` or `full-save`
(`docs/design-stick-write.md`)
(`scripts/test-build-env.py`). `scripts/laptop-stick.py --full REVISION` makes
a stick image of plain `full` and refuses one that could write.

**Room.** `boot::MAX_IMAGES` went from 17 to 18 (`abi/CHANGELOG.md`): 18 of 18.
Root gives the unused disk driver's image up with its choice, so its places
beside the shell are as before.

| Boot | Does |
|---|---|
| `x86-full-nvme-serve` | A pool made on the host (the writing kernel formats none): written, `copy` from a stick, `fetch`; after a reboot the files are there; the host reads them. Then `full`, which cannot write: reads them, `write` and `copy` refused, the whole drive unchanged byte for byte. Then the writing kernel with the Nacre partition made one pool block longer than its window: it withdraws its gate, the shell says `read-only`, `write` is refused, `off` says that it is safe, the drive unchanged |
| `x86-full-off` | On virtio-blk: `off` typed behind a copy, and after one given up with Ctrl-C; the files are there after a restart; a disk with no flush; no disk; a disk with no table. The copy given up fails the test if `off` makes no `SYNC`: its removal is then not on the disk |
| `x86-full-off-nvme` | `full-nvme-write`: QEMU's drive is told once and is done with it, the files are there after a restart; a partition with no pool, blank or not, which is `files: none` and stays as it was; then `full`, and `nvme=off`: the drive is not told and not changed |
| `x86-full-off-kill` | The disk's driver ends as `off` is typed (restarted, then what is left is finished, and a change may be lost), as the files finish, before the shutdown and in it: nothing is started again, and it is not said to be safe. Root cannot answer: the shell says that nobody knows |
| `x86-full-off-flush` | One flush of the disk, on virtio-blk and NVMe, is slow, fails or does not end, under the file service's checkpoint, before `off` or in it, or under the shutdown; the file service, or the driver, is ended under a checkpoint: it is not said to be safe, and answered in the time that `docs/terminal.md` states. Ctrl-C in the wait, then `off` again |
| `x86-full-nvme-kill` | `full-nvme-crash`: the driver ended in the middle of four copies; restarted, the old file whole |
| `x86-full-nvme-both` | A virtio-blk disk and an NVMe drive, under each build: the virtio disk used, the drive unchanged |
| `x86-full-nvme-foreign`, `-foreign-ro` | A Windows-like drive with no pool, under each build: unchanged |
| `x86-full-nvme-no-table` | A drive of zeros: unchanged |
| `x86-full-nvme-nonzero` | A pool-type partition with one byte that is not zero, under the writing kernel: unchanged |
| `x86-full-nvme-outside` | A blank pool-type partition one block off the window: unchanged |
| `x86-full-nvme-mute` | `full-nvme-mute-test`: the root task's first `INFO` of the driver is answered `INVALID`, which counts as no answer (a time-out is not tested), the file service's is answered: the shell says `read-only`, `write` and `copy` are refused, `off` says that it is safe, the drive unchanged. What refuses them is the range the file service presents with each write: the driver lets a session write without presenting one, inside the gate's window (the test programs of the RAM disk and of `usbdisk` do) |
| `x86-full-nvme-blank` | A blank pool-type partition under the writing kernel, which formats nothing: unchanged |
| `x86-full-nvme-blank-ro` | A blank pool-type partition under `full`: unchanged |
| `x86-full-nvme-serial` | Another serial number: unchanged |
| `x86-full-nvme-none` | No drive |
| `x86-full-nvme-off` | `nvme=off`, after a byte order mark and in capitals, with a blank partition of the pool type: never claimed, unchanged |
| `x86-full-nvme-built-in` | `nvme=off` compiled in and an options file without it: the same |
| `x86-full-nvme-typo` | `nmve=off`: the drive is used, and the shell says the word was not understood |
| `x86-full-nvme-laptop-*` | A drive laid out as the laptop's, at its size (`docs/design-laptop-write.md` stage 3) |

In the boots with no files, `files` and `write` say so, `ping` answers and
`stick` lists the stick.
