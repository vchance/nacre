# The kernel queue: batched, completion-based kernel operations

Status: **proposal, second revision**, 2026-12-16. Nothing here is built. First
committed 2026-12-15 (`70d6993`). This revision answers the independent review
(`docs/review-entropy-and-queue.md` part 2, items Q1 to Q12) under the owner's
decisions in `docs/review-2026-12-15.md` sections 12a (item 3), 12c, 12g and
12i.
It is not accepted: `CONTRIBUTING.md` leaves that to the owner, after a reader
who did not write this revision has read it (section 29).

Where to look: section 26 lists each review item, whether the reviewer was
right, and where the answer is. Section 27 is the review log. Section 28 has
the questions for the owner and how each was decided.

Numbers marked *estimate* are derived, not measured. Facts about other systems
carry a source in section 24 or **(unverified)**. Statements about this
kernel's code were checked against `master` at `220bcc6` (ABI 3.2).

Words used: a **request** is one entry on the submission side, a
**completion** one entry on the completion side, **ENTER** the one system call
that drives a queue, **in flight** a request the kernel has taken and not yet
completed, a **record** the kernel memory that holds one in-flight request, a
**section** a stretch of kernel code that holds the world lock's shared mark
(`docs/locking.md` 4.1), a **stretch** the kernel code between two points at
which the core takes its interrupts (`After::Work`).

## 1. Why

Four reasons, in the order they matter for Nacre.

1. **Long operations hold the caller.** `ALLOCATE`, `DESTROY`, `REVOKE` and,
   since limits L2, `MAP`, `MAP_INTO`, `DELETE` and the freeing of large
   memory are done in bounded steps (`After::Work`; `core/src/scheduler/`
   `allocate.rs`, `teardown.rs`, `revoke.rs`, `mapping.rs`), but the thread
   stays in the kernel until the last step: the call is not answered and the
   program does not run. A supervisor that destroys a sandbox serves nothing
   else meanwhile unless it spends a thread on it (review 3.2). The kernel
   already has asynchronous operations; it presents them as synchronous ones.
2. **A thread waits in one place.** Today that is one endpoint or one
   notification. `BIND` (`docs/ipc.md` 4.4) would add "both" and is not
   built. There is no way to wait for "a doorbell, or this timeout, or that
   teardown finishing".
3. **Entry and exit are about to get expensive on some CPUs.**
   `docs/speculation.md` 4.1 puts work on every kernel entry or exit for
   several classes (VERW, the branch-history sequence, on AMD Zen 1 to 4 an
   IBPB at every entry while more than one trust group exists). That cost is
   per trap, not per operation. A batch pays it once.
4. **Traps per job.** Spawning a program is, per `user/src/spawn.rs`, 20 to
   40 calls for a small program (*estimate*, by reading). At the 150 ns target
   for a null call that is 3 to 6 µs of the 100 µs target for creating a
   domain: about 5%. It is not the main argument.

**Caller-chosen slots are built (ABI 2.0, `docs/ipc.md` 4.4a), and the queue
depends on them.** A later request names the slot an earlier one fills. No
mechanism for passing one request's result to the next is needed.

What the queue does not do: it carries no payload data (rings do, `docs/ipc.md`
4.8), it does not replace `CALL` and `REPLY_RECEIVE`, and it adds no thread to
the kernel. (The kernel does make one kind of thread since L2 step 1: the
thread that frees an ending domain, `docs/teardown.md` section 9. The queue
uses it for one thing, section 13, and adds none.)

## 2. The design in one page

- A **queue** is a kernel object, made from a budget and a memory object the
  caller allocated. It belongs to one thread. One queue a thread.
- The memory holds two arrays: requests (64 bytes each), which only the
  program writes and the kernel reads, and completions (32 bytes each), which
  only the kernel writes. The kernel reaches them one page at a time through
  its per-core window; it never maps them for good.
- **Every access to that memory is inside a section**, with the test that the
  queue is alive in the same section. The queue is killed, and its memory let
  go, only by a holder of the world lock in exclusive mode, which waits for
  every section to end. That is the whole argument that a page cannot be
  freed under the window (section 5.2).
- **One call, `ENTER`,** hands over new requests and optionally waits for
  completions, with a deadline. The indices travel in registers. The kernel
  keeps its own copy of every index and of the sizes, and reads nothing from
  the shared memory but request entries, each copied once and then checked.
- A request is run in one of three ways. **In line**: done before `ENTER`
  takes the next request; this is most calls. **Stepped**: bounded steps of
  work on the owner's CPU time, taken while the owner is inside `ENTER`, so
  several long operations interleave and the program gets control back between
  slices. **Parked**: waiting for an event (a notification, a time).
- **Completions are written by the owner thread only**, during `ENTER`
  (decision 12c.2). An event on another core marks a record under the lock of
  the object waited on and signals the queue's notification.
- **A queue can cost other parties little.** At most one parked request a
  queue on any one notification, one timer entry a queue, and a queue's own
  notification wakes threads only (decision 12g.2). No request parks on a
  notification that an interrupt signals (decision 12i.3). Section 11.
- Kernel memory for a queue is fixed when it is made and charged then. A
  request is taken only if there is already room for its completion.
- Synchronous calls all stay (decision 12c.5). Every operation exists once in
  the kernel; the call and the request are two ways in.

## 3. What others do

| System | Model | Taken | Not taken |
|---|---|---|---|
| **Linux io_uring** | Two rings shared between program and kernel, mapped from kernel memory. The program advances the submission tail and the kernel the completion tail [1]; indices are masked with the ring's size mask [1]. `io_uring_enter` submits and can wait for `min_complete` completions [2]. `user_data` is "passed unchanged from submission to completion" [1]; `res` holds the result or `-errno` [1]. `IOSQE_IO_LINK` chains requests: an error breaks the chain and the rest complete with `-ECANCELED`, and chains "are not supported across submission boundaries" [2]. Registered files and buffers avoid per-request lookups [2]. `IORING_OP_ASYNC_CANCEL` cancels by `user_data` [2]; `IORING_OP_LINK_TIMEOUT` bounds a linked request [2]. `IORING_SETUP_SQPOLL` starts a kernel thread that polls the submission ring [1]. Completion overflow is a special case with its own errors (`EBUSY`, `EBADR`) [2]. | The shape: request and completion arrays, a tag echoed back, one call that submits and waits, links with cancel-the-rest, cancel by tag, a timeout as an operation. | Rings in kernel memory (ours is the caller's budgeted memory). A kernel polling thread (no kernel threads here). Completions written from any context (decision 12c.2). Overflow lists (section 9 makes overflow impossible). Hundreds of operation codes: io_uring's size is its known cost. Google reported that 60% of the exploits submitted to its kernel bug bounty in 2022 targeted io_uring and turned it off in ChromeOS, for Android apps and on its production servers [3]. The lesson taken: few operations, each the same code as its synchronous call, and no second implementation. |
| **seL4 (MCS)** | One operation per trap. Reply objects hold the reply capability and track donation; a passive server runs on its caller's scheduling context [4]. Long operations (deleting objects with derived objects) poll for interrupts at preemption points and, if one is pending, return to user level so that the call is executed again [5]; some long operations are still not preemptible in the default configuration [6]. That seL4 has no batched or completion interface is **(unverified: an absence, from memory of the manual)**. | Restartable long operations, which Nacre has as `After::Work`; reply objects and donation (`docs/ipc.md`). | Restart by re-executing the call from the program, which keeps the caller occupied exactly as today. |
| **Fuchsia (Zircon ports, FIDL)** | `zx_object_wait_async` registers interest in signals on any object and returns at once; packets are queued on a port and read with `zx_port_wait`, one packet per call, with an absolute deadline; a packet carries a `key` chosen at registration [7][8]. FIDL messages go over channels, at most 64 KiB each, with larger ones proposed to overflow into a memory object [9]. That FIDL's dispatchers sit on ports is **(unverified here; inferred from the async wait calls in the C++ transport)**. | The key (our tag). "Wait for any of many objects" as one object a thread waits on. Absolute deadlines. | Kernel-allocated packets: a port's queue is kernel memory per event. One packet per trap. Ports wait for events only; operations are still one call each. |
| **Windows I/O ring** | `CreateIoRing` makes a submission and completion queue pair; the submission size is rounded to a power of two and the completion queue is at least twice as large [10]. `BuildIoRing…` calls queue entries in user mode and `SubmitIoRing` submits them and optionally waits for a number of completions [10]. The queues are a section the kernel maps into both system and user space; a completion carries `UserData`, a result code and an information word; files and buffers can be pre-registered [11]. Whether the user view of each queue is read-only is **(unverified)**. | Completion array larger than the request array by default. | Kernel-owned queue memory. |
| **NVMe** | Queues in host memory, read and written by the device. A command is 64 bytes and a completion 16 [12]. The host tells the controller the new tail by **writing the value to a doorbell register**; a completion carries a phase bit that flips each pass so the host can tell new entries without a shared index [12]. Up to 65 535 I/O queues, so that each core can have its own pair [13]. The largest queue size is commonly given as 65 536 entries; a Linux developer reads the capability field as 15 or 16 bits and disputes it **(unverified; the specification was not read)** [14]. | **Indices travel with the doorbell, not in shared memory**: `ENTER` carries the tail in a register. One queue pair per thread of execution. 64-byte requests. | The phase bit: we return the completion tail in a register instead. |
| **Redox** | System calls go to user-space scheme servers. A "Redox-flavoured io_uring" was drafted in 2020 with kernel-managed single-producer, single-consumer rings [15]; a funded project (2025-06 to 2026-10) is adding ring buffers between drivers, services, the kernel and applications and measuring them [16]. Whether either is in the mainline kernel today is **(unverified)**. | Nothing specific; it confirms that a Rust microkernel aimed at real machines has arrived at the same need. | |
| **FlexSC** (research, 2010) | "Exception-less system calls": requests are written to a shared page and the kernel runs them in batches; the paper separates the direct cost of a trap (the mode switch) from the indirect cost (pollution of processor caches) and reports large gains for server programs [17]. | The measurement that the indirect cost matters, which is reason 3 of section 1 in an older form. | Kernel worker threads that run the calls on other cores. |

## 4. The queue object

**Names.** In prose and in the ABI it is the queue: `QUEUE_CREATE`, `ENTER`.
In Rust it is not, because `core/src/queue.rs` and `core/src/tests/queue.rs`
are the run queues and `ipc.rs` and `timer.rs` have waiter and timer queues:
the modules are `core/src/batch.rs` (layout, counters, records),
`core/src/scheduler/batch.rs` (`QUEUE_CREATE`, `ENTER`) and
`core/src/tests/batch.rs`; the type is `BatchQueue`; the ABI module is
`abi::batch`. No file or type called `queue` or `Queue` is added.

**Making one.** `QUEUE_CREATE(budget, memory, geometry, notification, badge,
destination slot)`. `budget` needs `SPEND` and pays for the kernel's part
(section 9). `memory` is a memory object of RAM with `READ` and `WRITE`, of
exactly the size the geometry asks for; device memory is refused (`INVALID`).
`notification` needs `SIGNAL` and `WAIT`; with `NO_SLOT` the kernel gives the
queue a notification of its own that no capability names. So every queue has
one. `badge` is one bit. The new capability lands in the slot the caller
chose (`OCCUPIED` if it holds one).

| Refused | Status |
|---|---|
| the calling thread owns a live queue | `OCCUPIED` |
| the notification is already some queue's own | `OCCUPIED` |
| the notification has a parked request of any queue waiting on it | `INVALID` |
| geometry out of range, layout version not 1, memory of the wrong size or kind | `INVALID` |
| the budget cannot pay | `NO_MEMORY` |

A thread whose queue is **dead** (section 13) may make another: its memory
may have been revoked by someone else, and it must be able to go on. The dead
one stays until its capability is deleted.

