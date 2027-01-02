# Consoles and terminal access

Status: agreed with the owner, 2026-12-14. Steps 1 to 3 of section 6 built,
and a screen and PS/2 keyboard on x86-64 ("As built").

The shell's commands on files are in `docs/design-shell-files.md`, those on the
network in `docs/design-shell-net.md`.

## 1. Model

- A **console** is one terminal session with one user at the other end: input
  and output.
- It is carried by exactly one **transport**: a serial port, `virtio-console`,
  a network connection, or a screen and keyboard. A program using a console
  cannot tell which.
- There may be several consoles at once, independent of each other.
- A console is **not shared by default**: whoever holds its capability has it.
- The kernel has no console object. A console is an IPC protocol served by a
  user program; the kernel provides only device access beneath the drivers.
  The kernel's own boot and crash messages stay as they are.

## 2. Lending and taking back

A parent lends its console to a child by deriving the capability and giving
the child the derived one (`DOMAIN_GIVE`).

**The parent can always take it back** (owner, 2026-12-14). `REVOKE` removes
every capability derived from the parent's, including copies the child passed
on, and no cooperation from the child is needed. So a hung or hostile program
cannot keep a terminal. For this to hold:

- Anything the child uses to reach the console must derive from the lent
  capability, shared rings included, so that one `REVOKE` removes it all.
- A call the child has queued or in progress on the console ends with an
  error; input not yet read stays with the console, not the child.
- The parent then tells the console to reset: line mode, echo and any other
  setting the child changed return to what they were.
- A holder cannot make a lend irrevocable: it can only derive further, with no
  more rights than it has.

The same rule applies down a chain: a shell takes back what it lent, and
whoever started the shell takes back the whole console from it.

## The serial port (owner, 2026-12-14)

The serial driver and the kernel share it. The driver owns input and the
port's interrupts; the kernel prints its own messages and programs' `WRITE`
to the same port. So that neither lands in the middle of the other's line,
the driver's output goes through the kernel as well (owner, 2026-12-27, ABI
4.4).

**`CONSOLE_WRITE`** (`abi::call::CONSOLE_WRITE`). The caller shows a
capability for the serial port with the write right. Up to 16 bytes travel in
registers. Under the console lock the kernel writes what the transmit FIFO
takes at that moment, without waiting for the port, and says how many it took.
If a `WRITE` or a line of the log holds that lock, the call waits for neither:
it takes nothing, and the kernel signals the port's interrupt, as the driver
bound it, once the lock is free. No user memory is read and the world lock is
not taken. Serial only: the driver draws the screen itself.

The kernel keeps track of whether the driver's last line is ended. Before a
line of its own or a `WRITE` it sends, as needed, CAN (which ends an escape
sequence left open), the plain colours (if one was set, or concealing, and not
reset since, on this line or an earlier one) and a line's end.
If anything showed, or a colour was set on the open line, the
driver's next call writes nothing and says that the line was cut; the
driver writes the line it kept again (prompt, what was typed, or partial
output) and goes on. The kernel also signals the port's interrupt when it has
cut a line, so the driver asks at once, with a call of no bytes, and a prompt
that the log cut comes back with no key pressed. Lines of the log that follow
before the driver has asked add no signal.

The driver cuts its output into calls only between characters and escape
sequences. A line that was about to end is not written again, a line over 512
bytes is written again only in its last part. After three rewrites with
nothing new, output that waits behind the line goes without another, so that a
busy log cannot hold it back; a line with nothing behind it, as a prompt, is
written again however often it is cut. Where the port takes only part of a call (a PL011 whose FIFO is
full), a sequence can still be split; the kernel's CAN keeps its own line whole
and the rewrite restores the program's.

**What a program that holds the port can still do.** It cannot stop the
kernel's log: each call is at most 16 bytes, the lock is handed out in turn,
and nothing waits under it. A line never ended costs the kernel one extra line
end; a sequence never closed is cancelled. But a sequence that is finished
stays in force in the terminal: a program can hide the cursor, change the
scrolling region or the screen it draws on, or clear what is there, and the
kernel does not undo that (only colours and concealing, before a line of its
own). And the port's
capability is unchanged: its holder can still write the port's registers
itself, past all of this. It cannot be narrowed to receiving and interrupts:
on a PC one I/O port is both the receive and the transmit register and the
I/O bitmap does not separate reading from writing, and on Arm the registers
are one page.

