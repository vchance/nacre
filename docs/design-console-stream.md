# Text to the console through shared memory

Status: **accepted**, 2026-12-30: the owner asked for this step.

The limit on others that a program writing without end still has, where the
serial port is slower than it writes: a `write` message of someone else's waits
for up to 256 bytes of its text, beside what is queued for the port already,
and 24 bytes of the message are taken at a time. A message from the flooding
program's own side (a second program lent the console beside it) waits for what
the rings held when it was first sent, 8 KiB a ring: 0.7 s a ring at 115,200
baud (section 4).

## 1. What is there

A program writes by calling the console with a `write` message of at most 24
bytes (`console::protocol`). Each is a call and an answer: the program stops,
the console wakes, and both cross the kernel. `print` in a loop makes one or
more for every line.

## 2. What changes

A program may hand the console a **stream**: a ring of bytes in memory of its
own, which the console reads. Writing is then a copy and two atomic accesses,
with a call only to wake a console that has stopped looking and when the ring
is full. `write` messages stay: programs that do not ask for a stream, and any
that is refused one, work as before.

No kernel change and no new right: the program allocates the memory from its
own budget, derives a `READ | WRITE` capability and sends it over the console
capability it was lent, which has `GRANT` already. The console maps it with
`MAP`, and reads it through `user::guarded`, as the network service reads a
client's buffers.

## 3. The memory

Three pages, one ring per writer.

| Offset | Word | Written by |
|---|---|---|
| 0 | `head`: bytes written, wrapping | writer |
| 64 | `tail`: bytes taken, wrapping | console |
| 128 | `idle`: the console will not look unless called | console |
| 192 | `closed`: the console has dropped the stream | console |
| 4096 | 8192 bytes of ring | writer |

The console maps all of it, writable for `tail`, `idle` and `closed`.

## 4. Protocol

- **`stream`** (operation 8), carrying the memory: answered `attached`, or
  `failed` (`busy`: no room for another; `malformed`: not such an object). A
  program refused sends messages instead.
- **`drain`** (operation 9): the console takes what is in every stream before
  it answers, and says how many bytes it could not. From the capability with no
  badge only (the shell's) it can carry `close` (streams of lent capabilities
  take what they hold now and no more, and are dropped) or `drop` (they are
  dropped, and what they hold is not put out).

**Writing.** A wake-up call that fails, with every byte already in the ring,
is not an error of the write. Load `tail`; if there is no room, call `drain` and try again.
Copy, store `head` (release), a `SeqCst` fence, load `idle`; if it is 1, call
`drain`.

**Reading.** The console takes what is there when a stream says `idle = 0`,
every 4 ms. After 5 looks that find nothing it stores `idle = 1`, fences and
loads `head` again; if there is something it stays awake. The fences make
either the writer see `idle` or the console see `head`: no wake-up is lost
(`console/tests/stream_loom.rs`). So a flood costs one call a ring (8 KiB), a
program that prints now and then costs what it did, and text is at most 4 ms
late, a prompt with no newline too.

**The console never waits for a writer.** It reads `head` once, takes at most
that much, and goes on. Where the serial port has no room it takes what fits
and comes back.

**Turns at the port** (`console::stream::Turns`). Where the port is full, both
a flooded ring and a `write` message want the room it makes. A message that is
refused claims the next turn: the rings of the other side put out at most 256
bytes more, then none until the message is taken. Then the rings have it again,
and the next refused message waits for its 256 bytes in the same way. Neither
stops the other. A claim not renewed for 10 ms is dropped: every client sends a
refused message again at once, unless it is gone. "Sides" are the lender's ring
and the lent ones.

While a claim stands the console does not move on what it is to take from any
ring (`Turns::mark`): a message of the flood's own side, which must come after
that side's text, waits for what was there when it was first refused and no
more. Without this, one flooding ring refused such a message for ever.

## 5. Order

- Before the console answers any request but keys and counters, it takes what
  every stream holds. So a message, a `read` or a `mode` comes after the text
  written before it, whoever wrote either.
- A `write` message always comes after the text of its own side. Where the port
  cannot take that yet, or the other side has its turn, it is answered "0
  taken", which every client sends again. So where the port is behind, a
  message of the shell's (that a program crashed, say) can come before the
  end of that program's text; the shell's prompt never does (below).
- The kernel's own line about a fault goes to the port when it happens: it may
  come before the last text of the ring of the program that faulted.
- One program's stdout and stderr are one stream.
- **At the end of a program** the shell revokes what it lent, then sends
  `drain` until nothing is left, a few milliseconds apart, then `reset`. The
  program's budget, and so its memory, is destroyed only after that. One that
  ended by itself or faulted: with `close`, and all it wrote is on the console
  before the shell says anything more. One that was interrupted (Ctrl-]): with
  `drop`, and what its ring still holds is not put out, which at three full
  rings and a serial port would take seconds. A C program also drains before it
  exits, so that its text comes before the kernel's line.
- `reset` drops the lent streams.

## 6. What a hostile writer can do

| It does | Effect |
|---|---|
| Writes any `head` | More than the ring ahead: its stream is dropped |
| Changes bytes under the console | Each is copied once; its own text is what it is |
| Writes `tail`, `idle`, `closed` | The console's own `tail` is not read back. Its own text stalls |
| Destroys or revokes the memory, or dies | The guarded read fails; the stream is dropped |
| Sends memory that is small, read-only, or too long | Refused or dropped at the first access; too long is refused at once (`guarded::reaches_past`) |
| Sends something that is not memory | `MAP` fails |
| Sends a memory object longer than a ring | `MAP` fails, see below |
| Floods | One ring is taken per turn, in pieces of 256 bytes, with the lock let go each millisecond: keys and Ctrl-C are not held up. Turns at the port, section 4 |

**Writers**: 4 at once, the shell's and three lent; the first place is the
shell's alone, so that a program cannot take all four before the shell prints. Regions with a pager cannot
be sent: `MAP` takes memory objects, which are never filled on a fault.

**What the console's budget pays.** No call says a memory object's size, so
the console has a page of its own mapped behind each ring's place and keeps it
there. `MAP` maps a whole object, page by page, and leaves nothing mapped when
a page is taken: an object longer than a ring meets that page and is refused.
The places and their pages are in one page table, made at the console's start,
so no writer's memory costs the console anything more, and none is refused
because another sent a long one. (The network service's clients can still make
it build tables; that is not changed here.)

**What is no tighter than before.** Between the shell's `revoke` and its
`drain`, a program that is being taken from can still put text into its own
ring, at most 8 KiB, which appears.

**Tested.** Host tests and the loom model (`console/tests/stream*.rs`), a fuzz
target (`console_stream`), and in `x86-full-console`: a flood ended by Ctrl-C,
one that is deaf to it and is taken from, a fault with text not yet taken, and
`startcheck hostile` (run from a file), which sends what is no ring (and checks
`guarded::reaches_past`, which other services use).

## 7. Who uses it

The shell, for all it prints through `Jobs` (lists, `help`, `log`, `cat`), with
a `drain` before it starts a program (a `read` drains by itself). Native programs
through `user::stream::Out`. C and Lua programs: `write` to 1 and 2.

## 8. Counted

`stats` says the bytes and messages that came as `write`, the console's
wake-ups, and the bytes and batches that came through streams.