**Who owns the memory.** The caller. It allocates the memory object from its
own budget and maps it in its own domain, as it would for a ring. The queue
holds a counted handle to the object (`docs/locking.md` 3.8b) and records its
use as a mapping is recorded: one record of `core/src/records.rs`, of a new
kind that maps no page, on the `TIE` ring of the capability it was made
through, the `OBJECT` ring of the memory object and the `DOMAIN` ring of the
caller's domain. So the paths that remove a mapping find the queue's use by
the head of a ring, with no search, and each kills the queue: `REVOKE` or
`DELETE` reaching that capability, a `DESTROY` of the memory's budget, the
domain's end. A capability moved by a message takes the record with it, by
the splice that moves mappings.

*Recommended over* kernel-allocated queue memory mapped into the caller
(io_uring, Windows): the pages are sandbox frames on the caller's budget like
any other and the kernel's map does not grow. The no-direct-map rule in its
present form (`docs/no-direct-map.md` section 7, as amended 2026-12-14: the
kernel may hold a sandbox frame mapped as its own while it is a kernel frame)
is not widened: queue pages are never the kernel's own and are seen only
through the window.

**Who may use it.** The thread that made it, and no other: `ENTER` by another
thread answers `NOT_PERMITTED` (decision 12c.4).

**Geometry.** One word: layout version (1), request pages `s` and completion
pages `c`, each a power of two, and the number of records `f`.

| | Smallest | Largest | Entries |
|---|---|---|---|
| Request array | 1 page | 64 pages | 64 a page: 64 to 4 096 |
| Completion array | 1 page | 128 pages | 128 a page: 128 to 16 384 |
| Records, `f` | 0 | 256 | in kernel memory |

The memory object is `s + c` pages: the request array from offset 0, the
completion array from the first page boundary after it. Both entry sizes
divide 4 096, so no entry crosses a page and one window mapping reaches a
whole entry. All fields are little-endian and naturally aligned. The largest
queue's memory is 192 pages, under the 512 that one hold may free.

`f` = 0 is allowed and useful: an **in-line queue**, on which every request
runs to its end before the next is taken (section 10). It is all that stage
Q1 builds.

**No header page.** Sizes and indices are in the kernel object; indices are
passed in registers. Nothing in shared memory tells the kernel where anything
is.

**Indices and wraparound.** Four free-running unsigned 32-bit counters:

| Counter | Advanced by | Kept by | Told to the other side |
|---|---|---|---|
| request tail | program, after writing requests | library | argument of `ENTER` |
| request head | kernel, as it takes requests | kernel object | result of `ENTER` |
| completion tail | kernel, as it writes completions | kernel object | result of `ENTER` |
| completion head | program, as it reads completions | library | argument of `ENTER` |

An entry's place is `counter & (n - 1)`. `ENTER` checks its register values:
the request tail must not be behind the last tail it was given and at most `n`
ahead of the kernel's head; the completion head must be between the last value
given and the kernel's completion tail. Anything else answers `INVALID` and
changes nothing. **A tail that moves back is refused**: withdrawing requests
would make "the last request before the tail" (section 6.3) change under the
kernel.

## 5. Reading and writing the memory

### 5.1 The rule (decision 12c.1)

> The kernel reads program memory in two places only: the bytes of a `WRITE`,
> and request entries of a queue the calling thread owns. It writes program
> memory in one place besides zeroing and loading: completion entries of that
> queue. For the queue it goes through the per-core window, one page at a
> time, inside a section in which it has seen the queue alive, with raw
> pointers and volatile accesses, never a Rust reference. It copies a request
> out once and uses only the copy. It never follows an address or an offset
> found in program memory, and it never reads back what it wrote.

As built today: `WRITE` copies its text under the world lock held exclusively
(`Scheduler::write`). The four entropy and time calls pass bytes in registers
and touch no program memory (ABI 2.2). The buffer-filling entropy call of
decision 12f.3 is not built; when it is, it and the queue's completion write
are the same small primitive (window, section, liveness test), and this rule
gains its third place.

No kernel mapping of a queue page outlives one `with_window` call, on one
core, with interrupts masked.

**No fault is possible.** The kernel uses the frame numbers the queue recorded
at creation, not the program's addresses. If the program unmaps the memory
from its own address space the kernel is unaffected.

**Cost.** One window use is a page-table entry written and a local TLB
invalidation. A section is a store, a fence and a load to enter, and a store
to leave. Tens of nanoseconds each *(estimate; measured at stage Q1 before
anything else is built on it)*. The queue uses window slot 1; every present
use of the window is slot 0 (`space.rs`, `frames.rs`, `mapping.rs`), so the
two cannot collide if they are ever nested.

### 5.2 Why a page cannot be freed under the window (review Q1)

The first revision said completions are written "with nothing held" and also
that removal cannot overlap a step. The reviewer is right that both cannot
hold: an exclusive holder waits only for cores that hold the shared mark
(today, also for every capability table). The fix:

**The lock.** The world lock (`core/src/world.rs`), in shared mode. Not an
epoch, and not the caller's table: the table works today only because the
exclusive mode still takes every table, which limits L3 removes. The proof
below uses the shared mark alone, so L3 does not disturb it.

**Three rules.**

- **A1.** Every `with_window` on a queue page happens inside a section, and in
  that same section, before it, the kernel has read the queue's `dead` flag
  and found it clear.
- **A2.** `dead` is set, and the queue's handle on its memory released, only
  while the world lock is held exclusively.
- **A3.** The queue's handle is released only after `dead` is set. While the
  handle is held the memory object exists and its frames are its own: a
  memory object's frames are freed only when its last reference goes
  (`core/src/object.rs`).

**Proof.** Take any window use, in section S on core A. By A1, S saw `dead`
clear. An exclusive hold cannot overlap S: an exclusive entry waits until
every core's mark is idle, and a shared entry that sees the raised phase waits
it out before going in (`docs/locking.md` 4.1; loom-checked there). So `dead`
was clear when S began and no exclusive hold happens during S. By A2 `dead`
stays clear for all of S, so by A2 and A3 the handle is held for all of S, so
the frames are not free during S. ∎

**The three calls, on another core.** Each is exclusive in every hold today
(`docs/locking.md`, "L2 step 3": "`MAP`, `MAP_INTO`, `DELETE` and the rest
stay exclusive"; a `REVOKE` hold and a `DESTROY` step are exclusive;
`Objects::free_step` runs "only under the world lock held exclusively").

| Call on core B | How it reaches the queue's pages | Why A is safe |
|---|---|---|
| `REVOKE` or `DELETE` of the capability the queue was made through | the use record at the head of the capability's `TIE` ring: the hold kills the queue (sets `dead`, unlinks the record, releases the handle) | the hold waits for A's section; A's next section sees `dead` |
| `DELETE` of another capability to the same memory | not at all: the queue's handle keeps the object | nothing is freed |
| `DESTROY` of the memory's budget | the use record on the object's `OBJECT` ring, before the object is destroyed (as mappings are removed first) | as the first row |
| `DESTROY` of the queue's own budget, the owner's or domain's end | `dead` is set; the handle is released later, in the queue's last step, also exclusive (section 13) | as the first row |

**What a later locking stage must keep.** If `REVOKE`, `DELETE` or teardown
ever stop being exclusive (locking stages 4 to 6, paused), killing a queue
must still be something every section waits for. That is a line for those
stages' notes, and the loom model below fails if it is forgotten.

**The handle of `ENTER`.** `ENTER` looks the queue up once, in its first
section, and keeps a counted handle in the thread until it returns. So the
kernel object (the record, the counters, the in-flight records) outlives the
call even if the capability is deleted meanwhile. This handle keeps kernel
memory only; it is A3's handle on the *memory object* that keeps the pages.

**Tests.** Loom: a kill on another core (each of the four rows) against a
completion write and against a request read; the model's `with_window` panics
if the frame under it is free or is freed while it is mapped. The fake
machine does the same in every host test, so the fuzzer checks A1 on every
path. A unit test asserts that no code path reaches `with_window(1, ..)`
without a section (the function takes the section's guard as an argument, so
the compiler states it).

### 5.3 Copy, then validate

For each request: in a section, map the page, copy the 64 bytes to kernel
memory with one volatile read per word, unmap; from then on only the copy is
used. If the request cannot start yet (no record free, section 8) the copy is
kept in the queue's one **held** slot: the entry is never read a second time.
Checks are made on the copy: operation code known, reserved fields zero,
flags known, then the operation's own checks, which are those of the
synchronous call. A program that rewrites a request while the kernel copies
it gets some mixture of the bytes it wrote, which is a request it could have
written outright. Linux enforces the same with `READ_ONCE` on request fields;
double reads were still being found there in 2025 and 2026 [19].

A bad request is not an error of `ENTER`. It gets a completion with
`INVALID`, and the batch goes on (subject to links, section 6.3).

### 5.4 Ordering and the memory model

**In this design there is no concurrent access to order.** The owner writes
requests in user mode; the kernel reads them inside the owner's own `ENTER`,
on the core the owner runs on. The kernel writes completions inside that
`ENTER`; the owner reads them after it returns. Tail and head are register
values. Between the write and the read lies a kernel entry or exit on the same
core, or, if the thread moved, the scheduler's locks.

| Access | By | Required |
|---|---|---|
| write a request | owner, user mode | plain stores, before the `ENTER` that passes the new tail |
| read a request | kernel, in the owner's `ENTER`, in a section | volatile reads into a copy; no barrier |
| write a completion | kernel, in the owner's `ENTER`, in a section | volatile writes; no barrier |
| read a completion | owner, after `ENTER` returns | plain loads |

The library reaches the arrays through raw pointers or `Relaxed` atomics,
never `&` or `&mut`, because the kernel writes them outside Rust's view.

Another thread, or another domain that maps the same memory object, may
scribble on the arrays. What it writes into the request array runs with the
owner's authority when the owner next enters. A program that shares its queue
memory has given its authority away; the library never does (section 16).

**If completions were ever written from another core** (decision 12c.2 puts
this off to Q5, with numbers) the rules become those of a single-producer,
single-consumer ring. That would be a **new layout version**: a header page
in front moves every offset. And it would need all of 5.2 again for a writer
that is not the owner, a signaller holding someone else's frame under its
window; the layout leaves room, the proof does not carry over. For the
record, corrected (review Q9):

| Step | Rust ordering | x86-64 | AArch64 |
|---|---|---|---|
| Producer writes the entry, **then** publishes its tail | `store(Release)` of the tail | plain `mov` for ordinary stores; if the entry was written with non-temporal stores, `sfence` before the tail | `stlr` for the tail; or `dmb ishst` **between** the entry's stores and the tail's `str` |
| Consumer reads the tail, then the entry | `load(Acquire)` | plain `mov` | `ldar`; or `ldr` of the tail, `dmb ishld`, then the entry |
| Consumer publishes its head | `store(Release)` | plain `mov` | `stlr` |
| Sleeper sets "wake me", then re-checks the tail; waker publishes the tail, then checks "wake me" | on each side `store`, `fence(SeqCst)`, `load` | `mfence` between them, or a locked instruction | `dmb ish` between them |

The first revision had "`str` followed by `dmb ishst`" in the first row. That
was wrong, as the reviewer said: a barrier after the tail's store orders
nothing that matters, and the tail could be seen before the entry. `dmb
ishst` orders the stores before it against the stores after it [22][23], so
it goes after the entry and before the tail. Linux builds exactly this:
`smp_wmb()` is `dmb(ishst)` on arm64, a release store is `stlr`, an acquire
load is `ldar` [22]; its circular-buffer guide writes the item, then
publishes the index with a release store, and the consumer loads the index
with an acquire load before reading the item [24]. `sfence` makes every store
before it globally visible before any store after it [25]; that ordinary x86
stores need nothing is **(unverified against the Intel manual; standard)**.
That Rust emits `stlr` and `ldar` for release and acquire on AArch64 is
**(unverified; check the disassembly if this is ever built)**. The Arm
Architecture Reference Manual itself was not read; [23] is a mirror of the
A64 instruction pages.