A panic or a fatal fault waits for no lock: it sends CAN, the plain colours
and a line's end, then its message.

## 3. Protocol

| Operation | Does |
|---|---|
| write | output bytes |
| read | wait for input (a line, or bytes in raw mode) |
| mode | line or raw, echo on or off |
| size | rows and columns, and a notification when they change |
| interrupt | a notification when the user presses the interrupt key |

Short data goes in message words; bulk data goes through rings set up for the
holder. The interrupt notification goes to the holder that is currently
reading or, if none, to the one the console was last lent to.

Splitting one console among several programs (tabs, `tmux`) is a separate
program that holds a console and serves new ones. It is not part of this.

## 4. Needed from the kernel

- A capability for a device's registers, mapped into the driver.
- A capability for a range of I/O ports (x86 serial).
- Writing the serial port in turn with the kernel (`CONSOLE_WRITE`, above).
- A capability for an interrupt, delivered as a notification, with the kernel
  routing interrupts on both architectures.

Each needs its own design note; device access bears on isolation (a device
that can write memory needs an IOMMU before it is given to a program).

## 5. Metrics

Per console: bytes in and out, input dropped, lends and revocations.
Per interrupt capability: interrupts delivered.

## 6. Order

1. Root task (docs/domains.md), which holds the device capabilities.
2. Device register, I/O port and interrupt capabilities.
3. Serial driver with the console protocol, then a shell.
4. After IOMMU support (or, on hardware with no IOMMU, the trusted-DMA boot
   option, docs/devices.md):
   `virtio-console`, then network. Screen and keyboard when USB is built.

## As built

The `console` crate (no heap, no `unsafe`, no system calls, host-tested) holds
the protocol, the line discipline, one console's server state, 16550 and PL011
drivers over a register-access trait, and the shell core.

**Messages.** The label is `0x434f << 16 | error << 8 | operation`; a reply
sets bit 7 of the operation. Unused words, bytes and bits are zero, and a
message where one is not is refused.

| operation | request | reply |
|---|---|---|
| 1 write | length, up to 24 bytes | bytes taken |
| 2 read | most bytes wanted, 1..=24 | length \| flags << 32 (1 end of input, 2 interrupted), bytes |
| 3 mode | bit 0 raw, bit 1 echo | the mode before |
| 4 size | | rows, columns |
| 5 watch | interrupt bits, size bits; the notification's capability unless both are 0 | |
| 6 reset | | |
| 7 keys | number of bytes, up to 24; set 1 scan codes | 0 or 1: caps lock |
| 8 stream | 12288, the memory's bytes; its capability | |
| 9 drain | 0; 1 close or 2 drop the lent streams | bytes not yet taken |

Errors: 1 malformed, 2 another read is waiting, 3 cancelled by a reset.

Operation 7 is the USB keyboard's (`docs/design-usb.md` 7.4). Only the
capability with the badge `KEYS_BADGE` may send it, and that capability may
send nothing else and reads nothing. The root task makes it and gives it, with
`SEND` alone, to `usbkbd`; programs started by the shell hold a capability
badged otherwise and cannot badge it again. A byte 0 releases every held key.

**Choices made here.**

- Line mode: `\r`, `\n` and `\r\n` end a line; Backspace and Delete erase a
  character, Ctrl-U the line; Ctrl-C discards the line and interrupts; Ctrl-D
  ends the input, or ends a line without `\n`. Escape sequences are ignored.
  Output `\n` becomes `\r\n`.
- Raw mode passes every byte, Ctrl-C among them: there is no interrupt.
- A line is at most 256 bytes and unread input 1024. What does not fit is
  dropped and counted.
- The interrupt ends a waiting read (flag 2); with none waiting it signals the
  last watch registered. After taking a console back, a parent registers
  its watch again. With no read waiting and no watch that takes it, the
  console keeps it (one, however many were pressed) and the next read is
  answered with it at once, before input entered earlier: a program that
  prints a prompt and then reads is not yet reading when a quick key arrives,
  and the key must not be lost. Raw mode and a reset forget it.
- Reset may be sent by any holder: it only restores defaults. It drops the
  watch and cancels a waiting read, and keeps unread input.
