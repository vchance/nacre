# Consoles and terminal access

Status: agreed with the owner, 2026-12-14. Not built.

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
port's interrupts and writes output; the kernel keeps printing its own
messages and programs' `WRITE` to the same port, so they can appear in the
middle of a terminal line.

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
drivers over a register-access trait, and the shell core. No program uses it
yet.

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

Errors: 1 malformed, 2 another read is waiting, 3 cancelled by a reset.

**Choices made here.**

- Line mode: `\r`, `\n` and `\r\n` end a line; Backspace and Delete erase a
  character, Ctrl-U the line; Ctrl-C discards the line and interrupts; Ctrl-D
  ends the input, or ends a line without `\n`. Escape sequences are ignored.
  Output `\n` becomes `\r\n`.
- Raw mode passes every byte, Ctrl-C among them: there is no interrupt. Open
  for the owner, since a program in raw mode then cannot be interrupted.
- A line is at most 256 bytes and unread input 1024. What does not fit is
  dropped and counted.
- The interrupt ends a waiting read (flag 2); with none waiting it signals the
  last watch registered. After taking a console back, a parent registers
  its watch again.
- Reset may be sent by any holder: it only restores defaults. It drops the
  watch and cancels a waiting read, and keeps unread input.
- Short data only: the bulk rings of section 3 are not built.
