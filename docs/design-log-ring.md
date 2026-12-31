# Printing without holding up the kernel

Status: **parked**, 2026-12-31: built on the branch `log-ring`, measured, and
not merged, as it showed no gain (section 13). No change of the ABI. Nothing
below describes master.

## 1. What is wrong

The kernel writes a line of its log, and a program's `PRINT`, to the screen and
the serial port before it goes on, with interrupts masked and the console lock
held. A domain's end logs its line while it holds the world lock and every
capability table. So a call that needs one of them, `REPLY_INFO` among them,
waits for the line, and the wait is charged to the caller, budget and deadline
or not. Measured in QEMU (TCG, debug): a domain's end held them typically 13 to
17 ms, once 27 ms; lines over 3 ms had a median of 7 ms, 90th percentile 25 ms,
maximum 97 ms, about 98% of it the screen. No figure for real hardware.

## 2. The queues

* **Kernel lines** go to the log's ring (`klog`), now kept by every kernel. It
  is their one home. The port becomes one more reader of it, with a cursor.
  Appending takes the console lock only so that a line stays whole.
* **`PRINT`** goes to a small queue of its own (4 KiB), not to the ring: `log`
  shows the kernel's lines only, and no program may push them out. Each entry
  carries the ring's position when it was appended, so that the one who writes
  the port puts both out in the order they were appended. The line state
  (`SerialLine`: an open line, its tag) belongs to that writer, so tags and
  line ends are decided in the order of the port.
* **The screen's strip** (PC) is a model in memory, fed as the port is written.
  Drawing it is later and draws what differs, so the screen never falls behind.

## 3. `PRINT` when the queue is full

* A capability **with a badge** (drivers and services in `full`) never waits.
  What does not fit is dropped and counted for that badge, and its next line
  that fits is preceded by `[name] N bytes lost`.
* One badge holds at most **half** of the queue, so that another's line still
  finds room.
* A capability **without a badge** (the root task, the test kernels) loses
  nothing: the call is started again until there is room. The program is
  preemptible meanwhile. It spends its own time doing so; others pay only the
  console lock for the look (a few instructions) and the trap's cost on its
  core, as with any program that makes calls in a loop.

## 4. Who writes the port

One at a time (a flag, never waited for), a **piece** at a time, in no thread's
context, so that no budget pays for another's line.

* The run loop of an **idle core**: pieces one after another, with interrupts
  and its queues looked at between them. An append wakes one idle core, and at
  most one such wake is outstanding, so a flood of lines is not a flood of
  interrupts.
* **No core idle**: the appending core arms its timer at most 10 ms ahead, and
  a core whose run loop finds that nothing was written for 10 ms writes one
  piece. It does so also when a deadline thread is ready: that is interference
  of one piece in 10 ms for the whole machine, and belongs in the admission
  figures of both classes. The port then gets about 1.6 KB/s and a line of 100
  bytes takes 70 ms.

**A piece**: at most 16 bytes to the serial port, only what the port takes at
once, never waiting (bound: 50 us); at most N cells of the screen, N chosen so
that the piece stays under what the deadline class's test allows, and at most
2 ms in QEMU. Real hardware is not measured. A test asserts the longest piece.

## 5. A full ring of kernel lines

No writer waits. If the port's cursor is overtaken (16 KiB of kernel lines
behind), it goes on at the next whole line and says
`[kernel] N bytes of the log were lost`. Bytes, not lines: lines written over
cannot be counted without a lock. Never lost: a panic's and a fatal fault's
text, and early boot.

## 6. Order with the console program

The console program still writes the port itself. While a line of the queues is
part way out, `CONSOLE_WRITE` takes nothing, as when the lock is held today,
and the program is signalled at the line's end. Before a kernel line its open
line is ended, as today. On a machine with no idle core the shell's echo can
therefore wait for one line. The bound is measured and written here: (not yet
measured).

## 7. What must be out