- A read and its input are short data. Output may also come through a ring in
  memory the program shares (operations 8 and 9,
  docs/design-console-stream.md), for programs that ask; `write` stays.

### The programs

A kernel built with the `shell` feature (`cargo arm-shell`, `cargo x86-shell`)
embeds, instead of the tests' programs, `console`, `shell` and what the shell
can run; the root task starts the first two when it finds a `shell` image. The
default kernel is as before, so the tests and the matrix's end-of-run detection
are unaffected. A kernel with the shell never says "all programs done": the
console and the shell do not end.

- **`console`** (`user/src/bin/console.rs`) is the driver and the server in one
  program of two threads: one receives on the endpoint, one waits for the
  port's interrupt, and they share the state behind a lock that sleeps on a
  notification (`user::sync::Mutex`). No kernel call was added. It takes only
  calls: a message that was sent is dropped, or it could leave a read that
  nobody waits for and swallow input. It never calls a UART's `init`: the line
  settings stay the kernel's and the firmware's.
- **`shell`** runs a program with the console lent to it as the foreground: it
  derives a capability (badge 1) from its own, gives that to the child, and
  waits for the child to end or for the attention key, looking every 20 ms
  since there is no wait for both. Then `REVOKE`, `Reset`, `Watch` again. A
  program still running after the key stays, without a console, until `end`.
- **`demo`** reads a line and echoes it; **`hog`** ignores Ctrl-C
  and keeps reading, to show that it loses the console all the same.

**The attention key (owner, 2026-12-14).** Ctrl-C belongs to programs: it
interrupts the reader or signals the console's watch, and in raw mode it is an
ordinary byte. Taking the terminal back has its own key, **Ctrl-]**. The
server consumes it, so no program reads it, and signals only the watch of the
holder whose capability has no badge (the lender: what the shell was started
with), which it keeps apart from the console's one watch and across a `Reset`.
A lent capability is badged, which its holder cannot remove, so it can neither
register that watch nor replace it. One level of lending has this: a program
that lends on what it was lent gets no such watch of its own. A program that
neither reads nor watches is not ended by Ctrl-C; its next read, if it makes
one, is. The shell resets the console before it lends it, so a key pressed
before a program had the console is not that program's.

**Counters.** `stats` shows the shell's counts (programs started, ended and
refused, take-backs) and, by a request outside the protocol that only the
lender may make, the console's (bytes in and out, input dropped, resets, and
the interrupt keys that ended a read, signalled a watch and were kept for the
next read).

**Room.** Each program gets 512 pages split from the shell's 4096. `end` destroys
that budget (`docs/teardown.md`), so a program that will not exit is gone and
every page it took is back; a program that ends by itself has its budget
destroyed when the shell notices. Before teardown, 3000
runs one after another worked. Seven programs can run at once; the next `run` says `no room to
start it`.

**Seen in use.** The kernel's messages and programs' `println` go to the same
port from other cores, so they can appear in the middle of the shell's line, as
agreed.

**Not built.** Bulk rings, the size change, more than one console. `size`
answers the screen's size, or 0 by 0 where there is only a serial port.

### Commands on files and on a USB stick

What `help` shows where there are files and USB (`console/src/shell.rs`):

| Command | Does |
|---|---|
| `files [folder]` | The files of a folder |
| `show <file>` | What is in a file |
| `write <file> <text>` | Makes a file of one line, or replaces it |
| `remove <file>` | Removes a file, or an empty folder |
| `folder <path>` | Makes a folder |
| `rename <old> <new>` | Renames or moves a file or a folder; replaces nothing |
| `copy <file> <file>` | Copies a file, within a volume or from a USB stick (`docs/design-one-kernel.md` 3.3 and 3.5) |
| `copy <file> <folder>/` | The same, into a folder, keeping its name |
| `copy <file> <file> NAME:` | Up to 16 files to a stick, only in the kernel `full-save` (below) |
| `volumes` | What volumes there are, and their names (`docs/design-volumes.md`) |
| `parts` | The partitions the pool is made of, and those of its drive that may join it (`docs/design-strands.md`) |
| `join NAME <number>` | Makes that partition a part of the pool called NAME. What is in the partition is lost; you type its size and `JOIN` |
| `separate NAME <number>` | Takes that partition out of the pool. What it holds moves to the others; `parts` says how far it is |
| `separate NAME stop` | Lets it stay after all |