## 6. Requests

### 6.1 Format

64 bytes, one cache line, 64 to a page.

| Offset | Size | Field | |
|---|---|---|---|
| 0 | 2 | `op` | operation code, section 6.2 |
| 2 | 2 | `flags` | below |
| 4 | 4 | reserved | must be 0, else `INVALID` |
| 8 | 8 | `tag` | the program's; copied to the completion, never interpreted |
| 16 | 48 | `a0` … `a5` | six argument words, meaning by operation |

| Flag | Meaning |
|---|---|
| `LINK` | The next request starts only when this one has completed with `OK`. Otherwise the rest of the chain completes with `CANCELLED` and is not run. |
| `QUIET` | No completion is written if this request ends `OK`. Failures are always written. |
| `WIDE` | Reserved (stage Q4): the next entry holds eight more words. |

Unknown flag bits answer `INVALID`.

**Slots.** Every operation that makes a capability takes its destination slot
as an argument, exactly as the call does since ABI 2.0.

**Deadline.** Every operation that can be stepped or parked takes an absolute
deadline in `a5`, on the monotonic clock, `NEVER` for none. Section 12.

**No pointers.** No argument is an address the kernel reads or writes.

### 6.2 Operations

Operation codes are their own small numbering (`abi::batch::op`). Each is the
same kernel function as its call, with the same rights checks and answers.

**How a request is run is decided when it is taken, by what it finds**, not
by its code alone (review Q7). As built since L2, `DELETE`, `MAP` and
`MAP_INTO` are one hold for small things and many for large ones, and which
is not known until the first hold.

| Operations | Runs | Stage |
|---|---|---|
| `NOP`; `CREATE`, `DERIVE`, `SPLIT`; `DOMAIN_CREATE`, `DOMAIN_GIVE`, `DOMAIN_END`, `DOMAIN_CEILING`; `THREAD_CREATE`, `THREAD_START`, `THREAD_STOP`; `CONTEXT_SET`, `CONTEXT_BIND`; `FAULT_HANDLER`; `SIGNAL`; `INTERRUPT_ACK` | in line, always: one hold | Q1 |
| `DELETE`, `MAP`, `MAP_INTO` | in line if the first hold finishes it; otherwise it has **steps left** | Q1 |
| `ALLOCATE`, `DESTROY`, `REVOKE` | has steps left after its first (an `ALLOCATE` of at most 16 pages may finish in one) | Q1 |
| `WAIT` (once, or `MULTI`), `TIMEOUT` | parked | Q3 |
| `SEND` with deadline 0 and `REPLY`, with capabilities, through `WIDE` entries; a domain's stepped end (limits L6) | | Q4 |
| Never: `CALL`, `REPLY_RECEIVE` (owner decision); `RECEIVE` (section 18); `EXIT`, `THREAD_EXIT`; `VERSION`, `CLOCK`, `WRITE`, `DOMAIN_INFO`, the entropy and time calls (nothing to gain, or more result words than a completion has); `QUEUE_CREATE`, `ENTER` | | |

**A request with steps left** goes one of two ways:

- If a record is free, it takes one and is **stepped**: later requests are
  taken while it is in flight.
- If none is free it runs **in line, in steps**: the thread finishes it before
  taking the next request, with its state in the thread (`Thread::work`,
  exactly what the synchronous call uses today), preemptible between holds.
  This is always so on a queue with `f` = 0, and so in all of stage Q1.

`ALLOCATE`, `DESTROY` and `REVOKE` on a queue with `f` > 0 and no record free
are different: they wait, held, for a record (back-pressure), because running
them in line would hold the thread for the very time the queue exists to give
back. `DELETE`, `MAP` and `MAP_INTO` cannot wait, because by the time they
know they need steps they have begun.

A parked request needs a record. On a queue with `f` = 0 it completes with
`FULL`; with `f` > 0 and none free it waits, held.

A program can rely on this much and no more: a request without `LINK` *may*
be overtaken by later ones; whether it is depends on records.

### 6.3 Order, and where a chain waits (review Q2)

- Requests are **taken** in array order. Requests run in line are **done** in
  array order: a batch of them behaves exactly like the same calls made one
  after another.
- A stepped or parked request **without `LINK`** does not hold up the requests
  after it.
- A **chain** is a run of requests each with `LINK` but the last. It is
  strictly sequential.
- **When a chain's member is in flight, the request head stops.** The rest of
  the chain stays in the array, unread, and so does everything behind it. The
  kernel keeps one word for this in the queue: *chain open, waiting for record
  k*. When record k completes `OK` the head moves on; when it completes
  otherwise, the kernel takes the following requests one a stretch and
  completes each `CANCELLED` without running it, up to and including the
  first without `LINK`.
- So **at most one chain waits, it is at the head, and nothing of it is stored
  but that word.** Entries are still read once each, when taken. If the
  program rewrites the unread part of a waiting chain, it gets what it wrote.
- A request with `LINK` that is the last before the tail at the moment it is
  taken ends its chain: `LINK` is ignored. (The tail never moves back,
  section 4, so this is decided once. io_uring likewise does not carry a
  chain across a submission [2].)
- A chain broken half way leaves what was done: there is no rollback. The
  idiom for spawning is the one programs use: make the child's budget first,
  and on any failure `DESTROY` it.

The reviewer is right that the first revision said three incompatible things
(the head stops; only the chain waits; nothing is stored). This revision
takes the first, which the review says is enough, and says plainly what it
costs: **a chain with a long `ALLOCATE` in it stops the queue until the
`ALLOCATE` is done, and a chain with a parked `WAIT` in it stops the queue
until the event, the request's deadline, or a cancel.** Cancel therefore does
not travel through the request array (section 12). A program that wants a
long operation not to hold up others leaves `LINK` off it and orders by its
completion. The alternative, copying waiting members into records, is
question 2 of section 28.

## 7. Completions

32 bytes, 128 to a page.

| Offset | Size | Field | |
|---|---|---|---|
| 0 | 8 | `tag` | from the request |
| 8 | 4 | `status` | an `abi::status` code |
| 12 | 2 | `flags` | `MORE`: further completions with this tag will follow (a `MULTI` wait). `PARTIAL`: the operation stopped early and `r0` says how far it got. `WIDE`: reserved; the next entry holds four more result words. |
| 14 | 2 | reserved | 0 |
| 16 | 16 | `r0`, `r1` | result words of the operation |

No operation queued in this plan answers more than two words. `WIDE` is
reserved now so that one can later (review Q12); a kernel of layout version 1
never sets it.

**Errors at three levels, kept apart.**

1. `ENTER`'s own status: `NO_CAPABILITY`, `NOT_PERMITTED` (not the owner),
   `GONE` (the queue is dead), `INVALID` (indices or flags), `TIMED_OUT` (the
   deadline passed before `wait` completions were there; the results are
   still valid). Nothing else.
2. A request that fails its checks: a completion with `INVALID`.
3. The operation's answer: the status the synchronous call would give.

Statuses that are new or gain a meaning:

| Status | Meaning here |
|---|---|
| `CANCELLED` (new; named in `docs/ipc.md` 4.4, absent from `abi` 3.2) | not run because an earlier request in the chain failed; or stopped by a cancel |
| `FULL` | a parked request on a queue with `f` = 0 |
| `OCCUPIED` | a second parked `WAIT` on a notification this queue already waits on; a second in-flight `DESTROY` of a budget this queue is already destroying (section 11) |

**Partial results.** What stopping early (cancel, the request's deadline)
leaves:

| Operation | Stopped early | Completion |
|---|---|---|
| `ALLOCATE` | Nothing: frames freed or left being freed on the budget's list (`docs/limits.md` 4.4 step 3), charge refunded as they go, no object | `CANCELLED` or `TIMED_OUT` |
| `REVOKE` | What was deleted stays deleted; the rest stays | `PARTIAL`, `r0` = capabilities and mappings removed |
| `DESTROY` | The budget stays dying; a later `DESTROY` by any holder goes on (`docs/teardown.md`: no cursor is kept) | `PARTIAL`, `r0` = steps done |
| `MAP`, `MAP_INTO` | The mapping record and the pages mapped so far are removed, 512 pages a step, before the completion (as the call does when refused half way) | `CANCELLED` or `TIMED_OUT` |
| `DELETE` | Cannot be undone: the capability stays *being deleted*; the next `DELETE` of the slot, a `REVOKE` that reaches it, or the domain's end takes the rest (as built) | `PARTIAL` |

**When they are written.** By the owner thread, inside `ENTER`, in a section:
for a request run in line, in the next section after it is done; for a
stepped one after the step that finishes it; for a parked one at the first
`ENTER` after its event. The program never sees the completion array change
except across its own `ENTER`.

**How the owner learns that a parked request is ready** when it is not inside
`ENTER`: the queue's notification is signalled with the queue's badge when
the queue goes from "nothing ready" to "something ready" (section 11). The
owner waits on that notification wherever it likes and then calls `ENTER`
with `wait` 0 to collect. The signal is an edge: after seeing the badge the
owner must enter before it waits again. The price of this choice is one trap
to collect completions of parked requests, where io_uring's reader needs
none.

## 8. Entering the kernel

| | |
|---|---|
| `ENTER` in | w0 queue, w1 request tail, w2 completion head, w3 deadline, w4 `wait` (low half) and flags (high half), w5 a tag, for `CANCEL` |
| out | status, request head, completion tail, requests in flight |

`wait` is how many completions the caller wants between its completion head
and the returned tail before the call returns. `deadline` is absolute: 0 for
"do not block and do not step what is in flight", `NEVER` for none. Flags:
`CANCEL` (cancel the in-flight request whose tag is w5) and `CANCEL_ALL`.
Section 12.

**One stretch of `ENTER`** does this and then lets the core take its
interrupts (`After::Work`: no lock held, the thread preemptible, the call
going on from kernel state):

1. **One section.** Test `dead`; if set go to section 13. Write the
   completion of the request just run in line, if any. Write completions of
   records that are ready, **at most 16**. If a request may be taken, copy
   it. Leave the section.
2. **One piece of work**, the first of these that there is:
   a. start the request just copied, or the held one if it now can: check it;
      run it under the hold its call takes (shared or exclusive, never inside
      the section of step 1); or park it;
   b. end **one** record that a cancel, a deadline or a broken chain has
      marked (one object lock or one hold);
   c. one step of the request that is running in line, in steps;
   d. one step of one stepped record, round robin, unless the deadline is 0.

A request **may be taken** when the tail is ahead of the head, no request is
held, none is running in line, no chain is waiting at the head, and a
completion place is free (section 9).

**The first stretch** also does the checks: the capability, the owner, the
indices, the flags; it takes `ENTER`'s handle; it marks records for `CANCEL`.

**When it returns.** After a stretch, with nothing left to write:

| Condition | `ENTER` |
|---|---|
| completions between the caller's head and the tail ≥ `wait` | returns `OK` |
| deadline is 0, and step 2 found only (d) or nothing | returns `OK` |
| **nothing is in flight, nothing is held or running in line, and no request may be taken** | returns `OK`, whatever `wait` says (review Q6.1) |
| the deadline has passed | returns `TIMED_OUT` |
| step 2 found nothing and something is parked | **blocks**: a `WAIT` on the queue's notification for the queue's badge, with `ENTER`'s deadline |
| otherwise | next stretch |

So `ENTER` blocks only while a parked request is in flight, which an event,
that request's deadline or `ENTER`'s deadline ends. With nothing in flight it
cannot wait, for ever or at all. `wait` larger than what can ever complete is
not an error: the "in flight" result is 0 and the tails say what there is.

A request run in line, in steps, is finished before `ENTER` returns, whatever
the deadline, as the call would be: its state is in the thread, and a thread
with `work` is in the kernel.

**Giving work a time slice.** `wait` larger than what can complete, with a
deadline a millisecond away, means "work on what is in flight for one
millisecond, then give me control".

So an `ENTER` of 4 096 requests is 4 096 short stretches, not one long one.
Taking several cheap requests in one stretch is an optimisation for Q5, with
measurements and a fixed count.

Rejected: a kernel thread that polls the request array (io_uring's `SQPOLL`
[1]). Decision 12c.3 rules out kernel worker contexts.

## 9. Budgets and kernel memory

**Fixed at creation, charged at creation, to the budget named**, in whole
pages (since limits L1 a budget counts pages only). `abi::batch::cost(geometry)`
gives the number, as `abi::memory_cost` does for memory.

| Part | Size |
|---|---|
| the head: owner, sizes, four counters, the notification, the ready word, the held request (64 bytes), the chain word, the timer entry | *estimate* 256 bytes |
| the frame numbers of its `s + c` pages | 8 bytes a page: at most 1.5 KiB |
| `f` tags, densely, for the cancel scan | 8 bytes each: at most 2 KiB |
| `f` records | **to be measured**; *estimate* about 200 bytes, budgeted 248 |
| one record of `records.rs` for the use of the memory | in the domain's pool: at most one page of the domain's budget, as for a mapping |

**The record (review Q11).** It holds: state, operation, flags and the
deadline; a status and two result words; the operation's state, which is what
`Thread::work` (`Work`, with `MapWork`, `Deletion`, `Revocation`, `Freeing`,
`Reclaim`) and `Scheduler::making` (`Making`: the allocation and its half-made
frames) hold today; and for the lists of section 11 two links, a mask, the
bits gathered and the id of the capability it waits through. The first
revision's "about 128 bytes" predates L2 and those links and is withdrawn.

How it will be measured, before the number enters the ABI: stage Q2's first
commit defines the record type and a host test prints `size_of` for it on
both targets and asserts it is at most `abi::batch::RECORD_BYTES`; the
constant is set from the measurement, and `cost` is computed from it. Until
that commit `cost` is defined only for `f` = 0, which is all stage Q1 accepts
(`INVALID` otherwise). With the budgeted 248 bytes a record and its tag are
256 bytes, 16 a page: a queue with 16 records costs 2 pages, the largest (256
records, 192 array pages) 18.

**Nothing is allocated when a request is submitted.**

- *A completion place.* Let `uncollected` be the kernel's completion tail
  less the completion head the program last passed, and `reserved` the number
  of requests in flight, held, or run and not yet written. The invariant is
  `uncollected + reserved ≤ completion entries`, always. A request is taken
  only while it is strictly less: the place it reserves is the one its last
  completion uses. So **the completion array cannot overflow**, and there is
  no overflow list in kernel memory, the part of io_uring that needed `EBUSY`
  and `EBADR` [2].
- *A `MULTI` wait's extra completions* (review Q6.3: the reviewer is right
  that the first revision let one take a place kept for another request). A
  completion with `MORE` is written only when
  `uncollected + reserved < completion entries`, that is, when a place exists
  **beyond every reservation, the wait's own included**. Otherwise the bits
  stay gathered in the record, where later bits are ORed into them and none
  is lost, and are written when a place appears.