A panic or a fatal fault writes everything still queued at once, waiting for no
lock, then its own text directly. Power-off, a reset, a halt, the end of a run
and the writing of a report file (the laptop's stick, the storage bench) write
everything first. **New, and not covered:** a hang or a hardware reset loses
what is still queued.

## 8. `log-sync`

A build feature that keeps the old way: every line is out before the kernel
goes on. For finding hangs: a boot that hangs is repeated by hand with it. It
is never on in `full`, and the boot matrix runs the new way, which is what
ships.

## 9. Early boot

As before, until the cores are in their run loops.

## 10. Proof

* Loom, for the new parts: an append against the writer going to sleep, the
  cursor overtaken, the `PRINT` queue full. `klog`'s ring is unchanged.
* A boot test with domains ending in a row: the longest time with interrupts
  masked and the longest hold of the world lock, before and after.
* A domain that prints without pause while another driver prints one line:
  that line arrives.
* The test of a loan taken back from another core, with no delay allowed for
  printing.
* The boot matrix finds every line it looks for.

## 11. Not covered

The screen's hand-over to a program (`DEVICE_MEMORY`) still fills and redraws
under the world lock.

## 12. Whole lines from pieces (proposed, not built)

With pieces of 256 bytes most lines come in one call, and this buys little;
the recommendation is not to build it unless split lines are still seen.

A call with a badge takes at most 256 bytes (32 when this was asked for), so
only a longer line, or one a program writes in parts, reaches the queue in
pieces; then whatever is written between two of them ends the first:
one line comes out as two, each with the name. Once the kernel need not write
at once, it can put the pieces together and queue only whole lines.

**Rule.** A piece of a badge that does not end in a line break is kept in a
buffer of that badge and not queued. The line is queued as one entry when its
break comes, when it reaches 256 bytes of text, or `HOLD` (proposed 100 ms)
after its first piece. There are `HELD` buffers (proposed 8), one per badge
at most. With all taken, a piece is queued as it is, as now. Text without a
badge is never held.

**Memory.** Per buffer: the badge (8), the length (2), the first piece's time
(8) and 256 bytes of text, about 280 bytes; 8 of them about 2.2 KiB, static.

**Time under the console lock.** A piece costs a search of `HELD` badges and
a copy of at most 256 bytes. The call that completes a line also moves up to
256 bytes and the header into the queue, as any full-sized call does now.
Each append also looks for lines past `HOLD`. None of this is measured yet.

**Who queues a line left open.** Whoever next takes the console lock to
append or to write. An idle machine has nobody, so the earliest `HOLD` end
joins the times a core arms its timer for (`write_due`).

**What a program can do with it.**

* Leave its line open: it shows `HOLD` late. A prompt printed this way is
  late by that much.
* Hold `HELD` badges' buffers, if it has that many print capabilities, or
  several programs acting together: the others' long lines break in pieces
  again, as they do now. Nothing is lost and nobody waits.
* Keep a buffer for ever: it cannot. `HOLD` counts from the first piece, not
  the last.

**What changes besides.** A held line takes its place among kernel lines when
it is queued, not when it began. The console program's write no longer ends
it. A badge's share of the queue counts its held text. The flush at a panic,
power-off or reset must queue the held lines first; a hang or a hardware
reset loses them.

## 13. Measured, and parked

The longest `PRINT` call that the test `printwait` saw "while programs ended in
a row", in microseconds, one figure a boot, in QEMU (TCG) on GitHub's hosted
runners. "Without" is the same branch with every line written as it was before
(`DEFERRABLE` false). No figure for real hardware.

| Machine | Without the ring | With the ring |
|---|---|---|
| x86-usb-q35-4 | 46374, 26637, 20089, 20049 | 22193, 68619, 45857, 35133 |
| arm-virt-4 | 27465, 9983, 18318, 14805 | 14959, 27220, 25006, 19440 |

Runs: x86 without 53002890346 (1 boot), 53008252613 (3); with 52997372004 (1),
53008259400 (3). arm without 53002886806 (1), 53008249285 (3); with 52997368287
(1), 53008256015 (3).

There is no gain, and x86 looks worse: with the ring fewer calls also fit in the
same test, 64 to 70 against 101 to 134. The first boot of each said "about
half", which the repeats did not bear out.

**The long piece.** One x86 boot with each part of a piece timed (run
53009228269): the longest piece took 11389 us. Of that, drawing what
`port_wrote` feeds to the screen (`screen::feed`) took up to 11103 us, the
serial port up to 3039, the strip's flush 138, and the wait for the console lock
236 (each the longest of its own, not one piece's parts). 1184 of 1553 pieces
took over 2 ms. So while the screen is the kernel's alone, every byte is drawn
into the framebuffer as it is fed, with the console lock held, and writers wait
for it. Section 2's "drawing it is later" holds only for the strip. This does
not explain arm, whose pieces took at most 2.4 to 2.8 ms and which shows no gain
either.