`join` works while programs run, and changes none of their files. Afterwards the pool needs all its partitions. If the
answer is that nobody knows whether the partition joined (the driver or the file service ended in the middle), `parts` says
what the pool is made of. After the next start a partition that is not in it can be tried again, if `parts` then lists it
among those that may join. One that was cut in the last moment before it joined is not listed, and stays as it is for now.

`separate` needs room in the other partitions for all that the one holds, old versions included, and says what is missing.
It goes on by itself, also after `off`, a power cut or an end of the file service, and makes room for programs: while they
use files it moves a small piece twenty times a second. Programs have less room until it is done, and `separate` says how
much before you type `yes`; if they fill it, old versions go sooner. Where blocks of the leaving partition do not read,
everything else is moved and the partition waits. `separate NAME <number> give-up` then lists the files and old versions
that have them, and after `GIVE UP` the partition leaves without them: those files stay and give an error there. If other
blocks do not read by then than those it listed for, nothing is given up. What is left in the partition is not wiped.

`volumes` prints the pool, then the stick if there is one. Each name is the volume's label, cleaned, and four digits made
from its identity: `NACRE-4F2A`. A volume with no label takes its GPT partition's name, or `VOLUME`.

A path whose first part holds a `:` begins with a volume's name: `files NACRE-4F2A:`, `show NACRE-4F2A:docs/note.txt`.
The name is taken in either case, only whole, and never for a file: one that no volume has is an error. A file of the
pool with such a name is reached with `/` in front, `/a:b`. A path with no name is on the pool. A stick is only read:
`files`, `show`, `copy` and `run` from it. `rename` is within one volume; `copy` is within one or across, never onto
itself, and replaces what was there, whole or not at all. Every message names the volume. `stick` is gone and says what
to type (`docs/design-volumes.md` 6 and 7).

The kernel `full-save` can also copy files of the pool to a stick that has the file `NACRE.RPT`: new files only, in
its top folder, at most 4 MiB each (`docs/design-stick-write.md`). `copy build.log NACRE-4F2A:BUILD.LOG` copies one, and
`copy build.log notes.txt NACRE-4F2A:` several, each under its own name. All are looked at first: if one is missing or
too large, if a name is taken, if two would have the same name on the stick, or if there is no room for all, nothing is
written. Then each is written, read back and said to be copied by itself; the stick stays in until the last one is. At the first that fails the copy ends, and
the shell says which files are on the stick and which are not. One copy may take 5 minutes in all; a file that would
be begun too late for that is not copied, and that is said. If the stick is made to attack Nacre and takes over the
program that writes to it, that program can read every file of the command, not only one, and can say "copied" of
them when it is not so. So copy together only what may all be on that stick.

`run NACRE-4F2A:tool` starts a program from a file of any volume that can be read, and says where it came from. The
program gets what any other gets, and nothing of the volume. `default NACRE-4F2A` puts paths with no name on that
volume until the next start, which the prompt shows; while it is another than the pool, what changes files needs a
name. It is tied to this attachment: once the stick has been out, nothing falls back, until `default` is typed again.

`run /bin/x.cwasm ARGS` starts a compiled WebAssembly component the way it starts any program, told by the file's content and not
its name: the shell starts `/bin/wasm-run` (a fixed place in the pool, hashed at each start) and hands it the component as a file.
The component has the options and exactly the rights of that run, no more than a native program, and is never called sandboxed.
It is given 8 MiB, the least that runs one, when `--mem` is not typed (and a policy file says no `memory`); `--mem` with less is refused, with a larger component it needs more; on a machine with a 64 MiB shell those 8 MiB are counted as `--mem` is, under `--policy` too when the policy names no memory (the question shows "8 MiB, as the policy names none"); what a policy names counts the same once the person has confirmed the file (a yes to the screen that shows it, or `policy allow`), at most 16 MiB. Its name is the one in `list`, `end` and the "exited with code" line, and the exit code
2147483137 is the runner's refusal (`docs/design-wasm-programs.md`, part 3). A `--policy` may not let it write over `/bin`.

