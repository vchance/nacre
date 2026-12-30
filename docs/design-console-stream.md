# Text to the console through shared memory

Status: **proposal**, 2026-12-30. Built with it, as CONTRIBUTING.md allows.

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
  it answers, and says how many bytes it could not. It can carry `close`,
  honoured from the capability with no badge only (the shell's): streams of
  lent capabilities take what they hold now and no more, and are dropped.

**Writing.** Load `tail`; if there is no room, call `drain` and try again.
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

## 5. Order

- Before the console answers any request but keys and counters, it takes what
  every stream holds. So a message, a `read` or a `mode` comes after the text
  written before it, whoever wrote either. A `write` message that arrives
  while the port cannot take the streams' text is answered "0 taken", which
  every client sends again.
- One program's stdout and stderr are one stream.
- **At the end of a program** (exit, fault, or Ctrl-]) the shell revokes what it
  lent, then sends `drain` with `close` until nothing is left, then `reset`. The
  program's budget, and so its memory, is destroyed only after that. So all it
  wrote is on the console before the shell says anything more. A C program also
  drains before it exits, so that its text comes before the kernel's line.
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
| Sends a memory object of many pages | See below |
| Floods | One ring is taken per turn, in pieces of 256 bytes, with the lock let go each millisecond: keys and Ctrl-C are not held up |

**Writers**: 4 at once (the shell's and three lent). Regions with a pager cannot
be sent: `MAP` takes memory objects, which are never filled on a fault.

**What the console's budget pays**: page tables for the four places the streams
are mapped. They share one table, which the console makes at its start, so no
writer's memory costs it anything more after. `MAP` maps the whole object, so a
program that sends a long one makes the console build tables for it, which the
kernel keeps for the console until it ends. After one such refusal no lent
capability is given a stream until the next `reset`. It can cost the console
streams it has not yet been given (writers then use messages), and nothing that
it holds. The same holds for the network service's clients.

**What is no tighter than before.** Between the shell's `revoke` and its
`drain`, a program that is being taken from can still put text into its own
ring, at most 8 KiB, which appears.

## 7. Who uses it

The shell, for all it prints through `Jobs` (lists, `help`, `log`, `cat`), with
a `drain` before it starts a program (a `read` drains by itself). Native programs
through `user::stream::Out`. C and Lua programs: `write` to 1 and 2.

## 8. Counted

`stats` says the bytes and messages that came as `write`, the console's
wake-ups, and the bytes and batches that came through streams.