- *A record*, for stepped and parked requests: section 6.2 says what happens
  with none.
- *Whatever the operation itself allocates*: charged exactly as the call
  charges it, to the budget the request names. `ALLOCATE` charges its whole
  cost at its first step, as now.

**A queued `ALLOCATE` can sit charged and unstepped** for as long as its owner
stays out of `ENTER` (review Q12). That is no worse for the budget than
holding the finished object. What changes in the kernel: `held_up` and the
`DESTROY` step that drops a half-made allocation today scan every thread's
`making`, and assume its thread is in the kernel. They will read a list on
the budget instead (section 11).

**CPU time.** Every request and every step runs on the owner thread, on its
scheduling context, charged to its reservation. What an event costs other
parties is section 11.

## 10. In line, stepped, parked: where the work runs

| | Runs | On whose time | Holds up later requests |
|---|---|---|---|
| In line | to the end, in `ENTER`, in order; in steps if it is long and has no record | the owner's | yes, until done |
| Stepped | a bounded step at a time, in `ENTER`, interleaved with other stepped requests | the owner's | no; with `LINK`, all of them (6.3) |
| Parked | not at all: it waits | the event's path pays what section 11 allows | no; with `LINK`, all of them |

**"Asynchronous" here means interleaved on the caller's own CPU time, not
done by someone else** (decision 12c.3). A supervisor that submits a
`DESTROY` gets its thread back between slices; it does not get the teardown
done in parallel on another core. A program that wants that uses a second
thread with its own queue. This is the standing rule for teardown: the caller
does the work, in bounded preemptible steps, on its own time
(`docs/teardown.md` decision 2); CPU time stays honest; and the queue's state
is touched by one thread.

**An in-line queue** (`f` = 0) is the calls made in order with one trap. It
costs one kernel page and two pages of the program's memory.

**A single-threaded server with a long operation in flight** stays responsive
like this: while stepped work is in flight it alternates a short slice
(`ENTER` with a deadline some hundreds of microseconds away) with `RECEIVE`
at deadline 0. That is not idle polling: the thread has CPU work to do for as
long as the loop runs. Once nothing stepped is in flight it blocks as it
always did. What it blocks in, when it also has parked requests, is section
18 (`BIND`).

## 11. What a queue may cost other parties (review Q3 and Q4; decision 12g.2)

The reviewer is right on both. As first written a thread could put 256
waiters on someone else's notification and 256 timer entries on one instant,
the scans of teardown and revocation became threads times `f`, the event's
path held two IPC object locks, and queues could signal each other in a
chain or a loop. The rules:

| Rule | Enforced |
|---|---|
| **P1.** At most one parked request a queue on any one notification. | when a `WAIT` is parked: the owner compares the notification against its own parked records (at most `f`, its own time, no lock). A second completes `OCCUPIED`. A program that wants several masks submits one `WAIT` with their OR; a `MULTI` wait gathers bits in its record. |
| **P2.** One timer entry a queue, whatever its requests' deadlines. | the queue keeps the earliest deadline of its records and arms one entry for it; the owner finds the next on its own time (at most `f` deadlines). |
| **P3.** A notification is the own notification of at most one queue. | `QUEUE_CREATE`: `OCCUPIED`. |
| **P4.** No parked request waits on a notification that is a queue's own; a queue's own notification wakes threads only. | parking on one: completion `INVALID`. `QUEUE_CREATE` naming a notification that has parked requests: `INVALID`. Two counts in the notification, under its lock. |
| **P5.** At most one in-flight `DESTROY` a queue on any one budget. | as P1: `OCCUPIED`. |
| **P6.** A record is found from what it depends on by a list through the record, never by a scan of threads or of records. | below. |
| **P7.** A walk takes at most 64 entries a hold today; limits L4 makes each resumable with a fixed number a hold, records included. | below, and `docs/limits.md` section 6. |
| **P8.** No parked request waits on a notification that an interrupt signals, and no interrupt is bound to a notification that has parked requests (decision 12i.3). | parking a `WAIT` on a notification that an interrupt is bound to: completion `INVALID`. `INTERRUPT_BIND` naming a notification that has parked requests: `INVALID`, and nothing is changed (the status P4 uses for the same kind of refusal; `abi::status::INVALID`, "an argument the kernel does not accept"). A third count in the notification, beside P4's two and under the same lock: how many interrupts are bound to it. `INTERRUPT_BIND` (exclusive, as built) tests the count of parked requests and raises the count of bindings in one hold of the notification's lock, before the binding is put on the line; every path that removes a binding (a new `INTERRUPT_BIND` of the line, the interrupt capability going, the notification or the interrupt destroyed: `core/src/scheduler/devices.rs`, `teardown.rs`) lowers it after the binding is off the line. Parking tests it under the same lock that links the record. |