`alias photos NACRE-4F2A` gives a volume a name of the owner's, used wherever the made one is; `alias` lists them and
`unalias photos` or `unalias all` drops them. They are kept in `.nacre/aliases` of the pool, which no other command
writes; where the pool cannot be written they last until the next start. A file that is damaged gives none, and
`unalias all` puts it aside. **An alias is no proof**: a stick made with another's identity gets its alias. The shell
says so where the label differs, and where a stick was taken out and put in again (`docs/design-volumes.md` 5).

`library add FILE` keeps a copy of a shared library, and `library allow NAME /PROGRAM` lets a program use it, so that
it starts with no `--lib`; `library` lists who may use what. Both are known by their content. The list and the copies
are in `.nacre`, which no other command writes (`docs/design-shared-libraries.md` 12.3).

`run --policy FILE /PROGRAM` takes what the program gets from a policy file, in the format of watoots, and from no other
option (`docs/design-policy-file.md`). The shell shows what it is about to hand over, with every path as it was
resolved, and asks. Only `y` and Enter start it. What was typed before the question is thrown away: it is no answer,
and no command. `inspect --policy FILE /PROGRAM` shows the same and starts nothing. `--var name=value` gives a value to
`${name}` in the file; `${plugin_dir}` is the folder the program is in.

```toml
[permissions]
fs.read  = ["/src", "${plugin_dir}/data"]
fs.write = ["/out"]

[limits]
memory = "8MiB"            # 64 KiB to 16 MiB; without it, 2 MiB. More: `run --mem`
                           # on a shell with 64 MiB most of the memory is kept for programs "asked for" (--mem). This line counts
                           # as asked for once you have confirmed the file (a yes to the screen that shows the amount, or a program
                           # allowed with `policy allow`); a file that is only found, or changed since, is refused before it starts.

[determinism]
enabled = false            # must be there

[signature]
required = false           # must be there

[nacre]                    # for Nacre alone; watoots refuses it
space = "128MiB"
libs  = ["/lib/libz.so.1"]
```

`net = "deny"` and `net = "linked"` are taken, and both give no network. Any other key stops the start, with its line.
A path begins with `/` or with a volume's name, and has no `*`, `\` or `"`. A policy that lets the program change the
policy file, the program or one of its libraries is refused, and so is a `--var` that the policy does not use. On a stick
a path may be a file's short name, and is shown as such. A list longer than the screen comes a screenful at a time.

A name with blanks goes in double quotes (`docs/design-shell-files.md`).

A stick that is read has one FAT32 volume that is not an EFI system partition. The stick the computer
was started from is read like any other where it is an ordinary stick onto which the `EFI` folder was copied; one written
from a build's `.img` holds an EFI system partition and is not read. One stick is served at a time: of several, the one
listed first, and one that cannot be read makes way (`docs/design-one-kernel.md` 3.6).

### Before the power goes (`off`)

`off` finishes the files for good and says whether the power may go. Nacre does
not switch the machine off. The shell stays, for what needs no files.

1. The shell takes no command on files from here on, whatever comes of the rest:
   `files`, `show`, `write`, `remove`, `folder`, `rename`, `copy` and `fetch` say `files are off until
   the next start`. A command that runs has the terminal, so an `off` typed behind
   a `copy` waits until all of it is there; Ctrl-C gives the copy up instead (the
   old file is whole), and then `off` can be typed.
2. It signals the root task's supervisor of the storage, and waits. That is all it
   can do: it holds a capability that sets one bit, and one to wait on for the
   answer (`user/src/link.rs`, `OFF_ASK` and `OFF_ANSWER`), and nothing of the driver.
3. The supervisor first starts again what had ended before, as ever. Then it has
   the file service make durable all it still holds (`SYNC`, on a session of its
   own), and ends it.
4. It sends the driver `SHUTDOWN`, on the badge that only it can make, and ends the
   driver. Nothing is started again after that, also if one of the two ended in the
   middle of it: `off` then says what was not confirmed.

| The disk | What is done | The shell says |
|---|---|---|
| virtio-blk | a flush: it knows no shutdown | `the disk is flushed` |
| virtio-blk that offers no flush and reports no cache | nothing | `the disk has no flush, and reports no cache that needs one` |
| NVMe, a build that writes, also where the pool is `read-only` in this boot | Flush, then the shutdown notification, until the drive says it is done | `the drive is flushed and shut down` |
| NVMe, plain `full` | nothing: it cannot write | `nothing was written to the drive; it is not told` |
| none, one with no files, `nvme=off` | nothing | `there are no files to finish` |

