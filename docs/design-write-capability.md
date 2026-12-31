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
`PRINT (service, address, length)`. At most 32 bytes (was 256). Same copy as today (`write`, under the
caller's memory lock), then:

- **Bound**: copy at most 32 bytes under the world lock (was 256); the console lock is taken alone.
  With the tag below at most 40 bytes go out: about 3.5 ms at 115200 baud with the port draining, against
  22 ms. A stuck port is bounded by the per-byte cap on both architectures (part 1 gives AArch64 the
  PC's). `rt` cuts a long print into pieces at newlines. The per-core admission count
  (`console_write()`) stays.
- **Told from the kernel's lines**: if the capability's badge is not 0, each line the call starts is
  preceded by `[` the badge as up to 7 printable ASCII characters `] ` (`abi::pack_name`-style). A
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
- **`println!` in `rt`**: uses slot 30 (`rt::PRINT`, beside `BUDGET`) when it holds a print capability;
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

The default test kernel's root derives a **badge 0** print capability into slot 30 of every program it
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
  (`run-*.sh`, `make-image.py`): build only; `test-matrix.py` unchanged by section 4.
- Waiting for a major version and tiny: nothing I would add. `boot::IMAGE_SLOTS` moves anyway.

## 6. A question for the owner (not built unless said)

Once per domain, when a program calls retired number 0, the kernel prints one line of its own:
`kernel: domain N called retired call 0 (WRITE): built for ABI 5.x?`. That is what makes a stale program
file and a forgotten adaptation plain to read. Cost: one bit per domain and about 8 lines. Without it
a 5.x program ends with nothing said.

## 7. Steps, each builds and passes

1. Kernel: `Service::Print`, `PRINT_SLOT`, call 68 with the tag, the sanitising and the 32-byte bound; call 0
   stays working (both calls, 5.2). Host tests: right, badge tag, sanitising, bound, line state.
2. `rt`: `PRINT`, `println!`, panic and `check_version` use the capability; root derives it for every
   program (badge 0 under test kernels). All boots unchanged.
3. `full`: badges for drivers and services; shell-started programs through `out`; C library.
4. The flip: call 0 retired, 6.0, the changelog, the documents (`docs/ipc.md`, `ARCHITECTURE.md`
   section 2, goal 2's table), the one-line kernel notice if approved.

Kernel lines: the old `write` (about 30) and its dispatch arm go; `print` (about 40, with the tag and
sanitising) and the variant and slot come. Expect a net rise of 15 to 25 lines; counted at the end with
`scripts/unsafe-lines.py` and `wc`. No new `unsafe`. The hold bound falls and AArch64 is bounded.