Since a thread has one queue, P1 to P5 mean: **on any one object, a thread
brings at most its own wait and one record of its queue.** P8 means: **an
interrupt's delivery meets thread waiters only, as today, and is not changed
by this note.** A queue's own notification may have interrupts bound to it
(section 20's driver waits there for its interrupt, its doorbells and the
queue's badge): by P4 it has no queue waiters either. A driver that wants its
interrupt takes it by a synchronous `WAIT` or, after QB, a bound `RECEIVE`.

**The lists.** A record has one pair of links. It is on at most one of:

| List | Head in | Guarded by | Who walks it |
|---|---|---|---|
| queue waiters of a notification (beside the list of thread waiters) | the notification | its lock | a signal (never an interrupt's delivery, P8), the notification's destruction, a `REVOKE` or `DELETE` of a capability to it (comparing the capability's id) |
| half-made allocations of a budget (replaces the scan of `Scheduler::making`) | the budget | its lock | a `DESTROY` step: takes the first, one a step |
| those destroying a budget (replaces the scan of threads for `Work::Destroy`) | the budget | its lock | the budget's last step: marks each done |

A thread's own synchronous call uses the same record type, kept in the
thread, on the same lists.

**What a signal does** (`SIGNAL`) on notification X. An interrupt's delivery
does step 1 and nothing else: by P8 its notification has no queue waiters.

1. As today: under X's lock, OR the bits, walk the thread waiters, wake those
   whose mask matches. Unlock. Nothing here changes, and a notification
   nobody's queue waits on stops here.
2. Only if pending bits match the OR of the queue waiters' masks (one word in
   X): enter a **section**. Under X's lock walk the queue waiters. For each
   whose mask matches: take the bits into the record; a once-only record is
   unlinked and marked ready; OR the queue's ready word (an atomic); if the
   word was zero, note the queue on the stack (at most 64 ids today). Unlock.
3. Still in the section, with **no lock held**: for each noted queue, signal
   its own notification with its badge. That is an ordinary signal of step 1
   on another object. By P4 that notification has no queue waiters, so there
   is no step 2 for it: **the chain is one deep, by construction.**
4. Leave the section.

**One IPC object lock at a time** (`docs/ipc.md` 4.13): X's lock is released
before any queue's notification is locked. The reviewer is right that the
first revision broke this. **The edge:** a queue's notification is signalled
only when its ready word goes from zero to non-zero; the owner's `ENTER`
swaps the word to zero when it collects.

**Why the section.** Between X's unlock and the signal in step 3 nothing
holds the queue or its notification. Freeing a queue, and deleting or
destroying a notification, are exclusive; the section keeps them out, so the
noted ids are good for all of step 3. The cost falls on the right party: a
signal with no queue waiters takes no mark; one with queue waiters may wait
for one exclusive hold, after its thread waiters have been woken. An
interrupt's delivery never enters a section (P8: it stops at step 1). A
signal made by code that is already in a section or an exclusive hold (an
in-line `SIGNAL` request is not; a kill is) uses the hold it has.

**No lost wake-up.** The event ORs the ready word, then signals. The owner,
before it blocks in `ENTER`, has collected (swapped the word to zero) and
then waits on its notification, which takes the badge if it is pending or
queues the thread, under that notification's lock. Either the badge was
pending or the signal finds the waiter: the notification's own guarantee.
A badge left over from a collection that was already made causes one empty
`ENTER`, nothing worse.

**A timer entry falling due**, for a queue: under the timer queue's lock, OR
`TIMER` into the ready word and note the queue; after the lock, in a section,
signal as step 3. The owner then finds which of its records are due.

**What the bounds become** is the table of section 19. In short: no hold
grows, and two rows (a signal; deadlines falling due) go from "64 waiters" to
"64 thread waiters and 64 queue records", because each thread may bring one
queue. An interrupt's delivery stays at 64 (P8).

**A program that lets another thread wait for its queue's badge** on the same
notification loses wake-ups to it. It harms itself only; the library gives a
queue a notification, or a bit, of its own.

**Tests.** Loom: two queues each asked to wait on the other's notification
(the second is refused; with the check removed the model must loop, which
shows the check is what stops it); a signal against the owner going to sleep
in `ENTER`; a signal's step 3 against the queue's deletion on another core;
the rank checker panics on two IPC object locks. Host: a notification with 64
thread waiters and 64 queue waiters, counting entries walked a hold and in
all; `OCCUPIED` and `INVALID` for each of P1, P3, P4, P5; P8 both ways
(a `WAIT` parked on a notification with an interrupt bound completes
`INVALID`; `INTERRUPT_BIND` to one with a parked request answers `INVALID`
and leaves the line as it was; after the binding goes, parking works again),
and an interrupt's delivery to a notification with 64 thread waiters walks
64 entries and takes no shared mark; 256 `TIMEOUT`s on one instant put one
entry in the timer queue.

## 12. Cancellation and deadlines

**Cancel is an argument of `ENTER`, not a request** (changed in this
revision). A request could not be taken while a chain waits at the head
(6.3), which is exactly when a program needs to cancel. `ENTER` with `CANCEL`
finds the tag among the queue's `f` tags (at most 256 compares over 2 KiB,
no lock; the oldest, if several) and marks the record; `CANCEL_ALL` sets one
flag in the queue. The marked records are then ended **one a stretch**
(section 8, step 2b), never 256 in one hold (review Q6.4):

- a parked one is taken off its notification under that object's lock; if its
  event got there first it is already ready and completes normally;
- a stepped one is between steps by construction, since the cancel runs on
  the only thread that takes its steps. What is left is section 7's table;
- a request held, or waiting in a broken chain, completes `CANCELLED`.

The cancelled request completes with `CANCELLED` (or `PARTIAL`). The cancel
has no completion of its own; a tag that is not in flight changes nothing.
A request running in line cannot be cancelled: the thread is inside it.

**Deadlines** come in three places, all absolute:

- `ENTER`'s bounds the call, not the requests.
- A request's own (`a5`): when it passes, the request ends as if cancelled,
  with `TIMED_OUT`. For parked requests the queue's one timer entry (P2)
  wakes the owner. A stepped request is checked at each step; it is on the
  owner's time, so "late" means the owner did not give it time.
- `TIMEOUT` as a request of its own, for an event loop's next timer.

Not taken: io_uring's separate link-timeout request [2]. A deadline field on
the request does the same in one entry.

## 13. The queue's death (review Q5)

**Causes.** (1) Its last capability is deleted. (2) The memory it was made on
is revoked, deleted or destroyed. (3) Its budget is destroyed. (4) Its
notification is destroyed. (5) Its owner thread ends.

**Three states.**

| State | Means | Entered |
|---|---|---|
| live | | |
| **dead** | `ENTER` answers `GONE`; no page of its memory is touched again; no completion is written | one flag, set under the world lock held exclusively, in the hold that causes the death: **constant time** |
| **ended** | no record is in flight; the handles on the memory, the notification and the budget are released; the object goes with its last reference | after the records have been ended **one a step**, by the party named below; the last step is one exclusive hold |

For cause (2) the hold that kills also unlinks the use record and releases
the memory, at once, because a `REVOKE` must leave nobody using the memory.
That is one item of the hold's allowance of 16, and at most 192 pages and
their list frame marked free if it was the last reference: the existing row
"releasing a memory object of at most 512 pages". For the other causes the
memory is released in the last step.

**Ending one record**: a parked one is unlinked under its notification's
lock; a half-made `ALLOCATE` is dropped as a `DESTROY` step drops one today
(frames freed, or the tree left being freed); a half-made `MAP` is unmapped,
512 pages a step, so it may take several; `DESTROY`, `REVOKE` and `DELETE`
records are simply let go (their work has no cursor and anyone may carry on).

**Who ends the records.**

| When the queue dies its owner is | Records are ended by |
|---|---|
| inside `ENTER`, running | the owner, in that `ENTER`, one a stretch; then `ENTER` answers `GONE` |
| inside `ENTER`, blocked | the same: the kill wakes it (below) |
| alive, outside `ENTER` | the owner's next `ENTER` if there is one; otherwise whoever deletes the queue's last capability |
| ended | whoever deletes the queue's last capability |
| any, and the cause is a `DESTROY` of the queue's budget | that `DESTROY`'s steps, one record a step, then the object |

"Whoever deletes the last capability" is always a party that already works in
steps: a `DELETE` (the capability is *being deleted* meanwhile, as one with
many mappings is, `docs/limits.md` 4.4 step 2), a `REVOKE`, the steps that
free an ended domain, taken by the thread the kernel makes for it or by a
`DESTROY` of its budget (`docs/teardown.md` section 9). `EXIT` and a fatal
fault need no caller: the domain's end leaves the queue's capability to those
steps.

**The hard cases.**

- **The queue kills itself.** An in-line `DELETE` of the queue's own
  capability; a `REVOKE` or `DESTROY`, submitted through the queue, that
  reaches the queue's memory, notification or budget. `ENTER` holds a handle
  (5.2), so the kernel object and the record of the request that is running
  stay. The request runs to its end, or for a stepped one to the end of the
  hold that did the killing. No completion is written. The next section sees
  `dead`; the owner ends the records, the killer's own included, and `ENTER`
  answers `GONE`. What the caller sees of a `DESTROY` or `REVOKE` stopped this
  way: `GONE` from `ENTER`, a budget that is dying, a revocation part done.
  It calls `DESTROY` or `REVOKE` synchronously to finish, which any holder
  may do. A `DESTROY` whose budget pays for the owner itself behaves as the
  call does (`docs/teardown.md`): everything that can be done without the
  caller first, its own queue's records among that, then the last of it in
  one go, and the thread is gone.
- **The owner ends on a path that is one hold** (`THREAD_STOP`, `EXIT`, a
  fault, a domain's end, which stops 64 threads in one hold). The hold sets
  `dead`: one store a thread. `stop_thread` already takes the thread off
  whatever it waits on. Nothing else is done there. The reviewer is right
  that as first written this hold would have grown by up to 256 unlinks a
  thread. A request that was running in line, in steps, is left as a stopped
  thread's call is left today.
- **The owner is blocked in `ENTER`.** It is a waiter on the queue's
  notification. The kill wakes it directly, by the thread, as
  `destroy_object` wakes the waiters of a notification that goes (`cancel`
  with a wake), not by the badge, which another waiter could take. It runs,
  sees `dead`, ends the records, answers `GONE`.

**A dead queue that nobody ends** (its owner alive and never entering, its
capability kept) holds only what its budgets are charged for. Its parked
records stay on their lists, one a notification (P1), until then.

**Tests.** Each cause against each owner state, in the model test; a batch
whose request deletes the queue; one whose `REVOKE` reaches the queue's
memory; a `DESTROY` through the queue of the queue's budget, finished by a
synchronous `DESTROY`; `THREAD_STOP` of an owner with 256 records, asserting
the stopping hold does no unlink and the deleter's steps end one record each;
a domain's end with 64 such threads; loom: a kill against the owner going to
sleep in `ENTER`.

## 14. Revocation, teardown and faults

**Revocation.** A request names slots; the capability is looked up when the
request **starts**. A capability revoked before then gives `NO_CAPABILITY` or
`GONE`, as a call made at that moment would. After it starts:

- a stepped request holds what its call holds and checks what its call
  checks: `ALLOCATE` remembers the slot and the capability's id and answers
  `GONE` if it has left the slot; `REVOKE` goes on only while the slot still
  holds the same capability; `DESTROY` holds a reference to the budget;
- a parked `WAIT` is found on the notification's list of queue waiters by the
  id of the capability it was parked through (P6), unlinked, and completes
  `GONE`.

A revocation that makes a chain's member fail breaks the chain there.

**Teardown of the caller mid-flight.** The owner is ended between holds,
never within one: ending it is exclusive, and every request and step runs in
a section or a hold of its own, which is the argument `allocate.rs` makes
today ("seen at a step and never within one"). The queue then dies as in
section 13.

**Faults.**

- The kernel cannot fault on queue memory (5.1).
- A thread that faults in user mode stops and waits for its handler. Its
  queue is untouched: parked requests stay parked, stepped ones make no
  progress. If the handler ends the thread, the queue dies.
- A request cannot produce a fault. A bad argument is a status.
- Memory removed from another program by a queued `REVOKE` or `DESTROY` makes
  that program fault on its next touch, exactly as the calls do.

## 15. Locking

**The queue has no lock of its own.** What guards what:

| State | Touched by | Guard |
|---|---|---|
| counters, held request, chain word, tags, a record that is on no list | the owner thread in `ENTER` | none needed: one thread |
| the queue's pages | the owner thread in `ENTER` | a section, with `dead` read in it (5.2) |
| `dead`; the handle on the memory | set and released by a killer | the world lock, exclusive |
| a record on a list (11) | the owner; an event's path; a killer | the lock of the object whose list it is: a notification's, or a budget's |
| the ready word | the owner; an event's path | an atomic; ORed under the object's or the timer queue's lock |
| the queue's timer entry | the owner; the timer interrupt | the timer queue's lock |
| the queue's own notification | signalled in a section with no other IPC object lock held | its lock |

Ranks are today's (`docs/locking.md` section 5, `docs/ipc.md` 4.13): world,
table, one IPC object, thread, timer, run queue; the budget's lock is the
highest and nothing is taken under it. No new rank.

The owner reads a once-only record that an event marked ready without a
lock: the event's path wrote it under the object's lock, unlinked it, and
then ORed the ready word, which the owner's swap reads. A `MULTI` record
stays linked, so the owner takes the notification's lock to take its bits.

**Each request takes what its call takes**, in the mode its call uses: shared
for `ALLOCATE`, `CREATE` and `SPLIT` (`docs/locking.md` 3.9), exclusive for
the rest until they are converted. A hold is for one request or one step and
never spans two. A stretch of `ENTER` is therefore one section and at most
one hold, never nested.

**What the queue does not fix.** A spawn's twenty-odd requests are still
twenty-odd exclusive holds. *Recommended:* one request a hold, always; the
longest hold is the term the admission test carries. The remedy for exclusive
holds is to convert calls to shared, which is the paused locking plan's
business (decision 12a.5).

## 16. Hostile memory, denial of service

| Concern | Answer |
|---|---|
| The program rewrites a request while the kernel reads it | One copy, then checks on the copy (5.3). A test counts reads per entry. |
| The program lies about indices | Register arguments checked against the kernel's own counters; out of range, or a tail moved back, is `INVALID`. |
| The program corrupts the completion array | The kernel never reads it. |
| Another domain maps the queue's memory and forges requests | They run with the owner's authority when the owner enters. The library never shares the object. The same exposure as letting another write one's stack. |
| The memory is revoked or freed while the kernel uses it | Section 5.2: every access is in a section that saw the queue alive; the kill is exclusive. |
| A huge batch monopolises a core | Every request and step ends a stretch; the time is the caller's, charged and throttled with its reservation. |
| Many queued long operations exhaust kernel memory | Fixed at creation (section 9). |
| A batch of exclusive requests hammers the world lock | About as fast as a loop of calls can. Exclusive entry is fair and the bound per hold is unchanged. Each stretch adds one shared entry, which waits at most one exclusive hold. |
| Parked requests slow other parties' signals, interrupts and timers | One record a queue a notification, one timer entry a queue, none on a notification an interrupt signals (section 11). The bounds are in section 19 and are not "a constant", as the first revision claimed. |
| A flood of signals at a `MULTI` wait | Bits are ORed into the record; one signal of the queue's notification per collection. |
| Completion array full | Requests are not taken. The program stalls itself only. |
| Device memory as queue memory | Refused at creation. |
| Window abuse | Per core, interrupts masked, local invalidation only. |

## 17. Speculation

`docs/speculation.md` 4.1 and 4.2 require that every program-supplied value
that indexes a kernel table is clamped by a mask before use, in one helper
(what Linux documents as `array_index_nospec` [21]). The helper does not
exist yet (checked: nothing in `core/src` or `kernel/src`); it is stage Q0.

| Value | Treatment |
|---|---|
| operation code, into the table of operations | bounds check, then the clamp; unknown codes take a fixed `INVALID` path |
| position in the request or completion array | `counter & (n - 1)`, `n` from the kernel object |
| the page of the array, into the queue's frame table | derived from the masked position; clamped to `s + c` |
| slots named in arguments | the same clamped lookup the calls use |
| a record, found by cancel | by comparing tags over at most `f`; the tag is never an index |

Batching reduces exposure to the per-entry classes: one entry and one exit
for many operations. The barrier between trust groups is at a switch, which
the queue never causes. Timing: when a parked request completes is visible to
its owner as it is for a blocked call.

## 18. The IPC fast path, and `BIND` (review Q8)

The rule: **the fast path does not learn that queues exist.**

- `CALL` and `REPLY_RECEIVE` look at no queue state. Their conditions
  (`docs/ipc.md` 4.11) do not change.
- Completions are written only in `ENTER`. *Rejected:* on every return to
  user mode.
- A thread blocked inside `ENTER` is a waiter on a notification, not a
  receiver, and is never a handoff partner. A thread taking steps is running,
  so a `CALL` to it takes the general path.
- `RECEIVE` is not a request: a receive that completes later would need
  per-message kernel state, which `docs/ipc.md` 4.14 rules out.
- Queued `SEND` and `REPLY` (Q4) use the general path and never switch to the
  partner.
- The thread record gains the queue and `ENTER`'s handle. Nothing on the fast
  path reads them.
- A plain `SIGNAL` on a notification with no queue waiters is unchanged
  (section 11, step 1).

**`BIND`.** The reviewer is right: the first revision relied on a server
blocking in `RECEIVE` with the queue's notification bound, and `BIND` is
specified (`docs/ipc.md` 4.4 and 4.7) but not in `abi` 3.2 and in no stage.

- It is now stage **QB**, before Q3 (section 23): `BIND` as `docs/ipc.md`
  4.4 gives it. Since the queue signals its notification by an ordinary
  signal (section 11, step 3), a bound `RECEIVE` needs nothing from the queue:
  whatever wakes it for a doorbell wakes it for the badge. How a signal
  reaches a thread blocked on an endpoint with one IPC object lock at a time
  is `BIND`'s own design and belongs in `docs/ipc.md` 4.13 before QB starts;
  it is not designed here.
- **Without `BIND`** a single-threaded server blocked in `RECEIVE` with no
  deadline cannot learn that a parked request is ready. Until QB such a
  server either gives `RECEIVE` a deadline, or keeps its parked requests on a
  second thread. Stages Q1 and Q2 park nothing and do not need it.

## 19. Real-time bounds (review Q3)

The first revision said the queue "adds no row longer than the ones there"
and that an event "wakes at most one thread". The reviewer is right that
neither survived in-flight records as waiters and timer entries. This is
every row of `docs/realtime.md` section 7 ("Every long hold") with queues
present and the rules of section 11. That table describes built code and is
not edited by this note; the stage that builds each part edits its rows.

| Row of realtime.md section 7 | Today | With queues |
|---|---|---|
| `ALLOCATE`, one hold | a record; 16 pages zeroed with no lock | **unchanged.** Its state is in a record on the budget's list, not in `making[thread]` |
| `REVOKE`, one hold | 16 capabilities deleted or mappings touched, 512 pages | **the same 16 items.** A queue's use of memory under a capability counts as one mapping: the queue is killed (constant), at most 193 frames marked free, its owner woken if blocked in `ENTER`. A deleted capability to a notification compares its id against at most 64 thread waiters (as now) **and at most 64 queue records** |
| `MAP`, `MAP_INTO`, one hold | 512 pages | **unchanged** |
| `DELETE`, one hold | 16 mappings, 512 pages | as `REVOKE` for one capability. Deleting a queue's last capability: one store; then **one record ended a hold**, the caller preemptible between |
| A capability moved by a message | a splice of two records | **unchanged**; the queue's use record goes with the splice |
| A domain's end | 64 threads; 32 capabilities | **64 more stores** (each thread's queue marked dead). No record is ended in this hold |
| A step of freeing an ended domain | 16 mappings, 512 pages, ... | **or one record of a dead queue ended** in place of the mappings; then, with no record left, the queue's last step (at most 193 frames of its memory and 18 of its own marked free) |
| A `DESTROY` step | one of: a domain's end; a thread stopped; an allocation dropped; an object destroyed; ... | the same list, **plus: one record of a dead queue ended; a queue's last step.** A half-made allocation to drop is the first of the budget's list, not found by scanning 64 threads. A thread stopped: one more store |
| `DESTROY` of what pays for the caller | the last of it in one go | **unchanged**: the caller's own queue's records are ended in steps before the last part; the last part adds one store |
| Releasing a memory object of at most 512 pages | 513 frames | **unchanged**; a queue's memory is at most 192 pages |
| Releasing a larger object; a step of freeing | constant; 512 pages | **unchanged** |
| A notification going (`destroy_object`) | 64 wake-ups, found by scanning 64 threads | 64 thread waiters **and at most 64 queue records** readied with `GONE`, and for those up to 64 signals of their queues' notifications. If the notification is a queue's own, one more store |
| Closing an endpoint, a reply object going | 64 wake-ups | **unchanged**: no record waits on either |
| `SPLIT`, `CREATE`, `THREAD_CREATE`, `DOMAIN_CREATE` | a few pages zeroed | **unchanged.** New beside them: `QUEUE_CREATE`, exclusive: at most 192 frame numbers read from the object's tree, one use record linked, two counts checked. Its kernel pages (at most 18) are zeroed **with no lock**, as `ALLOCATE` zeroes |
| `DEVICE_MEMORY`, ports, `settle`, shootdown wait, the kernel log, `WRITE`, the screen | | **unchanged** |
| The IPC path: a signal | one message; 64 waiters | first hold **unchanged** (64 thread waiters). Then, only if queue records wait there: a section in which at most 64 records are readied in a second hold of the same lock, and at most 64 queues' notifications signalled, each its own hold. Every thread is on one list only, so in all **at most one entry a thread and one a queue: 128, where it was 64**. The section may first wait for one exclusive hold |
| A device interrupt's delivery | a line, a notification; 64 waiters | **unchanged: 64 entries.** No queue record waits on a notification that an interrupt signals (P8, decision 12i.3), so the delivery walks thread waiters only and enters no section. `INTERRUPT_BIND` gains one test and one count under the notification's lock |
| Deadlines falling due | 64 entries, one after another | **at most 64 entries a pass**, threads' first; a queue has one entry (P2), so 128 can be due; the rest are taken by the next timer interrupt, armed at once. A queue's entry costs one OR under the timer lock and one signal |
| Idle core finding nothing can run | 64 threads, 32 lines | **unchanged**: a thread blocked in `ENTER` is a notification's waiter with or without a deadline, which the check already understands |
| Boot and the end of the run | everything | **unchanged** |

New rows, for `ENTER` itself:

| Path | Lock | Bound |
|---|---|---|
| A section of `ENTER` | shared | at most 16 completions written and one request read: at most 3 window uses, 576 bytes copied |
| A request, a step | what its call takes | the row of its call |
| The cancel scan; the owner's scans of its own records (P1, P2, P5, ready records) | none | at most 256 words compared |
| A record ended | one notification's or budget's lock, or one exclusive hold | constant; a half-made `MAP`, 512 pages a step |
| A queue's last step | exclusive | at most 193 + 18 frames marked free, one use record unlinked, a refund |

**What follows.**

- **No hold grows**, so the term L of the admission test (`docs/realtime.md`
  section 8) does not grow. Each stretch of `ENTER` is one section and at
  most one hold of an existing row.
- **Two rows double in entries**, from 64 to 64 + 64: a signal, and
  deadlines falling due (and with the first a notification's destruction and
  a revoked capability to one). That is the price of letting each thread
  bring one record beside itself. It is paid only on notifications that queue
  records wait on. **An interrupt's delivery is not among them**: it stays at
  64 entries (P8; decision 12i.3 took the recommendation of question 3).
- **The stretch with interrupts masked** for those two rows is the 128 entries,
  not one hold: the signal path takes no interrupt between its holds today.
  Limits L4 has to make these walks resumable for threads alone (unlimited
  waiters); it then covers records too.
- **After L4** nothing is bounded by 64. The rules still hold a thread to one
  wait and one record an object, and every walk is a fixed number a hold.
- A band (driver) thread keeps stepped work out of its hot path or bounds it
  with `ENTER`'s deadline. Its latency-critical wait stays the synchronous
  `WAIT` or `RECEIVE`.
- The frame allocator is lock-free and not wait-free; that caveat applies to
  a queued `ALLOCATE` as to a called one.
- A reservation that runs out in the middle of an `ENTER` throttles the
  thread at a stretch boundary, holding nothing.

**Tests.** The counts of this table as host tests (entries walked a hold and
in all, with every thread waiting and every queue parked on one
notification); the latency test of `docs/realtime.md` section 7 with the low
thread driving a queue and 63 queues parked on the high thread's
notification.

## 20. Servers and drivers

**A driver's completion path** (a user-space virtio or NVMe driver):

1. It blocks in `WAIT` on its notification: interrupt badge, client doorbell
   badges, the queue's badge.
2. The device interrupts; the kernel signals the badge; the driver wakes.
3. It harvests the device's used ring and writes completions into its
   clients' rings. No kernel involvement.
4. One `ENTER`: `INTERRUPT_ACK`, a `SIGNAL` for each client whose wake flag
   was set, perhaps a `TIMEOUT` for its watchdog; `wait` 0. With eight
   clients to wake that is one trap in place of nine.
5. Back to 1.

This needs only an in-line queue until the `TIMEOUT` (Q3). Session setup and
close (map, derive three capabilities, give them; later revoke three) become
one chain each.

**A server that calls onward** parks the client's reply object, sends the
onward request on a ring, and later replies; from Q4, batched replies.

**A supervisor** submits `DESTROY` for a sandbox without `LINK` and keeps
serving, in the loop of section 10.

**The `user` library** offers three layers: the synchronous functions it has
now (unchanged); a batch builder (`Batch::new().create(..).derive(..)
.submit()`) that takes destination slots from the library's slot allocator
(`user/src/slots.rs`), writes the requests, enters and checks the
completions; and, for runtimes, the raw queue with tags. The second is how
`spawn` gets rewritten.

## 21. Migration and versioning

- **A feature bit**, `feature::QUEUE` (256, the next free after `WALL_CLOCK`),
  in `VERSION`; a minor version of the ABI for each stage that adds requests.
  `QUEUE_CREATE` takes the layout version (1) in its geometry word.
- **Stable interface:** the `user` library (decision 12a.2). Operation codes
  may change with the kernel.
- **Reserved fields must be zero and unknown flags and codes answer
  `INVALID`.**
- **What moves first:** the spawn sequence (Q1).
- **What stays synchronous for good:** `CALL`, `REPLY_RECEIVE`, `RECEIVE`,
  `EXIT`, `THREAD_EXIT`, `VERSION`, `CLOCK`, `WRITE`, `ENTER`,
  `QUEUE_CREATE`, the entropy and time calls.
- **What stays synchronous as well as queued:** everything else (decision
  12c.5). Inside the kernel there is one implementation: from Q2 the
  synchronous stepped calls and the stepped requests are the same step
  functions over the same record type, kept in the thread or in the queue.
  Whether synchronous `ALLOCATE`, `DESTROY` and `REVOKE` go is decided at Q5.

## 22. Testing

Tests particular to one review item are listed with it (5.2, 11, 13, 19).
The rest:

- **Against a model** (proptest, in the manner of `set_shared_calls(false)`):
  any batch, entered in any number of slices with any `wait`, deadlines and
  `f`, must leave the same capability tables, objects, budgets and
  per-request statuses as the same operations made as synchronous calls in
  an order the queue's rules allow. Random cancels, revocations of slots that
  requests name, every cause of death, mixed in; afterwards budgets return to
  their starting counts and `check_waits` holds. The invariant
  `uncollected + reserved ≤ entries` is asserted after every stretch.
- **Liveness** (review Q6): `ENTER` with nothing in flight, `wait` 1 and
  deadline `NEVER` returns; a stepped request on a queue with `f` = 0 runs in
  line and a parked one completes `FULL`; a `MULTI` wait with the completion
  array one short of full writes no `MORE` completion and loses no bit;
  `CANCEL_ALL` over 256 parked records, and a flush of 256 ready ones, each
  counted in stretches; a chain waiting on a parked `WAIT` is released by
  `CANCEL`.
- **Loom**, beside those of 5.2, 11 and 13: cancel against the event (exactly
  one completes the request); a `DESTROY` on another core against a stepped
  `ALLOCATE` in a record (the existing model, moved to the budget's list).
- **Hostile memory:** the fake machine's `with_window` gains a hook that
  rewrites the page between reads; a test asserts each request is read once.
  Miri over the copy routines.
- **Fuzz** (nightly): arbitrary bytes as request pages and arbitrary
  registers to `ENTER`, asserting no panic, no leaked frame, no window on a
  free frame, no capability the model does not predict; a second target
  interleaves two threads' queues with teardown.
- **In the matrix** (on the hosted runners, as everything is): spawn through
  a batch, with traps counted before and after; a `DESTROY` in flight while
  the same thread answers calls; exhaustion.
- **Measured before anything is claimed:** one window use and one section, on
  both architectures; `ENTER` with 1, 8 and 64 `NOP`s against as many null
  calls; spawn time, on release kernels.

## 23. Build plan

Sizes are lines of Rust, *estimates*: kernel and `core` code, then tests
after the plus sign. For scale, as built: `allocate.rs` 540, `mapping.rs`
855, `revoke.rs` 171, `teardown.rs` 671, `records.rs` 465, `ipc.rs` 726,
`loom_tests.rs` 3 748. Each stage ends with the matrix passing on the hosted
runners and leaves programs that make no queue behaving as before. None
starts until this note is accepted.

| Stage | What | Needs | Size |
|---|---|---|---|
| Q0 | What is left of it: `status::CANCELLED`; the index-clamp helper of `docs/speculation.md`. (Caller-chosen slots, ABI 2.0, and owning handles are **built**.) | nothing | 80 + 120 |
| Q1 | **The in-line queue.** `core/src/batch.rs`; the object and its use record; `QUEUE_CREATE` (only `f` = 0); `ENTER` with sections and window slot 1 (5.2); copy-then-validate; every operation of the first three rows of 6.2, the long ones in line, in steps, through `Thread::work`; `LINK` (no chain can wait yet), `QUIET`; death by every cause, with no records to end; `abi::batch`; the `user` batch builder; `spawn` through it; the measurements | Q0 | 900 + 1 000; `abi` 120; `user` 350 |
| Q2 | **Records and stepped requests.** The record type, measured (section 9); `Work` and `Making` moved into it, for threads and queues alike; the budget's two lists in place of the scans of threads; `ALLOCATE`, `DESTROY`, `REVOKE`, `MAP`, `MAP_INTO`, `DELETE` and the freeing steps interleaved; the waiting chain; `CANCEL` and `CANCEL_ALL`; request deadlines checked at steps; ending records in steps (13) | Q1. No longer waits for limits L2, which is built: the stepped calls exist in the thread form, and moving them is this stage's largest part | 1 400 + 1 300 |
| QB | `BIND`, as `docs/ipc.md` 4.4, after its lock protocol is written into `docs/ipc.md` 4.13 | independent of Q1 and Q2 | 250 + 350 |
| Q3 | **Parked requests.** The second waiter list of a notification and the signal's steps 2 and 3; rules P1 to P5; the queue's timer entry; blocking in `ENTER`; `WAIT`, `MULTI`, `TIMEOUT` | Q2; limits L4 with the paragraph added to `docs/limits.md` section 6 by this revision (waiter and timer entries of two kinds); QB for servers that block in `RECEIVE` | 700 + 900 |
| Q4 | `WIDE` entries; queued `SEND` (deadline 0) and `REPLY` with capabilities; a domain's stepped end | Q3; limits L6 | 400 + 400 |
| Q5 | Measure on real machines. Only then decide: completions from any core, steps while blocked, several requests a stretch, whether synchronous `ALLOCATE`, `DESTROY` and `REVOKE` go | Q3 | none planned |

Total to Q3 with QB: about 3 330 lines of kernel and 3 670 of tests, against
2 000 and 1 800 in the first revision. The growth is Q2 (the stepped calls
now exist and must be moved, and five of them, not three) and the tests the
review asked for.

Q1 is useful alone (spawn, driver wake-ups) and is the cheap measurement of
the window and the section. If the cost is not what the estimate says, the
place to change is 5.1, before Q2.

## 24. Sources

Sources 1 to 21 were checked on the web on 2026-12-15 for the first revision
(pages or search summaries, not specifications or papers in full, unless
said). For this revision, 2026-12-16: [1] and [2] were fetched again and the
statements quoted from them in sections 3, 6.3, 9 and 12 confirmed; 22 to 25
are new. The others were not re-checked, by the reviewer or here.

1. `io_uring(7)`: <https://man7.org/linux/man-pages/man7/io_uring.7.html>.
2. `io_uring_enter(2)`: <https://man7.org/linux/man-pages/man2/io_uring_enter.2.html>.
3. Google Security Blog, "Learnings from kCTF VRP's 42 Linux kernel
   exploits", 2023-06:
   <https://security.googleblog.com/2023/06/learnings-from-kctf-vrps-42-linux.html>.
   Read through secondary copies (oss-security, a Black Hat 2023 deck); they
   agree on 60% and on the three places it was turned off, and differ on the
   period the 60% covers.
4. seL4 MCS: <https://docs.sel4.systems/Tutorials/mcs.html>,
   <https://docs.sel4.systems/releases/sel4/10.1.1-mcs.html>.
5. "An Evaluation of Coarse-Grained Locking for Multicore Microkernels":
   <https://arxiv.org/pdf/1609.08372> (preemption points and re-execution of
   the call).
6. seL4, "Known caveats":
   <https://opensecura.googlesource.com/3p/sel4/sel4/+/cbd9ee10388f6ac3447c268cfc68fa3a6a02db3c/CAVEATS-generic.md>
   (a mirror, of unknown age).
7. `zx_object_wait_async`: <https://fuchsia.dev/reference/syscalls/object_wait_async>.
8. `zx_port_wait`: <https://fuchsia.dev/reference/syscalls/port_wait>.
9. Fuchsia RFC-0196, FIDL large messages:
   <https://fuchsia.dev/docs/contribute/governance/rfcs/0196_fidl_large_messages>.
10. Microsoft, `ioringapi.h`:
    <https://learn.microsoft.com/en-us/windows/win32/api/ioringapi/>
    (`CreateIoRing`, `SubmitIoRing`, `BuildIoRingReadFile`).
11. Yarden Shafir, "I/O Rings – When One I/O Operation is Not Enough":
    <https://windows-internals.com/i-o-rings-when-one-i-o-operation-is-not-enough/>
    (third party, from reverse engineering, of the first version).
12. NVMe entry sizes, doorbells and the phase bit: <https://wiki.osdev.org/NVMe>
    and SPDK's notes
    <https://src.rcs.uwaterloo.ca/source/raw/spdk/doc/nvme_spec.md>. Secondary;
    the NVM Express specification itself was not read.
13. Microsoft, `NVME_CDW11_FEATURE_NUMBER_OF_QUEUES`:
    <https://learn.microsoft.com/en-us/windows/win32/api/nvme/ns-nvme-nvme_cdw11_feature_number_of_queues>.
14. linux-nvme list, 2025-09, on the largest queue size:
    <https://lists.infradead.org/pipermail/linux-nvme/2025-September/058530.html>.
15. Redox `io_uring` module documentation:
    <https://doc.redox-os.org/io_uring/syscall/io_uring/index.html>.
16. NLnet, "Redox OS ring buffer" project:
    <https://nlnet.nl/project/RedoxOS-ringbuffer/>.
17. Soares and Stumm, "FlexSC: Flexible System Call Scheduling with
    Exception-Less System Calls", OSDI 2010:
    <https://usenix.org/conference/osdi10/flexsc-flexible-system-call-scheduling-exception-less-system-calls>
    (abstract and slides).
18. Clements et al., "The Scalable Commutativity Rule", as cited in the
    review's source 1.
19. Linux kernel list: "io_uring/uring_cmd: add missing READ_ONCE() on shared
    memory read", 2025-01,
    <https://lkml.iu.edu/hypermail/linux/kernel/2501.2/07902.html>; "scsi:
    bsg: read io_uring command fields once", 2026-05,
    <https://lkml.iu.edu/2605.3/06364.html>.
20. Sewell et al., C/C++11 mappings to processors:
    <https://www.cl.cam.ac.uk/~pes20/cpp/cpp0xmappings.html>; Rust
    `core::sync::atomic::fence`:
    <https://doc.rust-lang.org/core/sync/atomic/fn.fence.html>.
21. Linux, "Speculation" (`array_index_nospec`):
    <https://docs.kernel.org/staging/speculation.html>.
22. Linux, `arch/arm64/include/asm/barrier.h`:
    <https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/include/asm/barrier.h>
    (`__smp_wmb()` is `dmb(ishst)`, `__smp_rmb()` `dmb(ishld)`, `__smp_mb()`
    `dmb(ish)`; `__smp_store_release` uses `stlr`, `__smp_load_acquire`
    `ldar`). Fetched 2026-12-16.
23. A64 `DMB`, a mirror of Arm's instruction pages:
    <https://www.scs.stanford.edu/~zyedidia/arm64/dmb.html> (`ISHST`: Inner
    Shareable, writes before and after the barrier). From a search summary;
    Arm's own page would not load and the Arm ARM was not read.