**`safe to power off`** is said only when, since the start, no change that the file
service had accepted was dropped, no write and no flush of the disk failed, and the last
flush and the shutdown succeeded. When in doubt it is not said:

| What happened | The shell says |
|---|---|
| The pool failed and was opened again, the file service or the disk's driver was started again, or the first start (before the shell's) was not finished | `a change may be LOST: the files or the disk failed or restarted since the start` |
| The file service did not answer in time, or ended | `the file system did NOT confirm that it finished` |
| A write or a flush of the disk failed at any time, its driver was started again, or the shutdown failed | `the disk did NOT confirm that it is ready` |
| The root task cannot give its answer (it then takes back the capability that the shell waits on) | `nobody can say whether it is safe to power off` |

This holds until the next start, also if all went well since. The shell then says what
is still true: what a command said it wrote, copied, fetched or removed was flushed to
the disk by then, as each says so only after a flush that succeeded. Only what came
after a write or a flush that failed is in doubt, as a later flush does not say that the
earlier writes landed.

How it is known: root's `SYNC` names the one generation at which nothing was dropped,
that of the file service's first instance with its pool never opened again
(`nacre_files::attach::first_generation`); any other is `LOST`, and what the pool holds
is then made durable if it can be in the time there is. A `SYNC` that names none would be answered for the
pool as it is now. A driver remembers that its disk was given a write
or a flush and did not report it as done, whatever the status, and answers the shutdown
as failed from then on (`in_doubt` of `nacre_blk::requests::Requests` and of
`nacre_nvme::controller::Controller`). A request that never reached the disk, and a
client that went away, count for nothing. A pool that takes no writes
counts as finished only at that same generation, or under a build that cannot write
the drive at all.

**A limit.** A disk that reports a flush as done and has not made it durable is
believed. Where such a disk lost the newest root of the pool between the two starts of
the file service in one boot, the second opens an older one and nothing says so.

Where there are no files and a virtio disk, or a drive that this build could write and
that did not take the shutdown, that is said too, and not that it is safe.

Ctrl-C ends the wait and not the work; `off` then waits again. Typed again after
the answer, it says the answer again.

**How long it takes.** With no restart under way it ends after 260 seconds at the
most, whatever the disk does: 140 for the file service to finish and 10 for its end, 45
for the driver to let go of the service's session, 45 for the shutdown (30 for a flush, 10 for the drive to say that
it is shut down, 3 to turn it off) and 20 for the driver's end. A restart that is
under way is waited for first, for as long as restarts take (`docs/storage-waits.md`).

What the answers come to is `nacre_supervise::off`, tested on the
host.

### The kernel's log (`log`)

The kernel's lines scroll away, on a PC's screen out of a strip of five. So a
kernel with the shell (`shell`, `full` and what is built on them; besides
them only `nvme-save`, which has no shell and keeps the lines of its report
alone, `docs/design-usb.md` 10.8) keeps its own lines, and the shell's `log` shows them, a screenful at a time,
oldest first: Enter for the next, `q` and Enter (or Ctrl-C) to stop. It shows
what had been logged when it was typed.

