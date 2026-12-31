# Printing through the kernel needs a capability (ABI 6.0)

Approved by the owner 2026-12-31: "Printing through the kernel needs a permission. That becomes kernel
version 6.0, and all programs are adapted to it." Reason: `WRITE` (call 0) is the one call that needs
nothing. Any program holds a core with interrupts masked while it prints (22 ms at 115200 baud for 256
bytes; unbounded on AArch64 until part 1), delays others at the console lock, and can print lines that
look like the kernel's or the root task's (`root: ...`). Status: design, before any code.

## 1. The object

**No new kind: a new `Service`**, beside `Entropy` and `WallClock` (`core/src/scheduler/services.rs`,
`object::Service`). It is one variant, looked up by the existing `service()` check (kind, which service,
rights). The kernel makes it at boot and gives it to the root task in a new boot slot `PRINT_SLOT`
(`abi::boot`, after `SEED_SLOT`; `IMAGE_SLOTS` moves up by one). Right needed: `WRITE`. The root derives
it with fewer rights and a **badge** (`Capability::badge`, fixed by the derivation, unchangeable
after) and hands it on by name, as it does the entropy and clock capabilities.

Rejected: the log's memory object (a program that holds it can write the ring the shell reads, but the
ring is only in `shell` kernels, and writing a ring does not reach the serial port or the screen);
`CONSOLE_WRITE`'s port capability (one holder, the console program, and it names a device, not a right
to print).

## 2. The call