24. Linux, "Circular Buffers":
    <https://www.kernel.org/doc/html/latest/core-api/circular-buffers.html>
    (the item is written, then the index published with a release store; the
    consumer loads the index with an acquire load before reading the item).
    Fetched 2026-12-16. `memory-barriers.txt`, same site: a write barrier
    orders the stores before it ahead of those after it.
25. `SFENCE`, a copy of the Intel manual's instruction page:
    <https://www.felixcloutier.com/x86/sfence> ("every store prior to SFENCE
    is globally visible" before any store after it). Fetched 2026-12-16; it
    does not itself name non-temporal stores, only weakly ordered memory
    types.

Not verified, and marked so where used: that io_uring's rings are allocated
by the kernel ([1] says only that they are mapped with `mmap` from the ring's
descriptor); that FlexSC runs the batched calls on kernel threads on other
cores; that NVMe's queue count is meant for a pair a core; that seL4 has no
batched interface; that FIDL's dispatchers wait on ports; whether Windows
maps either queue read-only for the program; NVMe's largest queue size, and
anything else from the NVMe specification itself; whether Redox's rings are
in its mainline kernel; the instructions Rust emits for release and acquire
on AArch64; the x86 store ordering rule as the Intel manual words it; the Arm
ARM's own wording for `DMB`; what an IBPB, a VERW, one use of the window or
one section costs in nanoseconds.