**What is kept.** What the kernel itself prints: its boot lines, `iommu:`,
`options:`, the `[kernel]` lines, a fault's report. **Not** what programs print
with `WRITE` (`root:`, `files:`, a driver's lines), nor the shell's text, nor
anything typed.

**The ring** (`klog/`): 16,384 bytes of log, each in a slot of two bytes, after
a page for the header: **9 pages, 36 KiB**, of the kernel image's zeroed
memory, and nothing else is in those pages. Writing takes one atomic addition
to reserve places and one store a byte: no lock, no wait, so it is as safe in
early boot, an interrupt, on several cores and in a panic as the port's own
writes, and it changes nothing of what is printed. Each slot holds its byte
and which time round the ring it is of, in one store: a reader that finds
another time round knows the byte is not there, still being written or written
over (`klog/src/lib.rs`; host tests and a loom model). The pager says `[older
lines were lost]` where the ring has passed it (the first line that is left is
passed over, since whether it lost its start cannot be told), shows a byte that is missing as
`?`, and anything but printable ASCII as `\xNN`.

**Who has it.** The kernel lists one more entry, `log`, in the boot information
(`abi::boot`; no change of the ABI: an entry is a name, a length and a slot),
a memory object with the read right only, over the ring's own pages, which
the kernel goes on writing. It cannot be mapped to write or execute, and the
kernel keeps a reference for ever, so the pages are never given to anyone
else. `root` has it until the shell is started, gives it to the shell and
gives its own up; nobody else is given it. Root and the shell can so read
kernel lines, addresses among them (accepted by the owner).

### Screen and keyboard (x86-64, owner, 2026-12-14)

For a PC with no serial port. The `console` program drives the screen and the
built-in PS/2 keyboard as well as COM1.

**One console, two transports.** This differs from section 1, which gives each
console exactly one transport and allows several consoles. There is one console
here: what is typed on either the keyboard or the serial line goes into the same
line discipline, and output goes to both. So two people at once would mix their
input, and the attention key works from either. Separate consoles remain the
design; this is the simple form until there is a reason for two.

**The screen is split.** The kernel keeps a strip of five lines at the bottom,
in bright cyan under a grey rule, for its messages and programs' `WRITE` (`println`), which
scrolls; the console program has the rest. Until the console is given the
screen, the kernel has all of it, as before; the handover is the moment the
device capability is made, and the strip then starts with the last lines
written. Earlier boot messages are gone once the console clears its part (the
serial port keeps them). A kernel panic or fatal fault stops the other cores
and takes the whole screen: white on red, starting at the top with the last
lines written and the report below them.

**How the kernel draws** (`kernel/src/arch/x86_64/screen.rs`, `font::text`,
host-tested against the drawing it replaced). The kernel's view of the screen
is write-combining, as the program's is, for the screen's whole pages and
nothing else; each core sets its page attribute table before it can draw
through such a mapping, and every message ends with a fence, so that nothing
of it waits in the processor. It writes a scan line of a run of cells at a
time and never reads. The strip is drawn once for each program's `WRITE` and
each line of the kernel's log, whatever number of lines that had (the kernel's
few other lines piece by piece), only the cells that differ from what is on it;
a crash draws every kept line again, so none is lost. All of it is done
under the kernel's console lock with interrupts off. A screen the firmware
describes with lines shorter than its width, with an end past the last
address, or in free RAM is not used at all. How long a picture of the
strip took is in the kernel's log: each new longest, and the last one now and
then.

**The capability.** The kernel reports in the boot information the address of
the console's part, its width and height in pixels and the pixels per line. The
root task asks for exactly those pages; the allowlist gives nothing else. The
strip begins on a later page, so it cannot be mapped with them. It also
reports the pixel layout: red first or blue first, as the firmware says, or
masks of another kind, for which everything is black and white. The mapping is
write-combining and the program never reads it: it keeps the text as a grid of
cells and draws only what changed (below). If the kernel cannot use the screen
that way (no 32-bit framebuffer, an address not on a page boundary, too small)
there is only the serial port.

**The terminal** (`console::terminal`, host-tested): ASCII; wrap, scroll,
backspace (also back over a wrap), tab, and `ESC [` cursor moves, position and
erase, and colours (below). The cursor is a cell with its two colours swapped.

**Drawing** (`console::render`, `console::pace`, host-tested). Output marks
the lines it changes; a picture compares only those and draws, in each, the
stretch from the first cell that differs to the last. A stretch is put together
a scan line at a time in ordinary memory and written 64 bits at a time in
ascending order, which a write-combining framebuffer takes fastest. A picture
is **not** drawn for every message: it is drawn once the output has paused for
2 ms, and while it does not pause, 16 ms after the first change not yet drawn;
from the end of one picture to the start of the next there are at least 16 ms,
in which the program that prints is served. So lines that scroll past between
two pictures are never drawn. A typed key and a move of the view are drawn at
once. The lock the two threads share is let go after each millisecond of
drawing, and the thread that serves stands aside while the interrupt thread
wants it. The serial port is not affected by any of this: it gets each
message's bytes as before, so the screen may be up to some 16 ms (and a
picture's own time) behind it. `stats` in the shell says how many pictures of
half the screen's lines or more there have been, and how long the last and the
longest took.