Number 0 is **retired**: it joins `RETIRED` (answers `INVALID`, as an unknown number). Numbers are never
reused, so a program built for 5.x never has its address read as a slot. New number 68:
`PRINT (service, address, length)`. At most 256 bytes, as `write` took. Same copy as today (`write`, under the
caller's memory lock), then:

- **Bound**: copy at most 256 bytes under the world lock; the console lock is taken alone. The hold is
  what master's `write` has: up to about 22 ms at 115200 baud with the port draining and interrupts masked,
  not better and not worse (with a badge the tag and the end of another program's open line go out under the same lock: up to about 270 bytes, 23 to 24 ms). We first meant 32 bytes a call (3.5 ms), and took it back: with several cores,
  a line that needs several calls is torn by another program's between them, and nothing in the console can
  mend that. The short hold comes with the log ring (`log-ring`), which keeps a line whole in the kernel and
  lets the console take it later. **The ABI keeps the door open**: a call "takes at most `print::MAX` (256)
  bytes and may take fewer: the answer says how many it took, call again with the rest", so the ring can change
  the size without a new ABI. `rt::write` sends, looks at the count and goes on; a count of 0 for text that is
  not empty is an error. A stuck port is bounded by the per-byte cap on both architectures (part 1 gives
  AArch64 the PC's). The per-core admission count (`console_write()`) stays.
- **Told from the kernel's lines**: if the capability's badge is not 0, each line the call starts is
  preceded by `[` the badge as up to 8 printable ASCII characters `] ` (`abi::pack_name`-style). A
  badge of 0 prints as today (for the test kernel, below). The call keeps the console's line state
  (`serial_break`) so a kernel line is never cut by a program's piece, and writes the tag at the start
  of each line even when pieces come from several programs. Bytes below 0x20 other than `\n` and `\t`,
  and 0x7f, are written as `?`: a program cannot send an escape sequence or `\r` to overwrite a tag or
  clear the screen. What a program prints is still not kept in the log ring (`klog`).
- Not changed: `CONSOLE_WRITE` (66), the console program, the kernel's own `log`.

## 3. Who holds it, and what a program does

- **Root task**: holds `PRINT_SLOT` itself (its `root: ...` lines have no badge: the one untagged
  program line there is). It derives a capability for each child it starts, badge = the child's name.
- **`full`**: a program started by the shell prints through the console program it is already given
  (`user::start` `out`, as `nacre_start::write_with` hands it): that is how its output reaches the
  screen and the serial port as the console program's. It gets no print capability. Drivers and
  services (net, files, block, usb ...) get a badged one from the root's spawn helper, for their `println!`
  of faults and restarts; it is one derive in the table of programs and grants.
- **`println!` in `rt`**: uses the last slot, 63 (`abi::PRINT_SLOT`) when it holds a print capability;
  otherwise the program's `out` if `user` set one up; otherwise the line is dropped. It never calls 0.
- **`check_version`**: a mismatch message cannot be printed by a program that has no capability (a 5.x
  program has none: its call 0 answers `INVALID`). It exits as now, silently from the program's side.
  See section 6 for the one line the kernel can say instead.
- **Panic** (`rt`'s handler): with a capability it prints, as now. Without one it does not
  lose the message to nothing: it ends the domain by a fault on purpose (`ud2` / `brk`), and the kernel's
  own fault line names domain and instruction address and goes to the log and the shell, and the
  starter sees the domain's `how` as a fault, not a clean exit. The text of the message is lost in that
  case; the fact and where reach somebody. Programs that print through `out` also print the panic
  text there first.
- **C library** (`posix/libc`): `write` to fds 1 and 2 goes through `out()` (the console handle the
  shell passes), unchanged; `libc`'s own `user::println!` lines follow the rule above.

## 4. Test programs and the boot matrix

The default test kernel's root derives a **badge 0** print capability into slot 63 of every program it
starts (one place: its spawn helper). Output stays byte for byte what it is: the matrix
(`scripts/test-matrix.py`) anchors many lines with `^` (`^root: `, `^net: `), which a tag would break.
Only `full` and the shell kernels tag.

## 5. The ABI

- `VERSION` 6.0. `abi/CHANGELOG.md` gets the entry; `call::WRITE` stays as a retired number (item in
  `RETIRED`); `call::PRINT = 68`, `abi::boot::PRINT_SLOT`, `Service::Print`, the feature bit `PRINT`
  is **not** added (a major version says it).
- A program built for 5.x: `rt::check_version` (it compares major, then minor) refuses at start; its
  message cannot print (section 3).
- **Program files on a volume**: a file built for 5.x is refused by itself at its start by that same
  check, silently as above. Nothing is stored in the file today that says which ABI built it (review
  item 8, an owner decision, not part of this change). The kernel line in section 6 makes that visible.
- C header (`posix/c`): `write` needs no change; the library's start code is rebuilt. `loader`, `scripts`
  (`run-*.sh`, `make-image.py`): build only; `test-matrix.py` changes: it reads a tag off a line of a program's shape (`untag`), counts root's free slots with the print capability held (41, not 43), and has the `startcheck print` and old-program steps.
- Waiting for a major version and tiny: nothing I would add. `boot::IMAGE_SLOTS` moves anyway.

## 6. A question for the owner (not built unless said)

Once per domain, when a program calls retired number 0, the kernel prints one line of its own:
`kernel: domain N called retired call 0 (WRITE): built for ABI 5.x?`. That is what makes a stale program
file and a forgotten adaptation plain to read. Cost: one bit per domain and about 8 lines. Without it
a 5.x program ends with nothing said.

## 7. Steps, each builds and passes

1. Kernel: `Service::Print`, `PRINT_SLOT`, call 68 with the tag, the sanitising and the 256-byte bound; call 0
   stays working (both calls, 5.2). Host tests: right, badge tag, sanitising, bound, line state.
2. `rt`: `PRINT`, `println!`, panic and `check_version` use the capability; root derives it for every
   program (badge 0 under test kernels). All boots unchanged.
3. `full`: badges for drivers and services; shell-started programs through `out`; C library.
4. The flip: call 0 retired, 6.0, the changelog, the documents (`docs/ipc.md`, `ARCHITECTURE.md`
   section 2, goal 2's table), the one-line kernel notice if approved.

Kernel lines: the old `write` (about 30) and its dispatch arm go; `print` (about 40, with the tag and
sanitising) and the variant and slot come. Expect a net rise of 15 to 25 lines; counted at the end with
`scripts/unsafe-lines.py` and `wc`. No new `unsafe`. The hold bound falls and AArch64 is bounded.

## 8. As built

- **Who holds what.** The kernel makes the print service and gives it to the first root task in
  `boot::PRINT_SLOT` (5). That task derives one into `abi::PRINT_SLOT` (63, the last: the images end below 31 and the network supervisor's link is 30) and gives a copy to each program it starts, by name: `user::spawn` gives nothing by itself, the caller
  lists it (`printing(badge)` in `root.rs`; `scale` does so for its parts). In the test kernels the root names it
  for every program, with no badge. A copy of the root task (a supervisor) hands it on the same way and keeps
  the badge it has. **A program the shell starts, from an image or from a file, gets none**: it prints through
  `out`, the console it was lent (`link::shell::LENT_CONSOLE`). `user::program!` sets that up before the
  version check: `rt::write`, so `println!` and the panic text, go to the console when there is no capability,
  and are dropped when there is neither. A program that does not use `user::program!` (`tls`) and holds neither
  loses its text and faults on a panic. Boot test: `startcheck print` (a program started with `run`) says its
  `PRINT` got `NoCapability` and its call 0 got `Invalid`.
- **Tags.** In the kernels with the shell, drivers and services get a badge, their name: the kernel writes
  `[name] ` at the start of the line, at most 256 bytes and one line a call, every byte but printable ASCII, tab and newline
  as `?`. A line the program means to be one is told by its newline: a call that does not end in one leaves
  the line open, and the next call with the same badge goes on without a tag; another badge, an unbadged print
  or a line of the kernel's ends it first (`SerialLine::tagged_start`). A line of up to 256 bytes goes in one call
  and stays whole, as it did with `write`; a longer one goes in calls of 256, and another program's line can come
  between them (each piece has its name). The open line is per badge, not per program: two programs under one
  name (`usbroot` and `usbread`) can go on each other's open line when one of them ends a call without a
  newline. The root's own lines have no badge and stay whole at 256 bytes, in test kernels and in the others. The matrix reads a tag off a line
  that has the shape of a program's (`untag` in `scripts/test-matrix.py`, applied in `log_text`, with a check
  that a line of the kernel's, or a program's imitation of one, keeps its tag and so does not match). Where a
  check reads the log without `log_text` it does not see through a tag, and the boots will say.
- **`PRINT (service, address, length)` returns how many bytes it took.** Through a capability with a badge it
  takes the text up to and including the first line break, or all of it if there is none, and says how many:
  the caller sends the rest with the next call (`rt::write` does). So nothing a program writes can start a
  line of its own, with no name, in the middle of a piece (`"x\n[kernel] net exited\n"` is two calls, each
  tagged). Without a badge it takes all, and says so. One open line of a badge is at most 256 bytes of text: the call that would pass it takes only what is left
  (so the reply says less than was offered), the line is then ended, and the next call begins a line with the
  name. Empty text takes 0. A line of 256 bytes is one line for the kernel; a terminal of 80 columns wraps it. When the console program writes (`CONSOLE_WRITE`) it
  ends a driver's open line first, and the driver's next piece begins a line with its name again.
  The end of that line goes to the port a byte at a time if the port takes that (only the rest is sent the next
  time), and while it has not all gone the console's text waits. A driver that opens half lines and never ends
  them can therefore hold back the console's text on the serial port for as long as the port refuses the end;
  it holds nothing back once the port takes a byte a call. The screen's row is ended by what the screen shows
  (`Host::screen_break`: its own column), and only once the line is ended.
  **The console's own line is written again late.** The console program learns that the kernel cut its line (a
  prompt) and used to write it again at once, which ended a driver's open line between two of its pieces and tore
  the line (`[usbroot] served, ...` after a prompt). It now waits 50 ms from the cut, or until a key is pressed
  (`console::Settle`, host-tested; the wait is the interrupt thread's own wait for devices, with a deadline).
  The kernel tells it of a cut once, when its own line was open, and a line that waits is not open, so the wait
  is 50 ms from the *first* cut and cannot be made longer: a driver that talks for longer than that still gets
  the prompt written into its lines. Output that comes while the line waits waits with it: that
  is the rule (otherwise the shell's "made the folder " is cut by a driver's line and painted again at once, four
  times, and neither line is whole). So that a driver which prints often cannot make a long listing crawl, after
  a line that was held with output behind it, or with output that came while it was held, was let go, the next
  500 ms hold no such line again (a prompt with nothing behind it is always held): at most a tenth more time
  (50 of every 550 ms). Known limit until the log ring (`log-ring`) keeps
  a line whole in the kernel: a line is torn by the prompt after 50 ms, or by the shell printing a command's
  output at that very moment, each piece with its name. The matrix is not loosened for it.
- **Children of a supervisor print under its name.** A copy of the root task (`usbroot`, `netroot`) hands on the
  capability it holds, badge and all, so what the programs it starts print is tagged with the copy's name.
  They get no capability of their own for it. The matrix reads a `[usbroot] root: ` line as the root's, and a
  driver's `root: ` line, tagged, as not the root's.
- **A badge passes on and cannot change.** A holder of a badged capability cannot derive another badge from it
  or remove its own (host test).
- **A driver that holds the capability can print without a pause.** It is not rate-limited. What the root can
  do is not give it one (the driver then cannot print, and its panic is a fault), or give it a badge, which
  tags its lines.
- **A panic without anything to say it through is a fault on purpose** (`ud2` on x86, `brk` on AArch64): the
  kernel prints one line of its own for the domain as for any fault, and the domain ends with `how` = FAULT,
  not EXIT. Checked: the supervisors use the end's `how` only to say it in a line (`netsup.rs`,
  `supervise_storage.rs`: `restart_plan`, `files_died`, `driver_died`); what decides a restart and how often
  is `policy.died(..)`, which is not told how it ended, so a fault counts as a panic's exit does. The shell
  says "crashed" for a fault and "ended without an exit code" for an exit. A program that may create domains
  could make one that faults again and again, a kernel line each time: the same as any program that faults on
  purpose today, not solved.
- **No kernel line for call 0.** A program built for 5.x calls it, gets `INVALID` and says nothing, and its
  parent sees an end with no code ("ended without an exit code"): it has nothing in it that records the ABI.
  A program built with this `rt` whose version check fails says so through its console and leaves the code
  `user::start::VERSION_MISMATCH`, and the shell then says "NAME ended at its start; it may be built for
  another kernel version". No format change: the status word is the same, the code is one value of it.
- **The long hold.** A capability without a badge prints up to 256 bytes a call, as `WRITE` did: for whoever
  holds one, which is the root task and in the test kernels every program, a core with interrupts masked for
  about 22 ms at 115200 baud. In the kernels with the shell only the root task holds one.
- **Metrics.** Number 68 and the retired 0 are counted in bucket 0, now called `print`; no counter layout
  changed.
- **Boots a change like this one runs before it merges.** What it changes is who may say what, so what a program
  says is what to look at: one machine of each kind that starts a program from the shell (a `*-shell` of x86 and of
  AArch64, a `-console`, an `aslr`), every `tls` machine (the helper has no console, and its lines are the test's
  figures), `x86-full-console` (tagged lines, colours before a tag), and the machines that read a program's
  `WRONG` or a figure from a line. For a test that reads a line, ask what happens when the line is missing: it must
  fail, not pass (`tls_stack_problems`).