## 25. Decisions already taken

The first revision ended with five questions. The owner decided them
(`docs/review-2026-12-15.md` 12c, 2026-12-15), decided two more after the
review (12g, 2026-12-16), and decided the three questions of this revision
(12i, 2026-12-16). They are the frame of this note, not open.

| Decision | Where it is in this note |
|---|---|
| 12c.1 Program-owned memory, through the window, one copy, no pointers followed, nothing read back | 4, 5.1; the review asked that the rule carry Q1's wording, and it does |
| 12c.2 Completions written only by the owner thread inside `ENTER`; any core posting is revisited at Q5 | 7, 8, 5.4 |
| 12c.3 Stepped work only inside `ENTER`; while blocked is a later candidate; kernel workers ruled out | 10 |
| 12c.4 One queue a thread, entered only by its maker | 4 |
| 12c.5 All existing calls stay; synchronous `ALLOCATE`, `DESTROY`, `REVOKE` decided at Q5 | 21 |
| 12g.1 Fix Q1 to Q12 in the text, have it re-read, then accept the whole note | 26, 27, 29 |
| 12g.2 One parked request a queue on any one notification; fixed-size walks; a queue's own notification wakes threads only | 11, 19 |
| 12i.1 Cancel in the flags of `ENTER` only | 8, 12 |
| 12i.2 The head stops at a waiting chain; looked at again at Q5 | 6.3 |
| 12i.3 No parked request on a notification an interrupt signals; `INTERRUPT_BIND` refused for one with parked requests; interrupt delivery stays at 64 | 11 (P8), 19 |