**The screen's copy rate** (`docs/design-ui.md` stage 0). At its start the
console times the blanking of its part of the screen and, right after, one more
write of the whole part with the pixels read from memory. `stats` gives the part's
width, height, pixels per line and bytes, both times in microseconds, and the
copy's rate. The source of the copy is one row held in memory, as the console has
no room for a picture of the screen's size: the figure is how fast the screen
takes pixels, not how fast a large picture is read. The two add one screen's
write to the start. It is **one measurement** per start, taken while other
programs are starting: if it looks odd, start twice and compare.

**With a desktop** (`full-desk`, `docs/design-ui.md` stage 1). The top two
lines of text of the console's part are the console's own: the face shown
(`text` or `space`) and who gets the keys, `keys: Nacre` or `keys: program
"name"`; the text is below, two lines fewer. **Ctrl-\\** always ends at the
text, and no program reads it there; for the terminal it does what Ctrl-] does.
**Ctrl-]** typed on the screen's keyboard while the shell waits at its prompt
goes to the screen program's picture; otherwise it is as everywhere. In the
picture no key typed on the screen's keyboard but Ctrl-\\ does anything. The
serial port shows the text throughout. The shell of that kernel gives up on a
call to the file service after 150 s, asks it nothing more in that command, and
says of a change that it may or may not be on the disk; until the service
answers again a command on files says within 5 s that it does not.

**Scrollback** (screen only; a serial terminal has its own, and the kernel's
strip has none). A line that scrolls off the top of the console's part is kept
with its colours. **Shift+PageUp** and **Shift+PageDown** on the PS/2 keyboard
move the view a page (a line less than the screen); they are the console's own
and no program reads them, in any mode. Any other key that gives input, typed
at the keyboard or the serial line, first returns to the bottom. Output does
not move a view that is back: it stays on its lines until they fall out of the
history. The history is 240,000 cells of two bytes, **480 KiB** of the
program's 1 MiB: 1000 lines at 240 columns, 1500 at 160 (1280 pixels wide),
2000 at 120, the oldest going first. Erasing (`ESC [ J`, also with 2 and 3)
adds nothing to it and does not empty it. Backspace does not reach back into
it.

**The font** is the `font` crate, which the kernel uses too: Spleen 8x16 2.3.0
by Frederic Cambus, ASCII space to `~`, BSD-2-Clause (`font/LICENSE-spleen`),
converted from `spleen-8x16.bdf` of <https://github.com/fcambus/spleen>, tag
2.3.0. A dot is one pixel below 1920 pixels wide, two from 1920 and three or
four from 2880 and 3840, so there are at least 80 columns from 640 pixels up
(1280 wide: 160; 1920 wide: 120).

**Colours.** `ESC [ … m`: 0 reset; 1 bold, drawn as the bright colour, 22 off;
7 inverse, 27 off; 30 to 37 and 90 to 97 foreground, 39 default (grey); 40 to
47 and 100 to 107 background, 49 default (black). The colours are the 16 VGA
ones (`font::PALETTE`). 38 and 48 are skipped with their operands; other
numbers, and sequences with private or intermediate bytes, are ignored.
Erasing and scrolling fill with the background in force. The serial port gets
the same bytes, so its terminal shows its own version of the colours.

The shell's prompt is bright green and its errors and crash reports bright red.
Each line's text stays in one piece between the codes. After taking the console
back the shell sends `ESC [ 0 m`, so a program's colours do not outlive it. A
program's `println` is the kernel's to draw, and the kernel does not read escape
sequences: they show as `?` and text in the strip.

**The keyboard** (`console::keyboard`, host-tested and fuzzed): the i8042 at
ports 0x60 and 0x64 and IRQ 1. The program turns on translation to scan code
set 1 and the keyboard's interrupt and leaves the mouse port off. US layout,
Shift, Caps Lock (no lamp), Ctrl with letters and `[ \ ] ^ _`, so Ctrl-C and
Ctrl-] work; arrows send the usual escape sequences, which line mode ignores.
Shift with Page Up or Page Down (the keys of their own, sent with `E0`; the
keypad's 9 and 3 stay digits) scrolls back (above). Alt and the function keys
do nothing. A missing controller, or one that does not answer, is reported and
waited for no longer than a bounded number of reads. A
keyboard plugged in later is not looked for.

**No serial port.** A PC without COM1 reads all ones there. The kernel and the
driver each find that out with the scratch register and leave the port alone.