## 26. Answers to the review, item by item

| Item | Reviewer right? | What changed |
|---|---|---|
| **Q1** pages freed under the window | **Yes.** | Every access and the liveness test are in one section of the world lock's shared mark; the kill is exclusive; the queue holds a counted handle on the memory. Rules A1 to A3 and a proof, 5.2. "With nothing held" is gone. The reviewer's "the caller's table lock today" is **not** taken: the shared mark is right today and after L3, so there is one argument, not two. |
| **Q2** where a chain waits | **Yes.** | The head stops at a waiting chain; one word is kept; nothing is copied; said plainly that such a chain stops the queue (6.3). "Only its chain" is gone from section 10's table. |
| **Q3** work pushed onto others | **Yes**, including the scans. | Rules P1 to P7 (11), and P8 since decision 12i.3; lists in place of scans; every row recomputed (19). **One point where the reviewer's change is not enough:** even with the rules, rows go from 64 to 128 entries (three as revised; two, a signal and deadlines falling due, since decision 12i.3 and P8 took interrupt delivery out), which the note now says instead of claiming "no row longer". |
| **Q4** two IPC object locks; chains of signals | **Yes.** | The first lock is dropped before the second; the signal is on the zero to non-zero edge; a queue's notification has no queue waiters (P4), so the chain is one deep. The gap between the two locks is covered by a section, which the review did not ask for but the fix needs. |
| **Q5** death | **Yes**, all three cases. | Dead is a constant-time mark; records are ended in steps by a named party; self-kill, one-hold paths and a blocked owner each specified (13). |
| **Q6** liveness | **Yes**, all four. | 1: `ENTER` returns when nothing is in flight and nothing can be taken (8). 2: `f` = 0 is the in-line queue; a parked request there completes `FULL` (6.2). The reviewer proposed a status for stepped requests too; running them in line is better, because it makes stage Q1 able to carry a whole spawn. 3: a `MORE` completion needs a place beyond every reservation (9). 4: 16 completions and one cancel a stretch (8, 12). |
| **Q7** stale against the tree | **Yes**, every point. | Q0 reduced to what is left; Q2 re-planned to move the built stepped calls; `DELETE`, `MAP`, `MAP_INTO` decided when taken; L1's pages; the kernel-made thread acknowledged and used; the no-direct-map rule cited as amended. Also updated beyond the review's list: ABI 3.2, the entropy and time calls, decision 12f.3's write primitive, the `records.rs` rings. |
| **Q8** `BIND` | **Yes.** | Stage QB, before Q3; and what a server does without it (18). |
| **Q9** Arm barrier | **Yes.** | `dmb ishst` goes between the entry's stores and the tail's. Checked against Linux's arm64 barriers and its circular-buffer guide [22][24]. `sfence` for non-temporal stores and "a header page is a new layout version" added (5.4). |
| **Q10** L4 and records | **Yes.** | One paragraph added to `docs/limits.md` section 6. |
| **Q11** record size | **Yes.** | "About 128 bytes" withdrawn. The size is measured by a host test in Q2's first commit and the charge is a function in `abi`, in pages; nothing about it is fixed at Q1 (9). |
| **Q12** small things | **Yes**, each; one answered differently. | `QUEUE_CREATE` twice: `OCCUPIED`; after death: allowed. `WIDE` reserved for completions. A tail that moves back: **refused** (the review allowed either). Rust names: `batch`, `BatchQueue`. A charged, unstepped `ALLOCATE`: found by the budget's list. |

Where the reviewer was wrong: nowhere on the facts. Every claim checked
against the code and the notes stands. The review's section 2.1 ("citations
of other notes are accurate") is also still true, with the stale ones of Q7
now updated. Two of its proposed changes were not taken as written, for the
reasons in the rows for Q1 and Q6.

## 27. Review log

| When | Who | What |
|---|---|---|
| 2026-12-15 | the author | First revision committed, `70d6993`, 03:41 -0500. |
| 2026-12-15 | the owner | Decided the note's five questions (`docs/review-2026-12-15.md` 12c). |
| 2026-12-15 | an independent reviewer (`docs/review-entropy-and-queue.md` part 2) | Hostile read. Six must-change items (Q1 to Q6), six should-change (Q7 to Q12). "Not accepted as it stands." The 21 outside sources were not checked. |
| 2026-12-16 | the owner | Decided to fix all twelve in the text, have it re-read, then accept the whole (12g.1); and the rule for parked requests (12g.2). |
| 2026-12-16 | the author of this revision (an agent, not the first author's session; it had the review and the code, not the first revision's reasoning) | This revision. Then a second pass over it as a hostile reader; what that found is below. |
| 2026-12-16 | the owner | Decided the revision's three questions as recommended (`docs/review-2026-12-15.md` 12i): cancel in `ENTER`'s flags only; the head stops at a waiting chain; no parked request on a notification an interrupt signals. |
| 2026-12-16 | an editor (an agent; a mechanical edit, not a read) | Decision 12i.3 written in as rule P8 (11), the interrupt row put back to 64 (19), questions 1 to 3 marked decided (28). |

**What the second pass objected to, and what was done.**

1. *"A chain stops the queue, and cancel is a request: a stalled queue cannot
   be cancelled."* Cancel moved to `ENTER`'s registers (12).
2. *"The signal's step 3 touches a queue and a notification with nothing
   held; both can be freed."* The section was added to steps 2 to 4 (11).
3. *"A blocked owner woken by the badge can have the badge taken by another
   waiter and sleep on a dead queue."* The kill wakes the thread directly
   (13).
4. *"Queues sharing one notification make a signal quadratic."* P3: a
   notification is one queue's own at most (11).
5. *"256 `DESTROY` requests of one budget make the budget's last step walk
   256 records a thread."* P5 (11).
6. *"A request copied and then found to need a record would be read twice."*
   The held slot (5.3).
7. *"Stage Q1 could not spawn: `ALLOCATE` was not in it."* Long operations
   run in line, in steps, on a queue without records (6.2).
8. *"Marking dead does not say when the memory is released, and a domain's
   end could free 64 queues' pages in one hold."* The memory is released in
   the kill only for cause (2); otherwise in the last step (13).
9. *"'No row longer' is still not literally true."* Section 19 says which
   rows double and why; question 3.

**Still open after the second pass** (not fixed, stated so that the next
reader starts here):

- The signal's stack of at most 64 noted queues, and "64 a hold", are
  today's table sizes. After L4 they need a real number and a resumable walk;
  that design is L4's and is only constrained here.
- A section entered from an interrupt's delivery is new for this kernel. The
  argument that it cannot nest (11) is by reading, not by a model.
- `BIND`'s lock protocol is not written anywhere.
- All sizes and all nanoseconds are estimates.
- This pass was made by the reviser. It is not the independent re-read that
  decision 12g.1 and `CONTRIBUTING.md` ask for.

## 28. Questions for the owner

Three were asked by the second revision, each with a recommendation. **All
three are decided** (`docs/review-2026-12-15.md` 12i, 2026-12-16): the
recommendation was taken each time. They are kept here for the record.

1. **Cancel in `ENTER`'s registers.** This revision moved cancel out of the
   request array, which the first revision and the review did not have.
   (a) As revised: `CANCEL` and `CANCEL_ALL` are flags of `ENTER`.
   (b) Keep `CANCEL` as a request as well, for use inside batches, accepting
   that it cannot reach a queue stalled behind a chain.
   (c) Keep it only as a request, and refuse `LINK` on anything that can be
   stepped or parked, so that no chain ever waits.
   **Recommend (a).** One way to cancel, and it always works. (c) would
   forbid the spawn chain (`ALLOCATE` then `MAP`).
   **Decided: (a)** (12i.1). Cancel is in the flags of `ENTER` only.

2. **A waiting chain stops the queue.**
   (a) As revised: the head stops; one word of state.
   (b) Copy a waiting chain's later members into records: other requests
   overtake the chain; each record grows by 64 bytes and a chain of `k` needs
   `k` records.
   **Recommend (a) through Q3, and look again at Q5** with real programs. A
   program avoids the stall by leaving `LINK` off long operations.
   **Decided: (a)** (12i.2), to be looked at again after measuring at Q5.

3. **Queue records on a notification that interrupts signal.** With the
   rules of section 11 an interrupt's delivery can cost up to 128 entries
   where it costs 64 today, on whatever thread was running.
   (a) Accept: the thread waiters are woken first and unchanged; the rest is
   bounded and only on notifications that queues wait on.
   (b) Refuse to park a `WAIT` on a notification that an interrupt line is
   bound to (`INVALID`), and refuse `INTERRUPT_BIND` to one that has parked
   requests. A driver then waits for its interrupt synchronously, which
   section 19 already recommends for latency.
   **Recommend (b).** It keeps the interrupt row exactly as it is for the
   price of two more checks beside P4's, and takes nothing a driver should
   want.
   **Decided: (b)** (12i.3). It is rule P8 of section 11, and the interrupt
   row of section 19 is back at 64 entries.

## 29. Ready for acceptance?

**Not yet, and not by this revision's author.**

- What is done: all twelve review items are answered in the text, with
  mechanism, invariants, bounds and tests; the stale statements are brought
  to the tree at ABI 3.2; the stages are re-planned.
- What decision 12g.1 still requires: **a re-read by someone who did not
  write this revision**, at least of sections 5.2, 6.3, 8, 11, 13 and 19. The
  second pass recorded in section 27 was the reviser's own and does not
  count under `CONTRIBUTING.md`. The open points listed there are where that
  reader should push first.
- The calendar day has passed (first committed 2026-12-15).
- Recommendation: after that re-read, **accept the whole note**, as the owner
  decided. Questions 1 to 3 are answered (12i) and question 3's answer is in
  section 11 as P8. If the re-read finds a
  fault in section 11, accept sections 1 to 10 and 12 to 18 with stages Q0 to
  Q2, which do not park anything, and hold Q3.
- Left open by design, not blocking: `BIND`'s lock protocol (before QB); the
  record's measured size (first commit of Q2); L4's resumable walks (before
  Q3); every cost in nanoseconds (Q1).
