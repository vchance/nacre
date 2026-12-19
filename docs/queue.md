# The kernel queue: batched, completion-based kernel operations

Status: **accepted**, 2026-12-18. Second revision, 2026-12-16. Nothing here is built. First
committed 2026-12-15 (`70d6993`). This revision answers the independent review
(`docs/review-entropy-and-queue.md` part 2, items Q1 to Q12) under the owner's
decisions in `docs/review-2026-12-15.md` sections 12a (item 3), 12c, 12g and
12i.
The owner accepted this note on 2026-12-18. Nothing here is built by that
acceptance. A reader who did not write this revision read it on 2026-12-16
and changed sections 4, 5, 7 to 9, 11, 13, 15, 16, 18 and 19; what it found is
in section 27, its questions in section 28 and its verdict in section 29.
The owner decided those questions (12j) and asked for one more read, of the
text that read had written. It was made on 2026-12-16 by a second reader and
changed sections 5.2, 6.2, 7, 8, 11 to 13, 15, 16, 18.1, 19 and 21; it is the
last part of section 27, questions 7 to 9 of section 28, and the verdict now
in section 29.

Where to look: section 26 lists each review item, whether the reviewer was
right, and where the answer is. Section 27 is the review log. Section 28 has
the questions for the owner: six decided (12i, 12j) and three open, from the
second read of 2026-12-16.

Numbers marked *estimate* are derived, not measured. Facts about other systems
carry a source in section 24 or **(unverified)**. Statements about this
kernel's code were checked against `master` at `220bcc6` (ABI 3.2), and those
of sections 5.2, 8, 11, 13, 16 and 19 again at `4a2aa73` (ABI 3.3, with the
DMA calls) by the second read.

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
  queue on any one notification, at most 64 queue records on one notification
  whoever's they are (P9), one timer entry a queue, and a queue's own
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
| completion entries fewer than twice `f` | `INVALID` (section 9: a `MULTI` wait needs places beyond the reservations) |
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
thread answers `NOT_PERMITTED` (decision 12c.4). The owner is kept as the
thread's slot and generation (`ThreadId`), so a later thread in the same slot
is not the owner.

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
given and the kernel's completion tail. Each test is made on **wrapping
differences**, never on the counters themselves, which wrap after 2^32
entries: `tail - last_tail <= tail - head <= n` for requests, and
`head - last_head <= completion_tail - last_head` for completions, in 32-bit
unsigned arithmetic. Every difference the kernel keeps is at most 16 384.
Anything else answers `INVALID` and changes nothing. **A tail that moves
back is refused**: withdrawing requests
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
invalidation. A section is a sequentially consistent store and load to
enter, and a store to leave (`WorldLock::announce`; the fence in that
function is compiled only for loom). On x86-64 the store is a locked
exchange; on AArch64 it is `stlr` then `ldar` [20], and that this pair is
not reordered is what the world lock already rests on on Arm **(unverified
against the Arm ARM; [20] says only that they "appear to be strong
enough")**. Tens of nanoseconds each *(estimate; measured at stage Q1 before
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

- **A4** (added by the read of 2026-12-16). Every read or write of the
  queue's **kernel object** by its owner (counters, tags, records, the held
  request, the frame numbers) is inside a section or a hold of the world
  lock in which the owner has found the queue by its id and generation and
  read `dead`. A live queue's object is freed, and a record of it ended by
  anyone but the owner, only under the exclusive mode and only after `dead`
  is set. The one stretch of work outside both is the one the kernel already
  has: an `ALLOCATE` zeroing its chunk, which touches frames only its core
  can reach and which a destroyer waits out (`allocate.rs`, "the `DESTROY`
  waits").

  Made exact by the second read of 2026-12-16, three points. **Found** means
  three tests, not two: the place holds a queue, of that generation, **whose
  owner is this thread** (slot and generation, section 4). Generations are
  32 bits from one counter and come round after 2^32 objects have been made
  (`core/src/object.rs`, "until 2^32 have been made"), which a program can
  bring about (*estimate*: 72 minutes at a microsecond an object) while it
  keeps its own thread from running between two stretches; the owner test is what makes a place that then
  holds another thread's queue answer `GONE` and not be entered. **Ended**
  means the record is given back to the queue. Another party may *mark* a
  live queue's record, and take from it what belongs to the object whose
  list it is on, under that object's lock: a signal takes bits into it and
  readies it (in a section, so at the same time as the owner's own
  section: section 15 says which words that makes atomic); a notification
  that goes readies it with `GONE`, and a `DESTROY` of a budget takes its
  half-made frames, both in exclusive holds. None of them frees the record
  or touches anything else of the queue but the ready word. And **the
  frames so far** of a stepped `ALLOCATE`, which the call as built takes
  out of `making` under that lock alone, with no section
  (`allocate.rs`, step 1, "under that lock alone"), are for a record taken
  out inside the stretch's section: the record is the queue's memory.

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

**What `ENTER` keeps: an id, not a count** (changed by the read of
2026-12-16; question 4 of section 28). The second revision had `ENTER` keep
a counted handle on the queue in the thread until it returned. That does not
fit the kernel as built, in three ways. `destroy_object` ends with the
assertion "a destroyed object is still referred to": a `DESTROY` of the
queue's budget must free the queue, and a count held by a thread that is
preempted, throttled or stopped between stretches would either trip it or
make the `DESTROY` wait on another party's CPU time, which no teardown here
does. A thread stopped inside `ENTER` would have to release the count in the
stopping hold, and if it was the last reference that hold would free a queue
(up to 18 frames a thread, 64 threads at a domain's end) or free one with
records still on other objects' lists. And the count did not make the
owner's lock-free scans safe against a party ending records on another core.

So: `ENTER` looks the capability up once, in its first section, and the
thread keeps the queue's `ObjectId` (weak, with its generation,
`docs/locking.md` 3.8b). Each later section or hold finds the object by that
id (one load more) and reads `dead`: rule A4. An id whose object has gone
finds nothing and `ENTER` answers `GONE`. (That note says a look-up through
a weak id with no count behind it is unsafe against a concurrent last
release. Here the last release of a queue is exclusive and the look-up is
in a section or a hold, so the two do not overlap; and a look-up of an id
whose place is being filled again by a shared `CREATE` is the case
`loom_a_stale_id_finds_nothing_while_its_place_is_filled_again` already
checks.)

The thread record holds two ids, not one (second read): the queue the
thread **owns**, written by `QUEUE_CREATE` and cleared by the kill, which
is what `QUEUE_CREATE` tests for `OCCUPIED` and what a stopping hold marks
dead (its one store, section 13); and the queue it is **inside**, written
by `ENTER`'s first stretch. They differ when the owner enters a dead queue
to end its records after making another. Both are looked up with the three
tests of A4. Deleting the capability during
`ENTER` does not free the object under the owner because the deletion is
itself the death of section 13: the capability stays *being deleted*, and
keeps its reference, until the records are ended.

**Tests.** Loom: a kill on another core (each of the four rows) against a
completion write and against a request read, and against the owner's scan of
its tags (A4: the model's queue object panics if read after it is freed or
while another party ends one of its records); the model's `with_window` panics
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
stores need nothing is **(unverified against the Intel manual; standard)**;
[20] gives the same mapping (a plain `MOV` for a release store and for an
acquire load on x86, `STLR` and `LDAR` on AArch64; fetched again by the
reader, 2026-12-16).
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
| Not in this plan, and synchronous until a later note says otherwise (second read: the table did not say): `DEVICE_MEMORY`, `INTERRUPT_CREATE`, `PORTS_CREATE`, `INTERRUPT_BIND`, and the PCI and DMA calls of ABI 3.3 (48 to 55). An unknown code completes `INVALID`, so nothing is promised by leaving them out | | |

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

`TIMEOUT` takes its instant in `a5`, where every other request has its
deadline, and completes **`OK`** when the instant has passed: the time
coming is what was asked for, so a chain may begin with one. Cancelled, it
completes `CANCELLED`. (Second read: no status was given. Question 9 of
section 28; io_uring's timeout completes with an error code when it
expires, which would break every chain behind it here **(unverified by this
read: from memory of [2], not fetched)**.)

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

The kernel writes all 32 bytes of every completion, the reserved field and
unused result words as zero, from values it holds in registers or in the
record: nothing of the kernel's stack or of another request reaches the
array.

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
| `CANCELLED` (new; named in `docs/ipc.md` 4.4, absent from `abi` 3.3) | not run because an earlier request in the chain failed; or stopped by a cancel |
| `FULL` | a parked request on a queue with `f` = 0; a `WAIT` on a notification, or a `DESTROY` of a budget, that already has 64 queue records on its list (P9, section 11) |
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

Each piece of work is inside a hold of the world lock: the hold its call
takes, or, for parking a request (a) and for taking a parked record off its
notification (b), a section of its own, with the object's lock inside it.
None touches the queue's kernel object outside one (A4, section 5.2). So a
stretch is one section and then at most one hold or one more section.

One request's call takes no hold of the world lock at all as built: an
in-line `SIGNAL` holds its caller's table and nothing else (`Held::Fast`),
and enters a section only if it finds queue waiters (section 11). So that A4
holds for it, and for a request whose hold frees the queue (section 13, "the
queue kills itself"): **the copy of a request that is run in line, and its
status and result words until the next stretch's section writes them, are
kept in the thread**, beside `Thread::work`, never in the queue's object.
The count `reserved` (section 9) is raised in the section that copies the
request. (Second read.)

Between the section of step 1 and the hold of step 2 nothing is held, so a
kill can come there. The request copied in step 1 was taken from a live
queue; one run in line may still run (it is a call the program asked for,
made with the capabilities it has now), one that needs a record does not,
because taking the record is a touch of the object and finds `dead`. Either
way no completion is written.

A request **may be taken** when the tail is ahead of the head, no request is
held, none is running in line, no chain is waiting at the head, and a
completion place is free (section 9).

**The first stretch** also does the checks: the capability, the owner, the
indices, the flags; it notes the queue's id in the thread (5.2); it marks
records for `CANCEL`.

**When it returns.** After a stretch, with nothing left to write:

| Condition | `ENTER` |
|---|---|
| completions between the caller's head and the tail ≥ `wait` | returns `OK` |
| deadline is 0, and step 2 found only (d) or nothing | returns `OK` |
| **nothing is in flight, nothing is held or running in line, and no request may be taken** | returns `OK`, whatever `wait` says (review Q6.1) |
| **a `MULTI` record holds bits that cannot be written** (no place beyond the reservations, section 9), and step 2 found nothing | returns `OK`, whatever `wait` says: only the program, by collecting, can make the place. (Second read: otherwise a `wait` above `entries - reserved` with no deadline sleeps through every event of a `MULTI` wait, waking for each and writing none. It harmed only the owner. A once-only record's completion always has its reserved place and is not affected) |
| the deadline has passed | returns `TIMED_OUT` |
| step 2 found nothing and something is parked | **blocks**: a `WAIT` on the queue's notification for the queue's badge, with `ENTER`'s deadline |
| otherwise | next stretch |

**Blocking is done inside the section that read `dead`.** The owner reads
`dead`, swaps the ready word, finds it zero and queues itself as a waiter on
the queue's notification (taking the badge if it is pending) in one section.
Otherwise a kill between the test and the wait finds no waiter to wake
(section 13) and the owner sleeps on a dead queue, with deadline `NEVER` for
ever. The locks inside that section are the notification's and the thread's,
in today's order below the world lock.

**A wake of a thread blocked in `ENTER` never answers the call** (second
read). As built every wake writes the woken thread's result registers
(`wake(t, values)`: the bits from a signal or an interrupt's delivery,
`TIMED_OUT` from `timeout`, `GONE` from `destroy_object`), and the thread
returns to its program. `ENTER`'s answer has three counters that only a
stretch may read (A4), and a killed queue has records the owner is to end.
So a thread that blocks in `ENTER` is marked so in its record, under the
lock every wake already takes, and a wake of a thread so marked sets no
register: it makes the thread runnable in the kernel, where its next
stretch reads `dead`, the ready word and the clock, and answers. That holds
for the badge, for `ENTER`'s own deadline, for a kill, and for an
interrupt's delivery to a queue's own notification that an interrupt is
also bound to (allowed, section 11). `THREAD_STOP` of such a thread is as
built: the wait is ended quietly and the thread retired. The bits a wake
hands such a thread are dropped; the ready word is what says what is ready.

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
| the queue's own notification, when the kernel makes it (`NO_SLOT`) | what `CREATE` charges for a notification, to the same budget. It takes one of the kernel's notification slots like any other, and counts in whatever limit answers `docs/review-2026-12-15.md` 11.2 (one budget taking every IPC slot) |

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
  is lost, and are written when a place appears. If every place could be
  reserved, none would ever appear while the waits last, and an owner inside
  `ENTER` with `wait` 1 and deadline `NEVER` would sleep through every event.
  So `QUEUE_CREATE` refuses a geometry with fewer completion entries than
  twice `f` (section 4): at most `f` + 2 places are ever reserved (the
  records, the held request, the one run in line), which leaves places
  beyond the reservations once the program collects.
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
parties is section 11. **On a donated context** (`docs/realtime.md` section
9, a passive server running on its caller's) `ENTER` steps whatever is in
flight, round robin, on the time of whichever client lent the context: one
client pays for another's `DESTROY`. The kernel cannot tell them apart. A
server that serves on donated time enters with deadline 0 while it serves
(nothing is stepped) and steps on a context of its own.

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
| **P1.** At most one parked request a queue on any one notification. | when a `WAIT` is parked: the owner compares the notification's `ObjectId` (generation included, so a notification that went and another in its slot are not confused) against its own parked records (at most `f`, its own time, inside the section that parks: A4). A second completes `OCCUPIED`. A program that wants several masks submits one `WAIT` with their OR; a `MULTI` wait gathers bits in its record. |
| **P2.** One timer entry a queue, whatever its requests' deadlines. | the queue keeps the earliest deadline of its records and arms one entry for it, from the owner's `ENTER`, on the core that runs it, under the owner's thread slot (below); the owner finds the next on its own time (at most `f` deadlines). |
| **P3.** A notification is the own notification of at most one queue. | `QUEUE_CREATE`: `OCCUPIED`. |
| **P4.** No parked request waits on a notification that is a queue's own; a queue's own notification wakes threads only. | parking on one: completion `INVALID`. `QUEUE_CREATE` naming a notification that has parked requests: `INVALID`. Two counts in the notification, under its lock. |
| **P5.** At most one in-flight `DESTROY` a queue on any one budget. | as P1: `OCCUPIED`. |
| **P6.** A record is found from what it depends on by a list through the record, never by a scan of threads or of records. | below. |
| **P7.** A walk takes at most 64 entries a hold today; limits L4 makes each resumable with a fixed number a hold, records included. | below, and `docs/limits.md` section 6. The signal's steps 2 to 4 are one section, so L4's number must bound the **section**, not only each hold: a resumable walk leaves the section between batches and begins step 2 again (look-up included) for the next. |
| **P8.** No parked request waits on a notification that an interrupt signals, and no interrupt is bound to a notification that has parked requests (decision 12i.3). | parking a `WAIT` on a notification that an interrupt is bound to: completion `INVALID`. `INTERRUPT_BIND` naming a notification that has parked requests: `INVALID`, and nothing is changed (the status P4 uses for the same kind of refusal; `abi::status::INVALID`, "an argument the kernel does not accept"). A third count in the notification, beside P4's two and under the same lock: how many interrupts are bound to it. `INTERRUPT_BIND` (exclusive, as built) tests the count of parked requests and raises the count of bindings in one hold of the notification's lock, before the binding is put on the line; every path that removes a binding (a new `INTERRUPT_BIND` of the line, the interrupt capability going, the notification or the interrupt destroyed: `core/src/scheduler/devices.rs`, `teardown.rs`) lowers it after the binding is off the line. Parking tests it under the same lock that links the record. |
| **P9** (added by the second read of 2026-12-16; question 7 of section 28). At most 64 queue records on any one notification's list, and at most 64 on any one budget's list of those destroying it, whoever's queues they are, live or dead. 64 is the thread table's size today and becomes L4's fixed number. | the count P4 already keeps in the notification, and one like it in the budget, tested under the lock that links the record: a `WAIT` or a `DESTROY` that would be the 65th completes `FULL`. Live queues cannot reach it (one a thread, one record each: P1, P5), so a live queue meets `FULL` only where dead queues' records have filled the list. |

Since a thread has one queue, P1 to P5 mean: **on any one object, a thread
brings at most its own wait and one record of its live queue.**

**Why P9, which P1 to P5 do not give.** They are rules a queue, and they
bound an object's list only through "one live queue a thread". But a dead
queue's records stay on their lists until somebody ends them (section 13: a
kill is one store), a thread whose queue is dead may make another (section
4), and a new thread may take the slot of one that ended. So one program
that holds `WAIT` on X could make a queue, park a `WAIT` on X, kill the
queue by deleting the capability its memory was named through, keep the
queue's capability, and do it again: one record on X for every queue it
can pay for (*estimate*: three pages each). Every signal of X, in somebody else's call,
would then walk them all in one section with interrupts masked, X's
destruction and a `REVOKE` reaching X would walk them in one exclusive
hold, and "64 queue records" in every row of section 19 would be a number
the hostile party chooses. The same holds for the list of those destroying
a budget, walked by the budget's last step. With P9 the rows are true as
written. What P9 costs: a program with `WAIT` on X can fill X's 64 places
with dead queues' records and so make other queues' `WAIT`s on X complete
`FULL` (their threads can still wait synchronously). That is the nuisance
section 13 already allows such a program against `QUEUE_CREATE` and
`INTERRUPT_BIND`, and the holder of X ends it the same way: revoking the
capability the records were parked through unlinks them, by its id.

P8 means: **an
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

1. As today, holding what the call holds today (the caller's capability
   table, `Held::Fast`; an interrupt's delivery, its line's lock): take X's
   lock. **If X has no queue waiters** (P4's count, one word in X): OR the
   bits, walk the thread waiters, wake those whose mask matches, unlock.
   Nothing here changes, and a notification nobody's queue waits on stops
   here. **If it has**, and the call holds only its table: unlock X having
   changed nothing, let the table go, and go to step 2. (This is the shape
   of the `RETRY` the IPC path already has for a call that turns out to need
   the global lock.)
2. Enter a **section**. Take the caller's table again and look the
   capability up again; if it has gone, that is the call's answer and
   nothing was done. Take X's lock. OR the bits and wake the thread waiters
   as in step 1. Then walk the queue waiters. A record whose queue is `dead`
   (read here; stable for the section, A2) is passed over. For each other
   whose mask matches the bits still pending: take the bits into the record;
   a once-only record is unlinked and marked ready; OR the queue's ready
   word (an atomic); if the word was zero, note the queue on the stack (at
   most 64 ids today). Unlock X, and let the table go.
3. Still in the section, with **no lock held**: for each noted queue, signal
   its own notification with its badge. That is an ordinary signal of step 1
   on another object. By P4 that notification has no queue waiters, so there
   is no step 2 for it: **the chain is one deep, by construction.**
4. Leave the section.

**Why step 2 starts again instead of entering the section where it stands**
(found by the read of 2026-12-16; the second revision entered the section
after step 1 with the call's locks as they were). A plain `SIGNAL` holds its
caller's table for the whole call (`Scheduler::ipc`, `Held::Fast`), and the
world lock ranks below every table (`core/src/sync.rs`). A shared entry made
under a table is refused by the rank checker and is a real deadlock: an
exclusive holder raises the phase and then takes every table
(`lock_slow`); the signaller holds one table and waits out the phase. The
table cannot simply be dropped either: it is what keeps X in its slot
(`docs/ipc.md` 4.13, "the table lock is held until the object's is"), so
after dropping it X's slot may hold another notification. Hence: nothing is
changed before the section, and inside it the order is world, table, object,
which is the order of every call that holds the world lock. After limits L3
the IPC path holds the shared mark in place of the table and steps 1 and 2
become one pass.

**Thread waiters are served first, and take their bits**
(`Notification::next_waiter` clears what it hands out). A queue record sees
only bits that no thread waiter's mask claimed.

**One IPC object lock at a time** (`docs/ipc.md` 4.13): X's lock is released
before any queue's notification is locked. The reviewer is right that the
first revision broke this. **The edge:** a queue's notification is signalled
only when its ready word goes from zero to non-zero; the owner's `ENTER`
swaps the word to zero when it collects.

**Why the section.** Between X's unlock and the signal in step 3 nothing
holds the queue or its notification. Freeing a queue, and deleting or
destroying a notification, are exclusive; the section keeps them out, so the
noted ids are good for all of step 3. A dead queue is not noted (step 2):
its notification may already have been destroyed and the slot given to
another (section 13, cause 4), and a signal there would set a stranger's
bit. The cost falls on the right party: a signal with no queue waiters takes
no mark; one with queue waiters may wait for one exclusive hold before it
wakes anyone. (Today a plain `SIGNAL` already waits for an exclusive hold,
through its table, which every exclusive holder takes.) An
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

**A timer entry falling due**, for a queue (rewritten by the read of
2026-12-16). The entry names the queue by its `ObjectId`, generation
included, as a thread's entry names its thread by slot, generation and epoch
(`core/src/timer.rs`). The core's run loop pops it under the timer queue's
lock and lets the lock go, as `expire` does today for a thread
(`kernel/src/process.rs`). Then, holding nothing: enter a section; find the
queue by that id; if there is none, or it is `dead`, do nothing; otherwise
OR `TIMER` into the ready word and, if the word was zero, signal as step 3;
leave the section. The owner then finds which of its records are due. The
second revision ORed the ready word under the timer lock and entered the
section afterwards, which left the queue unprotected between the two: timer
queues are per core, "entries are never taken back" as built, and nothing
stops the queue's last step on another core in that gap. With the id in the
entry a stale entry is harmless, and as built nothing has to be unlinked
from another core's timer queue when a queue goes. (When L4 makes the timer
queue a tree through the records, the node is unlinked before the queue is
freed, `docs/limits.md` section 6; the expiry still carries the id, not the
node, out of the timer lock.)

**The entry is kept under the owner's thread slot, not under the queue**
(second read). A core's timer queue as built is an array of one entry a
thread slot, and stays within it because a new entry replaces the slot's
old one (`Queue::insert`; its assertion is "more entries than threads").
Entries kept by queue id would have no such bound: a queue that goes
leaves its entry behind until it is due, which may be never, and a thread
can make queue after queue, so the array would overflow (a kernel panic a
program can cause) and L4's tree would grow without limit. So an entry has
a kind (thread or queue) and a slot, and an insert replaces the entry of
the same kind and slot. The queue's entry sits under its owner's slot and
carries the queue's id for the look-up. That replaces only what may be
replaced: a slot's live queue is one (section 4), and whatever else that
slot armed belongs to a queue that is dead. "One entry a queue" (P2) is
then one entry a thread slot **on each core its owner armed one on**, the
array is twice the thread table, and a core's pass is bounded by twice the
count of threads. Only the owner arms it, from `ENTER`, on the core it runs
on, which is the rule the queue already has ("only the core itself
inserts", `Timers::earliest`); it does so before the section in which it
may block, so an expiry either finds the ready word swapped and signals,
or its `TIMER` is in the word the owner swaps.

An id that outlived its queue and meets, after 2^32 objects, another queue
of the same generation in its place sets `TIMER` and the badge of a queue
that asked for neither: one empty `ENTER` for its owner, as for any badge
left over. Nothing else is reached through the id.

**The check that ends a run in which nothing can happen** must learn of
this entry. `end_if_stuck` asks `has_deadlines`, which is a scan of
`Thread::timed`. An owner blocked with no deadline of its own (in `ENTER`
with `NEVER`, or in a synchronous `WAIT` on the queue's notification)
whose queue has a `TIMEOUT` parked is waiting for something that will
come, and as built the check would call it stuck and end every domain. So
the owner's record gets a second flag beside `timed`, which `has_deadlines`
reads too: set while its live queue has an entry armed, cleared by the
stretch that finds nothing left with a deadline, and by the kill.

**Where a section may be entered from.** The world lock's shared entry is
"on the caller's own core, which must be in none" (`WorldLock::shared`), and
it ranks below every other lock. With P8 there are exactly three places
outside a call's own hold: step 2 above (a system call, after letting its
table go), the timer entry above (the run loop's `expire`, which holds
nothing and is not called from an interrupt handler: a handler only notes
the line or lets the run loop see the time, `kernel/src/irq.rs`,
`process.rs`), and the owner's `ENTER`. An interrupt's delivery is not one
(P8), which is as well: it holds its line's lock while it signals
(`devices.rs`), under which a shared entry would be a rank violation and a
deadlock against `INTERRUPT_BIND`. This was the second revision's open point
"a section entered from an interrupt's delivery"; P8 removes the case, and
the models below cover what is left.

A fourth signaller is coming and is not on `master` (second read, from
`docs/realtime.md` only; the code is on a branch and was not read): a
reservation's **overrun notification**, signalled by the kernel, and
replenishment times as a further kind of entry in the per-core timer queue.
Whichever of the two works merges second must say which rule its signal
takes: made from the run loop holding nothing, entering a section as the
timer entry above does; or its notification closed to parked requests, as
P8 closes an interrupt's. And the timer array's size is then threads,
queues and contexts. Neither is decided here.

**What the bounds become** is the table of section 19. In short: no hold
grows, and two rows (a signal; deadlines falling due) go from "64 waiters" to
"64 thread waiters and 64 queue records", because each thread may bring one
queue. An interrupt's delivery stays at 64 (P8).

**A program that lets another thread wait for its queue's badge** on the same
notification loses wake-ups to it. It harms itself only; the library gives a
queue a notification, or a bit, of its own.

**The models that are owed** (loom, in the manner of `loom_the_lock_*`,
with the real `WorldLock` and the real ranks; rewritten by the second read
of 2026-12-16, which judged the first sketch incomplete: it had a signaller,
a killer and a timer but **no owner**, so the edge, the sleep, the owner's
unlocked read of a record and the stale id inside `ENTER` were in no model).

*What every model is built from.* A place for a queue and a place for a
notification, each with a generation, a kind, and a `freed` flag that panics
on any access after it is set. The queue: `dead` and the ready word as
atomics, an owner id, the id of its own notification N. One record R: its
state word an atomic, its bits in a loom `UnsafeCell`, so that two accesses
not ordered by a lock or by the state word are reported. Notification X:
its lock, its bits, a thread-waiter flag, a list of at most one record, the
count of P4. N the same with no list. A table lock with one slot that names
X by place and generation. A timer lock over a two-entry array keyed by kind
and slot. Each loom thread is a core with its own mark.

| Model | Threads | Must hold in every interleaving |
|---|---|---|
| **M1. The retry against a kill.** | **A**, a signaller: table, X's lock, sees the count, changes nothing, lets both go; `shared`; table; look the slot up again by generation; X's lock; OR the bits; wake the thread waiter; for R, if its queue is not `dead`: write the bits, store the state `READY`, unlink, OR the ready word, note the queue; unlock X; let the table go; for the noted queue lock N and set its badge; leave. **B**, a killer, in three variants: `exclusive` with the table as `lock_slow` takes it, then (i) set `dead`, unlink R under X's lock, free the queue and N, put a notification of the next generation in N's place; (ii) remove A's capability and put another notification in X's slot; (iii) set `dead` only (a stopping hold) and leave R linked. | No access to a freed object. No bit and no badge reaches the notification that took N's place, or the one in X's slot after (ii): A answers `NO_CAPABILITY` there, having set nothing. R is readied by A or unlinked by B, never both. In (iii) A passes R over and signals nothing. No deadlock. |
| **M2. The edge and the sleep.** | **A** as in M1 from `shared` on. **O**, the owner, one stretch and then the block: `shared`; find the queue by place, generation and owner; read `dead`; swap the ready word to zero; if it was not zero, load R's state, and if `READY` read its bits and count one completion; else lock N, and if the badge is set take it and go round again, otherwise queue itself and leave the section asleep. Woken, it goes round again. A second variant adds **A'**, readying a second record on a second notification. | O counts exactly one completion for each record readied and ends awake: no interleaving leaves O asleep with a record `READY` (loom reports it as a deadlock). N's badge is set at most once for each swap. No unordered access to a record's bits. |
| **M3. The owner going to sleep against a kill.** | **O** as in M2. **B**: `exclusive`; set `dead`; if O is queued on N, end its wait and make it runnable (the kernel wake of section 8, which answers nothing). | O ends awake having read `dead` set, and answers `GONE`. |
| **M4. The timer.** | **C**, a core's expiry: timer lock; pop the entry; unlock; `shared`; find the queue by the entry's id, with kind; if there is none or it is `dead`, leave; OR `TIMER` into the ready word; if it was zero, lock N and set the badge; leave. **O**: insert the entry under the timer lock (its own core's); then as in M2, treating `TIMER` as "look at the clock". **B** as M1 (i), in a second variant putting **another owner's queue with the same generation** in the queue's place (the counter come round). | No access to a freed object. O is never asleep after C has run, unless B ran. In the second variant C's worst is `TIMER` and a badge for the new queue; and an O that resumes with the old id finds the owner test fail and answers `GONE` without reading or writing the new queue. |
| **M5. A cancel against the event.** | **A** as in M2. **O**: `shared`; X's lock; if R is linked, unlink it and count `CANCELLED`; else leave it for the collection of M2. | Exactly one of "completed with its bits" and "`CANCELLED`" is counted. (This is section 22's "cancel against the event"; it shares M2's objects, so it is built with them.) |

*Must fail when broken, one model each, or the model proves nothing:*

- M1: A enters the section still holding the table (deadlock with B). A ORs
  the bits in its first pass, before letting go (after (ii) a bit is set
  through a capability that has gone). The second look-up left out (X's
  lock taken on another object's slot). A notes a dead queue (a badge for
  the notification in N's place). A signals N while it still holds X's lock
  (the rank checker: two IPC object locks).
- M2: A signals N and then ORs the ready word (O sleeps with a record
  `READY`). O queues itself in a section after the one that swapped (the
  same). R's state a plain word (an unordered access). O reads R's bits
  before it loads the state (the same). A ORs the ready word without the
  test for zero and signals every time (the count of badges).
- M3: O reads `dead` in one section and queues itself in the next (O asleep
  for ever). B sets the badge in place of waking the thread, with a second
  waiter on N that takes it (the same).
- M4: C ORs the ready word under the timer lock, before the section (access
  after free). The look-up without the kind (a notification's word ORed).
  The owner test left out of O's look-up (O writes another thread's queue).
  O arms its entry after the section in which it blocked (asleep past its
  deadline).

Not for loom, a host test of `timer.rs`: a thread's entry and its queue's
under one slot both stay; a second queue entry of that slot replaces the
first; 64 threads each with a queue fill the array of 128 and a 129th
insert cannot be made to happen.

**Tests.** Loom: two queues each asked to wait on the other's notification
(the second is refused; with the check removed the model must loop, which
shows the check is what stops it); a signal against the owner going to sleep
in `ENTER`; a signal's step 3 against the queue's deletion on another core;
the rank checker panics on two IPC object locks. Host: a notification with 64
thread waiters and 64 queue waiters, counting entries walked a hold and in
all; `OCCUPIED` and `INVALID` for each of P1, P3, P4, P5; P9 (64 dead queues each with a
record on one notification: the 65th `WAIT` there completes `FULL`, a signal
walks 64 records, and revoking the capability they were parked through
empties the list; the same for a budget's destroyers); P8 both ways
(a `WAIT` parked on a notification with an interrupt bound completes
`INVALID`; `INTERRUPT_BIND` to one with a parked request answers `INVALID`
and leaves the line as it was; after the binding goes, parking works again),
and an interrupt's delivery to a notification with 64 thread waiters walks
64 entries and takes no shared mark; 256 `TIMEOUT`s on one instant put one
entry in the timer queue; a thread that makes and kills 1 000 queues, each
with a `TIMEOUT` a year away, leaves one entry a core; a program whose only
thread sleeps in `ENTER` with no deadline behind a parked `TIMEOUT` is not
ended as stuck, and is woken by it.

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
notification is destroyed, **or the capability it was named through at
`QUEUE_CREATE` is revoked or deleted** (added by the read of 2026-12-16;
question 5 of section 28). (5) Its owner thread ends.

On cause (4): the queue signals its notification with its badge for as long
as it lives, on the authority of a `SIGNAL` capability checked once. If that
capability is revoked and the queue lives on, the program has kept the power
to set a bit in a notification after its right to was taken away, which is
what revocation exists to prevent (for memory the note already kills the
queue for this reason). The notification keeps the id of that capability
beside its "own queue" word; a `REVOKE` or `DELETE` that reaches a
capability to a notification already compares ids against its waiters, and
compares this one too: one more comparison, and the kill is constant. A
queue made with `NO_SLOT` has no such capability.

Also on cause (4), when the notification is destroyed: `destroy_object`
leaves no reference behind (it asserts so), as it releases an interrupt
binding's reference today. So the kill releases the queue's reference to the
notification **in that hold**, not in the last step: one release. The dead
queue then has no notification, which is why a signal passes over dead
queues (section 11, step 2). A blocked owner is woken with the other
waiters.

**Three states.**

| State | Means | Entered |
|---|---|---|
| live | | |
| **dead** | `ENTER` answers `GONE`; no page of its memory is touched again; no completion is written | one flag, set under the world lock held exclusively, in the hold that causes the death: **constant time** |
| **ended** | no record is in flight; the handles on the memory, the notification and the budget are released (those not released by the kill: memory for cause 2, the notification for cause 4); the object goes with its last reference | after the records have been ended **one a step**, by a party named below; each step, and the last, is one exclusive hold |

For cause (2) the hold that kills also unlinks the use record and releases
the memory, at once, because a `REVOKE` must leave nobody using the memory.
That is one item of the hold's allowance of 16, and at most 192 pages and
their list frame marked free if it was the last reference: the existing row
"releasing a memory object of at most 512 pages". For the other causes the
memory is released in the last step.

**Ending one record of a dead queue is one exclusive hold**, and the hold
takes the first record still in flight (changed by the read of 2026-12-16:
the second revision let the owner end records under an object's lock alone
while a `DESTROY` on another core ended records of the same queue). Two
parties may be ending one queue; under the exclusive mode they take
different records and the object is not freed under either (A4). In the
hold: a parked one is unlinked under its notification's
lock; a half-made `ALLOCATE` is dropped as a `DESTROY` step drops one today
(frames freed, or the tree left being freed); a half-made `MAP` is unmapped,
512 pages a step, so it may take several; `DESTROY`, `REVOKE` and `DELETE`
records are simply let go (their work has no cursor and anyone may carry on).

One record cannot be ended by another party at once (second read): that of
an `ALLOCATE` whose chunk the owner's core is zeroing at that moment, with
no lock (A4's one exception). It is marked, as `cancel_allocation` marks a
thread's today, and the other party goes on to the next record. The owner's
core comes out of the zeroing into its step 3, finds the queue by id (it is
there: that record is in flight, so nothing has freed it), sees the mark,
frees its frames and gives the record back, in that step's hold. A `DESTROY`
of the queue's budget, and a deleter, wait for that one step and for nothing
else of the owner: at most one chunk's zeroing on a core that has its
interrupts masked, as a `DESTROY` waits today (`docs/realtime.md` section
7). "Does not wait for the owner" in sections 5.2 and 16 means: for no
stretch, and never for the owner to be scheduled.

**Who ends the records.**

| When the queue dies its owner is | Records are ended by |
|---|---|
| inside `ENTER`, running | the owner, in that `ENTER`, one a stretch; then `ENTER` answers `GONE` |
| inside `ENTER`, blocked | the same: the kill wakes it (below) |
| alive, outside `ENTER` | the owner's next `ENTER` if there is one; otherwise whoever deletes the queue's last capability |
| ended | whoever deletes the queue's last capability |
| any, and the cause is the deletion of the queue's last capability | **the deleter, always**, one record a step, then the queue's last step; the capability is *being deleted* and keeps its reference until then. An owner inside `ENTER` ends records too; neither waits for the other |
| any, and the cause is a `DESTROY` of the queue's budget | that `DESTROY`'s steps, one record a step, then the object. An owner inside `ENTER` finds no object at its next section and answers `GONE` |

**There is always a party that works in steps before the object can go**
(added by the read of 2026-12-16). The object is freed in two ways only: by
the last step of whoever deletes its last capability, and by a `DESTROY` of
its budget. Both end the records first, themselves. The second revision had
the deleter return after one store when the owner was inside `ENTER`, and
the owner hold a count: an owner stopped half way through ending its records
then dropped the last reference in a one-hold path, with records still on
notifications' and budgets' lists. With the row above no reference is ever
dropped on a queue with a record in flight, a stopping hold releases
nothing, and its cost is the one store section 19 gives it.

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
  reaches the queue's memory, notification or budget. The request is inside
  one hold; nothing of the queue is freed in the hold that kills it, except
  that a queue with no record in flight whose last capability is deleted may
  have its last step there, and the owner touches the queue again only after
  finding it by id (A4), so the kernel object and the record of the request
  that is running are there for as long as they are used. The request runs
  to its end, or for a stepped one to the end of the hold that did the
  killing. No completion is written. The next section sees
  `dead`; the owner ends the records, the killer's own included, and `ENTER`
  answers `GONE`. What the caller sees of a `DESTROY` or `REVOKE` stopped this
  way: `GONE` from `ENTER`, a budget that is dying, a revocation part done.
  It calls `DESTROY` or `REVOKE` synchronously to finish, which any holder
  may do. A `DESTROY` whose budget pays for the owner itself behaves as the
  call does (`docs/teardown.md`): everything that can be done without the
  caller first, its own queue's records among that, then the last of it in
  one go, and the thread is gone.
  A `DELETE` of the queue's own last capability that got a record (second
  read) is let go with the other records when the owner ends them: then
  nobody is deleting, the capability stays *being deleted* with its
  reference, and the queue is ended but not freed. That is section 7's row
  for a `DELETE` stopped early, and the same remedy: the program deletes the
  slot again, by a call, after `GONE`; or its domain's end does. With no
  record free the `DELETE` runs in line, in steps, and is itself the deleter
  to the end.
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
  sees `dead`, ends the records, answers `GONE`. This is sound only because
  the owner tests `dead` and queues itself in one section (section 8): the
  kill is exclusive, so it comes before the test or after the wait exists.

**A dead queue that nobody ends** (its owner alive and never entering, its
capability kept) holds only what its budgets are charged for. Its parked
records stay on their lists, one a notification (P1), until then; a signal
walks past them (section 11, step 2) and they still count for P4 and P8, so
a notification stays closed to `QUEUE_CREATE` and `INTERRUPT_BIND` until the
dead queue's capability is deleted. That is a nuisance one program can keep
up against a notification it holds `WAIT` on. The second revision's "and no
more than a live parked request does" was wrong (second read): live records
are one a thread, dead queues are as many as a program pays for, and each
may leave a record on the same notification. P9 (section 11) is what holds
them to 64 there; within that they can fill the list, which the holder of
the notification undoes by revoking the capability they were parked
through. The same for a dead queue's `DESTROY` record on a budget. A dead
queue's notification likewise stays "some queue's own" (P3) until the last
step lets it go, except for cause (4), where the kill does.

**Tests.** Each cause against each owner state, in the model test; a batch
whose request deletes the queue; one whose `REVOKE` reaches the queue's
memory; a `DESTROY` through the queue of the queue's budget, finished by a
synchronous `DESTROY`; `THREAD_STOP` of an owner with 256 records, asserting
the stopping hold does no unlink and releases nothing, and the deleter's
steps end one record each; the last capability deleted while the owner is
inside `ENTER` and the owner then stopped, asserting no record is left on
any list and the budgets return to their counts; a `DESTROY` of the queue's
budget while its owner, paid by another budget, is preempted between
stretches, asserting the `DESTROY` finishes without the owner running; the
notification's capability revoked, asserting the queue is dead and the
notification gets no further bit from it;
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
| counters, held request, chain word, tags, a record that is on no list | the owner thread in `ENTER`; once `dead`, also a party ending its records | the world lock: a section or a hold in which the owner found the queue by id and read `dead` clear (A4); once `dead`, the exclusive mode |
| the queue's pages | the owner thread in `ENTER` | a section, with `dead` read in it (5.2) |
| `dead`; the handles on the memory and the notification | set and released by a killer | the world lock, exclusive |
| a record on a list (11) | the owner; an event's path; a killer | the lock of the object whose list it is: a notification's, or a budget's |
| the ready word | the owner; an event's path | an atomic; ORed under the object's or the timer queue's lock |
| the queue's timer entry | the owner; the run loop's `expire` | the timer queue's lock; it holds an id, and the queue is reached from it only in a section (11) |
| the queue's own notification | signalled in a section with no other IPC object lock held | its lock |

Ranks are today's (`docs/locking.md` section 5, `docs/ipc.md` 4.13): world,
table, one IPC object, thread, timer, run queue; the budget's lock is the
highest and nothing is taken under it. No new rank.

The owner reads a once-only record that an event marked ready without the
object's lock (inside its section, A4): the event's path wrote it under the
object's lock, unlinked it, and
then ORed the ready word, which the owner's swap reads. A `MULTI` record
stays linked, so the owner takes the notification's lock to take its bits.

That argument orders the owner only after records readied **before** its
swap (second read). The ready word is one word for up to 256 records, so
after the swap the owner looks at every parked record's state, and a signal
in a section of its own on another core may be readying a different record
at that moment: its OR comes later, and two sections exclude nothing. So
**a record's state is an atomic word**: the event's path writes the bits,
then stores the state with release, under the object's lock; the owner
loads it with acquire and reads the bits only if it says ready. A record
the owner finds still parked is either readied later, with an OR that finds
the word zero or not and a signal accordingly, so nothing is lost; or was
ready and is collected one swap early, and the signal that follows costs
one empty `ENTER`. The owner's other scans (P1, P5, P2's deadlines, the
tags) read words only the owner writes. Model M2 of section 11 fails if the
state is a plain word.

**Each request takes what its call takes**, in the mode its call uses: shared
for `ALLOCATE`, `CREATE` and `SPLIT` (`docs/locking.md` 3.9), exclusive for
the rest until they are converted. A hold is for one request or one step and
never spans two. A stretch of `ENTER` is therefore one section and at most
one hold, never nested. The owner's scans (cancel, P1, P2, P5, ready
records) are made inside that section or that hold, not between them (A4);
that lengthens a section by at most 256 words compared.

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
| Parked requests slow other parties' signals, interrupts and timers | One record a queue a notification and 64 records a notification in all, dead queues' included (P9), one timer entry a thread slot a core, none on a notification an interrupt signals (section 11). The bounds are in section 19 and are not "a constant", as the first revision claimed. |
| A flood of signals at a `MULTI` wait | Bits are ORed into the record; one signal of the queue's notification per collection. |
| Completion array full | Requests are not taken. The program stalls itself only. |
| Device memory as queue memory | Refused at creation. |
| A device does DMA into the queue's pages (`docs/iommu.md`) | Only if a domain mapped the memory object into the device's DMA space, which is a mapping made through a capability to it: the same case as another domain writing the arrays. Requests are still copied once; completions may be overwritten, which the kernel never reads. As built (ABI 3.3, checked by the second read) the device's view is a **window** of a DMA space, not a record of `records.rs`: it holds its own reference to the memory object, is found by `Dma::window_of`, and goes by `DMA_UNMAP`, the space's end, or `destroy_object`, which removes the object's mappings first (the queue's use record is one of those and kills the queue), then its windows one a step, each after the IOMMU has confirmed the invalidation. So the queue's death neither needs nor does anything to a window, and a window never keeps a dead queue's frames from being the object's own: A3 is about the object's life, which the window's reference only lengthens. On a machine with no IOMMU a driver can reach every frame and the queue is no more exposed than the rest (`docs/iommu.md`). |
| The capability to the queue's notification is revoked | The queue dies (section 13, cause 4): it cannot go on setting its badge. |
| A `DESTROY` of the queue's budget while the owner will not run | The `DESTROY` ends the records and frees the object itself; it does not wait for the owner to be scheduled, only, as today, for a core that is zeroing one chunk (5.2, 13). |
| A program holds its own thread inside `ENTER` while the generation counter comes round | The owner test of A4 (5.2): the stale id finds another thread's queue, is refused, and `ENTER` answers `GONE`. |
| Dead queues piled on one notification, or queues made and killed to fill a core's timer queue | P9; the timer entry is one a thread slot a core (section 11). |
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
- The thread record gains the queue's id (5.2). Nothing on the fast path
  reads it.
- A plain `SIGNAL` on a notification with no queue waiters is unchanged
  (section 11, step 1).

**`BIND`.** The reviewer is right: the first revision relied on a server
blocking in `RECEIVE` with the queue's notification bound, and `BIND` is
specified (`docs/ipc.md` 4.4 and 4.7) but not in `abi` 3.3 and in no stage.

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

### 18.1 A lock protocol for `BIND` (proposed; for `docs/ipc.md` 4.13)

Written by the reader of 2026-12-16 because the note leans on `BIND` and
nobody had written how a signal reaches a thread blocked on an endpoint with
one IPC object lock at a time. **Argued by reading, not modelled, and not
complete: the last paragraph says what is missing.** It is a starting point
for stage QB, not part of what acceptance of this note accepts.

State: a notification N has `bound`, a `ThreadId` or none, under N's lock; a
thread has the id of the notification bound to it, in its record.

- **B1. One taker.** A notification is bound to at most one thread and a
  thread to at most one notification. While N is bound to T, a `WAIT` on N
  by another thread and a parked request on N answer `INVALID`, and `BIND`
  answers `INVALID` for a notification with other waiters or parked
  requests. So only T, and a signaller acting for T, take N's bits. (A
  queue's own notification bound to the queue's owner is the intended use;
  P4 already keeps parked requests off it.)
- **B2. Receiving.** T, in `RECEIVE` on endpoint E: under E's lock, take a
  message if one waits; otherwise queue T as a receiver, which publishes its
  wait, and unlock E. Then take N's lock and read the bits. None: block, as
  today. Some: unlock N and end T's own wait the way its deadline would
  (`cancel` with the wait's epoch, under E's lock). If that succeeds, take
  N's lock, take all the bits and answer `OK` with `NOTIFIED`. If it fails,
  someone else ended the wait and delivers; T blocks and finds itself woken.
- **B3. Signalling.** Under N's lock: OR the bits, wake thread waiters as
  today (T itself, if it is in `WAIT` or blocked in `ENTER`). If bits remain
  and N is bound, remember T; unlock N. With no object lock held, end T's
  wait if it is a `RECEIVE`, by the existing `cancel` (read where T waits,
  take that endpoint's lock, read again, unlink, disarm its reply object),
  **without waking it**. If that succeeded: take N's lock, then T's record
  (object, then thread: the order of every wake-up); if the record is still
  that thread (generation), take all N's bits and wake T with `OK`,
  `NOTIFIED` and the bits, **whatever the bits are by then, none included**
  (second read; below).
- **B4. The gap.** Between the unlink and the wake T waits nowhere, for two
  lock holds of a core that is in the kernel with interrupts masked. In it
  T's deadline finds no wait and does nothing; a `THREAD_STOP` finds no wait
  and retires T, after which B3's generation test fails and the bits stay
  pending; a sender finds no receiver and queues. This departs from "every
  wake-up is made under the lock of the object the thread waits on"
  (`docs/ipc.md` 4.13): here the party that unlinked T is the only one that
  may wake it, and it does so under N's lock.

*No lost wake-up.* The signaller writes the bits, then reads T's wait; T
writes its wait, then reads the bits; each write and read is under a lock (N's
for the bits, E's and the thread's link for the wait), so one of the two
sees the other. If both do, both call `cancel` on the same wait, which ends
a wait once; the winner delivers. *The bits may be zero at delivery*
(second read; the re-read said "never", by "a wait has one winner"). One
wait has one winner, but a slow signaller ends **whichever** wait T is in
when its `cancel` runs: S1 and S2 both remember T; S1 ends T's wait, takes
every bit, S2's among them, and wakes T; T returns, calls `RECEIVE` again,
sees no bit and queues; S2's `cancel`, with no epoch to name the wait it
meant, ends this new wait and finds no bit under N's lock. If B3 woke only
on bits, T would be left in the gap for ever, waiting nowhere. So after a
successful unlink the signaller always wakes, and `NOTIFIED` with no bits
is an answer a program must expect. (The alternative, reading the wait's
epoch with `bound` under N's lock and passing it to `cancel`, fails when T
has not queued yet. `BIND`'s own note decides; 12j.6.) *Locks:* E, N, E, N on the receiving
side and N, E, N on the signalling side, never two at once. An interrupt's
delivery holds its line's lock throughout, which is taken before both
(`rank::INTERRUPT` is below `rank::OBJECT`; the re-read said "ranks above",
which in `sync.rs`'s sense would forbid it). A queue's
step 3 does B3 inside its section. *Cost:* a signal to a bound notification
is one endpoint hold and one notification hold more; section 19's row for a
signal's step 3 becomes "each its own hold, and for a bound owner one
endpoint's".

**What is missing.** (1) The fast path. `REPLY_RECEIVE`'s fast path queues
the server as a receiver without B2's look at N. Either the fast path does
not apply to a thread with a bound notification, which costs exactly the
servers `BIND` is for their fast reply; or the look becomes one load of a
word in the thread that the signaller sets, a store-then-load pair on
atomics on both sides, which needs its own loom model and its own line in
`docs/ipc.md` 4.11. The rule at the head of this section is true as
written (the fast path does not learn that *queues* exist) but `BIND`
changes the fast path's conditions and the note should not be read as
saying otherwise. (2) A loom model of B2 against B3, B3 against a message
arriving, against T's deadline, against `THREAD_STOP`, and two signallers.
(3) Whether the gap of B4 is acceptable to the checks that assume a thread
that is not waiting is running or queued (`check_waits`, the idle core's
"nothing can run"); read, not tried. (4) `BIND` with `NONE` (unbinding)
against a signaller that has remembered T: the generation test covers a
thread that ended, not one that unbound; B3 must read `bound` again under
N's lock before it takes the bits.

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
| Deadlines falling due | 64 entries, one after another | **at most 64 entries a pass**, threads' first; a thread slot has one entry for its queue beside its own (P2, section 11), so 128 can be due and the core's array is 128; the rest are taken by the next timer interrupt, armed at once. A queue's entry costs a section (which may first wait for one exclusive hold), a look-up, one OR and one signal (11) |
| Idle core finding nothing can run | 64 threads, 32 lines | the same scan, **with one flag more a thread** (second read; the re-read had "unchanged"): a thread blocked in `ENTER` is a notification's waiter, which the check understands, but a deadline of its queue's parked requests is not a deadline of the thread, and without the flag of section 11 a program asleep behind a `TIMEOUT` is ended as stuck |
| `DMA_MAP`, `DMA_UNMAP`, `DMA_ATTACH`, a function, a window's memory or a DMA space going (ABI 3.3; a row `docs/realtime.md` gained after the re-read) | global, and the IOMMU's own | **unchanged**: none is a request (6.2). A window on a queue's memory holds its own reference and is no business of the queue's (16) |
| Boot and the end of the run | everything | **unchanged** |

New rows, for `ENTER` itself:

| Path | Lock | Bound |
|---|---|---|
| A section of `ENTER` | shared | at most 16 completions written and one request read: at most 3 window uses, 576 bytes copied |
| A request, a step | what its call takes | the row of its call |
| The cancel scan; the owner's scans of its own records (P1, P2, P5, ready records) | shared: inside the stretch's section or the request's hold (A4) | at most 256 words compared |
| A record of a live queue ended (cancel, deadline, broken chain) | a section with one notification's or budget's lock, or the hold its call takes | constant; a half-made `MAP`, 512 pages a step |
| A record of a dead queue ended | exclusive, by the owner or by a deleter or destroyer | the same |
| A queue's last step | exclusive | at most 193 + 18 frames marked free, one use record unlinked, a refund |

**What follows.**

- **No hold grows**, so the term L of the admission test (`docs/realtime.md`
  section 8) does not grow. Each stretch of `ENTER` is one section and at
  most one hold of an existing row. One kind of section is new and is the
  longest shared section this kernel would have: a signal's steps 2 to 4,
  at most 64 records readied and 64 notifications signalled in it. An
  exclusive entry waits for one such section on each core
  (`core/src/world.rs`, "Fairness"), so it belongs in L beside the holds,
  and stage Q3 measures it.
- **Two rows double in entries**, from 64 to 64 + 64: a signal, and
  deadlines falling due (and with the first a notification's destruction and
  a revoked capability to one). That is the price of letting each thread
  bring one record beside itself. The second 64 is a count the kernel
  enforces (P9, and the timer entry's slot), not a consequence of "one
  queue a thread": dead queues are not one a thread. It is paid only on notifications that queue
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

- **A feature bit**, `feature::QUEUE` (512, the next free after `DMA`, which
  took 256 in ABI 3.3),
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
| QB | `BIND`, as `docs/ipc.md` 4.4, after its lock protocol is written into `docs/ipc.md` 4.13 (accepted 2026-12-18; what 4.13 still lacks: section 18.1) | independent of Q1 and Q2 | 250 + 350 |
| Q3 | **Parked requests.** First the loom models M1 to M5 of section 11 ("the models that are owed"), passing and failing where it says; then the second waiter list of a notification and the signal's steps 2 and 3; rules P1 to P5, P8 and P9; the queue's timer entry, by thread slot, and the flag for `has_deadlines`; blocking in `ENTER`; `WAIT`, `MULTI`, `TIMEOUT` | Q2; limits L4 with the paragraph added to `docs/limits.md` section 6 by this revision (waiter and timer entries of two kinds); QB for servers that block in `RECEIVE` | 700 + 900 |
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
review (12g, 2026-12-16), decided the three questions of this revision
(12i, 2026-12-16) and the three of its re-read (12j, 2026-12-16). They are
the frame of this note, not open.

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
| 12j.4 `ENTER` keeps a weak id, with rule A4 on every touch, not a counted handle | 5.2, 8, 13, 15 |
| 12j.5 Revoking or deleting the capability the queue's notification was named through kills the queue | 13 (cause 4), 16 |
| 12j.6 `BIND`: section 18.1 is the starting proposal, settled in a short note with a loom model before stage QB; this note's acceptance does not wait for it | 18, 18.1, 23 |

## 26. Answers to the review, item by item

| Item | Reviewer right? | What changed |
|---|---|---|
| **Q1** pages freed under the window | **Yes.** | Every access and the liveness test are in one section of the world lock's shared mark; the kill is exclusive; the queue holds a counted handle on the memory. Rules A1 to A3 and a proof, 5.2. "With nothing held" is gone. The reviewer's "the caller's table lock today" is **not** taken: the shared mark is right today and after L3, so there is one argument, not two. |
| **Q2** where a chain waits | **Yes.** | The head stops at a waiting chain; one word is kept; nothing is copied; said plainly that such a chain stops the queue (6.3). "Only its chain" is gone from section 10's table. |
| **Q3** work pushed onto others | **Yes**, including the scans. | Rules P1 to P7 (11), P8 since decision 12i.3, and P9 since the second read (the rules a queue did not bound dead queues); lists in place of scans; every row recomputed (19). **One point where the reviewer's change is not enough:** even with the rules, rows go from 64 to 128 entries (three as revised; two, a signal and deadlines falling due, since decision 12i.3 and P8 took interrupt delivery out), which the note now says instead of claiming "no row longer". |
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
| 2026-12-16 | **the hostile reader `CONTRIBUTING.md` asks for**: an agent (Claude) in a session and worktree of its own, which wrote neither revision. It had this note, both reviews and the tree at `b4ae373` (ABI 3.2). The same session made the mechanical edit of the row above first; that edit is not part of the read. Nothing was run: no test, no model, no QEMU | Read in full, sections 5.2, 6.3, 8, 11, 13 and 19 first, against `world.rs`, `sync.rs`, `scheduler.rs` (the IPC path, `cancel`, `timeout`), `scheduler/devices.rs`, `teardown.rs`, `allocate.rs`, `ipc.rs`, `timer.rs`, `kernel/src/process.rs`, `irq.rs`, `window.rs`, `abi`, and `docs/ipc.md` 4.13, `docs/locking.md` 3.8b, `docs/limits.md` 6. Eight findings that changed the text, below; three questions (28); verdict in 29. |
| 2026-12-16 | the owner | Decided the re-read's three questions as recommended (`docs/review-2026-12-15.md` 12j): a weak id with A4; revoking the notification's capability kills the queue; `BIND` in a note of its own before QB. Asked that a reader other than the re-reader read the re-reader's rewrites once. |
| 2026-12-16 | **a second hostile reader**: an agent (Claude) in a session and worktree of its own, which wrote neither revision and none of the re-read's text. It had this note, the owner's decisions through 12j and the tree at `4a2aa73` (ABI 3.3, with the DMA work merged). Nothing was run: no test, no model, no QEMU | Read in full; then A4 and "What `ENTER` keeps" (5.2), the signal's steps and the timer entry (11, P1 to P8), "always a party that works in steps" (13), 18.1 and sections 27 to 29, each against the code: `world.rs` and `timer.rs` whole; `sync.rs` (ranks); `scheduler.rs` (`ipc`, `signal`, `wait`, `cancel`, `timeout`, `lock_slow`, `end_if_stuck`, `has_deadlines`); `scheduler/devices.rs` (`interrupt`, the line); `teardown.rs` (`stop_thread`, `destroy_object`, `held_up`); `allocate.rs` (its account of a step, `cancel_allocation`); `object.rs` (references, the look-up, generations); `kernel/src/process.rs` (`expire`, `deliver`), `irq.rs`; `abi` (calls, features, statuses); `dma.rs` and `scheduler/dma.rs` (windows and their end); and `docs/locking.md` 3.8b, `docs/ipc.md` 4.13, `docs/limits.md` 6, `docs/realtime.md` 7, `docs/teardown.md` 9. Fourteen findings, below, all fixed in the text; the loom sketch of section 11 rewritten as five models; three questions (28, 7 to 9); verdict in 29. |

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

**What the hostile read of 2026-12-16 found, most serious first, and what
was done.** Each was fixed in the text by the reader; the fixes are new text
by one hand and are marked where they stand.

1. **A signal entered its section while holding the caller's capability
   table.** As built a plain `SIGNAL` holds its table for the whole call and
   the world lock ranks below every table. The second revision's step 2 is a
   rank violation and a deadlock against any exclusive holder, and dropping
   the table lets the notification's slot change hands. *Done:* the signal
   changes nothing, lets go, and starts again inside a section, in the order
   world, table, object (11).
2. **`ENTER`'s counted handle does not fit teardown.** `destroy_object`
   leaves no reference; a `DESTROY` of the queue's budget would have tripped
   its assertion or waited on the owner's CPU time. An owner stopped inside
   `ENTER` after the last capability was deleted dropped the last reference
   in a one-hold path with records still on other objects' lists. The owner
   and a `DESTROY` could end records of one queue at once on state the note
   called "one thread, no guard", and the owner's lock-free scans could read
   freed kernel memory. *Done:* rule A4; `ENTER` keeps an id, not a count;
   ending a record of a dead queue is an exclusive hold; whoever deletes the
   last capability always takes the steps (5.2, 13, 15, 19). Question 4.
3. **The timer path touched the queue with nothing held.** The ready word
   was ORed under a per-core timer lock that the queue's last step on
   another core does not take, and the section was entered afterwards.
   *Done:* the entry carries the queue's id and generation and the queue is
   reached only inside a section (11).
4. **A kill could miss an owner on its way to sleep.** `dead` was tested in
   one section and the wait made after it; a kill between finds no waiter.
   *Done:* the test and the wait are in one section (8, 13).
5. **Revoking the capability to the queue's notification left the queue
   signalling it.** Authority checked once and kept after revocation.
   *Done:* that revocation is a cause of death (13). Question 5.
6. **A dead queue's notification could be a stranger's.** A notification
   that is destroyed must be let go in that hold (`destroy_object` again),
   while the dead queue's records stay on other notifications; a signal
   there readied them and signalled a slot that may have been given to
   someone else. *Done:* the kill releases the notification; a signal passes
   over dead queues (11, 13).
7. **A queue could reserve every completion place and then sleep through
   its events.** With `f` at least the number of completion entries and all
   records `MULTI` waits, no `MORE` completion can ever be written and
   `ENTER` with `wait` 1 and no deadline never returns. It harms only its
   owner. *Done:* `QUEUE_CREATE` refuses fewer completion entries than twice
   `f` (4, 9). This is a new refusal and the owner may prefer to leave it to
   the library.
8. **`BIND` is not free for the fast path.** Section 18 says the fast
   path's conditions do not change. For the queue that is true; for `BIND`,
   which the note needs, it is not: a server that blocks through
   `REPLY_RECEIVE`'s fast path does not look at its bound notification.
   *Done:* a lock protocol for `BIND` is proposed in 18.1 with what it
   lacks. Question 6.

Smaller, all fixed in place: index tests are on wrapping differences (4);
the owner is a slot and a generation (4); P1 compares object ids, not slots
(11); every byte of a completion is written (7); the kernel-made
notification is charged and takes a slot (9); `ENTER` on a donated context
steps one client's work on another's time (9); a section is not "a store, a
fence and a load" as built, the fence is loom's (5.1); a signal's section
is a new longest shared section and belongs in L (19); DMA into queue pages
(16); a dead queue's parked records still close a notification to
`QUEUE_CREATE` and `INTERRUPT_BIND` (13). Not changed: section 9 says the
largest queue costs 18 kernel pages where its own table gives 17; 18 is a
safe bound and the number is to be measured anyway.

**What was tried and held.**

- *A1 to A3, for the pages.* No schedule found. Every path that sets `dead`
  or releases the memory was traced to an exclusive hold as built: `REVOKE`,
  `DELETE`, a `DESTROY` step, `stop_thread`, `retire` (through `lock_slow`),
  a domain's end. A memory object's frames do not change in its life (no
  call resizes one). The window is per core with interrupts masked
  (`kernel/src/window.rs`), and slot 1 is unused in `core/src` today.
- *Copy once.* Every user-written field is in the 64 bytes copied or in a
  register. The geometry is read once at `QUEUE_CREATE`. Nothing else is
  read from program memory, so there is no second look to race.
- *Overflow.* `uncollected + reserved` cannot exceed the array by the rule
  as written, `MORE` included. Sizes: 576 bytes and 3 window uses a section,
  193 frames, 16 records a page are right.
- *P1 to P7 under teardown*, apart from findings 2 and 6: a record leaves
  its list under that object's lock in every case; the counts of P4 (and
  now P8) are changed under the lock that links and unlinks.
- *The one-deep chain and the edge.* No lost wake-up found in "OR the ready
  word, then signal" against "swap, then wait", with the wait inside the
  section (finding 4).
- *A hostile owner.* It cannot hold up a `DESTROY` (after finding 2), cannot
  put more than one record on anyone's object, and pays for its own
  stretches. A charged, unstepped `ALLOCATE` pins only the budget it named.
- *A hostile writer of the arrays* gets the owner's authority and nothing of
  the kernel's; said in 5.4 and 16, and true.
- *The interrupt path.* Handlers only note the line; delivery and deadline
  expiry run from the run loop holding nothing (`irq.rs`, `process.rs`). So
  "never inside a section or a hold" is true, by structure and not by
  timing. P8 then removes the delivery case altogether.
- *Ordering.* In the design as it stands there is no cross-core access to
  the arrays to order; a thread that moves does so through the run queues'
  locks. The table "for the record" in 5.4 agrees with [20], which was
  fetched; the Intel manual, the Arm ARM and Rust's generated code were not
  read, as the note already says.

**Not checked by this read:** sources 1 to 19 and 21 to 25; the comparisons
of section 3; the admission arithmetic of `docs/realtime.md` section 8; the
line counts of section 23; any cost in nanoseconds. Nothing was executed.

**Still open, for whoever reads next.**

- The reader's own fixes (A4, the signal's steps, the timer entry, "always a
  party that works in steps", cause 4) have been read by nobody else.
- The model of section 11 is a sketch. Stage Q3 starts with it.
- `BIND`: section 18.1's four missing items.
- L4: the number that bounds a signal's section, and how a walk is resumed.
- All sizes and all nanoseconds are still estimates.

**What the second read of 2026-12-16 found, most serious first, and what
was done.** The re-read's four mechanisms (the id and A4, the signal that
starts again, the timer entry by id, the deleter that always works in
steps) were each attacked and each stands; none of the findings asks for
another design. Three are holes in what surrounds them that a hostile
program reaches (1 to 3), three are states the text did not have (4 to 6),
the rest are statements that were not true as written.

1. **Dead queues are not one a thread, and every bound of section 11 leaned
   on "one a thread".** A kill is one store and leaves the records on their
   lists; a thread with a dead queue may make another; so one program could
   leave a record on a notification for every queue it could pay for, and
   somebody else's signal walked them all in one section with interrupts
   masked (likewise the notification's destruction, a `REVOKE` reaching it,
   and a budget's last step). Section 13 said this was "no more than a live
   parked request does". *Done:* rule P9, a count the kernel keeps: 64 queue
   records a notification and a budget, the 65th completes `FULL` (11, 7,
   13, 16, 19). A new refusal: question 7.
2. **A queue's timer entry, kept by queue id, overflows the timer queue.**
   As built a core's timer queue is an array of one entry a thread slot and
   asserts it. Entries "never taken back", named by queue id, of queues made
   and killed one after another, each with a far deadline, fill it: a kernel
   panic from user mode. *Done:* the entry is kept under the owner's thread
   slot, as a second kind, replaced like a thread's; the array is twice the
   thread table (11, 19).
3. **The id of A4 can come round.** Generations are 32 bits from one
   counter. A program that keeps its own thread between two stretches of
   `ENTER` while 2^32 objects are made can have the thread's id name
   another thread's queue, and "found by id and generation" lets it in.
   *Done:* found means place, generation **and owner**; the timer's stale
   id is shown harmless; the thread's two ids (owned, inside) are told
   apart (5.2, 11, 16).
4. **The owner reads a record that a signal on another core is writing.**
   The re-read's ordering argument (the ready word) covers only records
   readied before the owner's swap; the scan after it meets records being
   readied in another section. *Done:* a record's state is an atomic word,
   written with release under the object's lock and loaded with acquire
   (15); model M2 fails without it.
5. **A wake of a thread blocked in `ENTER` answers the call, as built.**
   Every wake writes result registers and the thread returns to its
   program: with a notification's bits for a status, without the counters,
   and for a kill without ending its records. *Done:* such a thread is
   marked, and a wake makes it runnable in the kernel and sets nothing (8).
6. **A program asleep behind a `TIMEOUT` is ended as stuck.**
   `end_if_stuck` knows threads' deadlines only. *Done:* a flag in the
   owner's record while its queue has an entry armed (11, 19).
7. **"Each piece of work is inside a hold of the world lock" is not true of
   an in-line `SIGNAL`**, which holds its table only; and a request's hold
   may free the queue. A4 then had nowhere to keep the request's result.
   *Done:* the copy and the result of a request run in line are in the
   thread; what happens to a request copied before a kill and run after it
   is said (8).
8. **A4 said no one but the owner ends a live queue's record before
   `dead`**, while section 11 has a signal ready one and a budget's
   `DESTROY` drop its half-made frames. *Done:* "ended" and "marked" are
   told apart, and the frames so far, which the call as built takes out
   under a lock alone, are taken out in the section (5.2).
9. **"The `DESTROY` does not wait for the owner" is true of stretches, not
   of a chunk being zeroed.** *Done:* the record being zeroed is marked and
   ended by the owner's step 3, which the `DESTROY` waits for, as today
   (13, 16).
10. **A `DELETE` of the queue's own capability that ran in a record** is
    let go with the other records, and then nobody is the deleter. Nothing
    leaks, but "always a party" was said without it. *Done:* said, with the
    remedy section 7 already has (13).
11. **`ENTER` with a `wait` the array cannot hold and a `MULTI` wait in
    flight** sleeps through every event. *Done:* a row in section 8's
    table. The owner's own harm only.
12. **18.1: "the bits are never zero at delivery" is false** with two
    signallers, the second of which ends a later wait than the one it
    signalled for. B3 as written still wakes, so no thread is lost; the
    claim and the program's expectation were wrong. And a line's lock is
    taken before an object's, not "ranked above". *Done* in 18.1, for the
    note 12j.6 asks for.
13. **`TIMEOUT` had no completion status.** *Done:* `OK`. Question 9.
14. **Stale against the tree and the decisions.** Decision 12j was not
    written in (28 said "open"); `feature::QUEUE` was 256, which `DMA` took
    in ABI 3.3; section 16 called a DMA mapping "a mapping record", and as
    built it is a window with its own reference; section 19 lacked the DMA
    row `docs/realtime.md` gained; section 6.2 did not say whether the
    device and DMA calls are requests. *Done* in each place.

**What was tried and held** (second read).

- *The signal that starts again.* World, table, object is the order
  `lock_slow` takes them in, so the section taken first cannot deadlock
  with an exclusive holder that has raised the phase and wants the table:
  the signaller holds nothing while it waits. Nothing
  is changed in the first pass, so a capability gone by the second is the
  call's whole answer. The second pass cannot start a third. As built there
  are two places that signal (`scheduler.rs` `signal`, `devices.rs`
  `interrupt`) and no other.
- *P8 against a delivery that holds only its line's lock.* The count of
  bindings is raised before the binding is on the line and lowered after it
  is off; a delivery holds the line's lock from reading the binding to the
  last wake; parking tests the count under the lock that links. No schedule
  puts a queue record under an interrupt's walk.
- *The timer entry by id.* `expire` holds nothing and runs from the run
  loop (`process.rs`), on a core that is in no section, since a section
  does not span a stretch. A stale id finds nothing, a dead queue is left
  alone, and the worst a come-round id does is an empty `ENTER`.
- *A kill against the owner.* Asleep: one section for the test and the
  wait. Between a section and a hold: section 8, now said. In its own hold:
  the id. Stopped for good between stretches: nothing is owed by it, since
  it holds no count.
- *Always a party.* The object goes by the last capability or by its
  budget, and by nothing else: only capabilities count a queue. A deleter
  stopped half way leaves the capability being deleted for the next
  `DELETE`, `REVOKE` or the domain's end, as built. A domain's end leaves
  no record behind when the queue's capability is in that domain; when it
  is in another, the queue is a dead one that nobody ends, and P9 is what
  bounds it.
- *Accounting.* At most `f` + 2 places reserved against at least
  max(128, 2`f`) entries: one is always beyond the reservations. The
  counts of P4, P8 and P9 change under the lock that links.
- *The stale look-up itself.* In a section, against a place being filled
  by a shared `CREATE`: the case an existing loom test covers
  (`loom_a_stale_id_finds_nothing_while_its_place_is_filled_again`).

**Not checked by the second read:** the outside sources; sections 3, 17
and 20 to 24 beyond the lines changed; `docs/iommu.md`; `records.rs`
beyond its rings; the reservation branch (only `docs/realtime.md`); any
number in nanoseconds or lines. Nothing was executed.

**Still open, for whoever builds.**

- This read's own text (P9, the timer entry's slot, the owner test, the
  atomic state, the kernel wake, the stuck check's flag) has been read by
  nobody else. Question 8.
- The models M1 to M5 are a specification, not a result. Stage Q3's first
  commit is them, passing and failing as listed.
- The overrun notification and replenishment entries of the reservation
  work (11, "a fourth signaller").
- `BIND` (12j.6), L4's numbers, and every size and nanosecond, as before.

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

Three more, from the hostile read of 2026-12-16. **All three are decided**
(`docs/review-2026-12-15.md` 12j, 2026-12-16): the recommendation was taken
each time, and the text was already written for it.

4. **What `ENTER` keeps of its queue** (5.2, 13).
   (a) As now written: the queue's id; every touch of the queue's kernel
   object is inside a section or a hold (A4); a `DESTROY` of the queue's
   budget and the deleter of its last capability end the records and free
   the object without waiting for the owner.
   (b) As the second revision had it: a counted handle for the length of
   `ENTER`. Then `destroy_object` must wait for the owner to leave `ENTER`,
   or take the count from its thread record as it takes `Work::Destroy`'s,
   and the stopping hold must release it; the owner's scans stay lock-free.
   **Recommend (a).** It is the rule the kernel already follows for a
   half-made `ALLOCATE` ("seen at a step and never within one"), no teardown
   waits on another party's CPU time, and a stopping hold stays one store.
   The price is one look-up a section and the scans inside the section.
   **Decided: (a)** (12j.4).

5. **Revoking or deleting the capability a queue's notification was named
   through** (13, cause 4).
   (a) As now written: the queue dies, as it does when its memory's
   capability is revoked.
   (b) The queue lives on and keeps signalling: the right was checked at
   `QUEUE_CREATE`, as a budget's is.
   (c) The queue lives on but stops signalling; its owner must poll.
   **Recommend (a).** (b) keeps a right after revocation. (c) is a second
   half-alive state. A program that wants to drop the capability asks for a
   kernel-made notification (`NO_SLOT`).
   **Decided: (a)** (12j.5).

6. **`BIND`** (18.1).
   (a) Take section 18.1 as the starting proposal for `docs/ipc.md` 4.13,
   with its model and the fast path's rule to be settled in a short note of
   its own before stage QB; accept this note without it.
   (b) Hold this note's acceptance until `BIND` is designed.
   (c) Drop `BIND` from the plan: a server with parked requests gives
   `RECEIVE` a deadline or uses a second thread (section 18, "without
   `BIND`").
   **Recommend (a).** Stages Q0 to Q2 park nothing and do not need it; Q3
   works without it for programs that block in `ENTER` or `WAIT`.
   **Decided: (a)** (12j.6).

Three more, from the second read of 2026-12-16. **Open.** The text is
written for the recommended answer in each case.

7. **Dead queues' records on other parties' lists** (11, P9; finding 1).
   (a) As now written: at most 64 queue records on one notification and on
   one budget's list of destroyers; the 65th `WAIT` or `DESTROY` completes
   `FULL`.
   (b) No count; the rows of section 19 say "64 thread waiters and as many
   queue records as there are queues, live or dead, parked there", until
   L4's resumable walks.
   (c) A kill unlinks the queue's parked records itself: up to 256 unlinks
   in the hold that kills, 64 times that at a domain's end.
   **Recommend (a).** (b) lets a program that holds `WAIT` on a
   notification choose how long every signal of it takes, in the
   signaller's time and inside a section every exclusive holder waits for.
   (c) is what review item Q5 was about. (a) costs one comparison where the
   count is already read, and what it lets a hostile holder of `WAIT` do
   (fill the 64) the notification's owner undoes with one `REVOKE`.

8. **Does the second read's text need a reader before acceptance?** It is
   about two pages spread over sections 5.2, 8, 11, 13 and 15, again by one
   hand.
   (a) No: the owner reads the commit's diff and accepts; the models M1 to
   M5 are the first commit of Q3 and are the check that reading is not.
   (b) Yes: one more read of those pages, by the author or the re-reader.
   (c) Accept stages Q0 to Q2 now and the parked part (Q3) after its models
   pass.
   **Recommend (a), with (c) as what it means in practice.** Every finding
   but 3 and 7 touches only parked requests, which nothing builds before
   Q3, and the build plan already puts the models first there. Findings 3
   and 7 are one test and one place to keep two words. A third read by
   reading alone is the least likely thing to find what is left.

9. **What a `TIMEOUT` completes with** (6.2; finding 13).
   (a) As now written: `OK` when its instant has passed.
   (b) `TIMED_OUT`, as a request's own deadline gives and as io_uring's
   timeout does **(unverified, as in 6.2)**. A chain cannot then begin with
   a `TIMEOUT`.
   **Recommend (a).** Nothing is built on it before Q3, and it is one
   constant.

## 29. Ready for acceptance?

**Verdict of the second read of 2026-12-16: accept after question 7 is
answered; stages Q0 to Q2 as the text stands, stage Q3 with its models
first, as the build plan already has it.** Not "as it stands": this read
was asked to look once at four rewrites and found, around them, three
things a hostile program could reach (findings 1 to 3 of section 27). Not
"not yet": the rewrites themselves held, every finding is fixed in the text
by a rule or a sentence, and none asks for another design.

What the owner has to do:

1. **Answer question 7** (rule P9). It is a new refusal and a new use of
   `FULL`. The text is written for the recommended answer. If (b) is
   taken instead, sections 11, 13, 16 and 19 must say that a signal's walk
   has no bound today, and the answer for stage Q3 is "not yet".
2. **Answer question 8**: whether this read's two pages need a reader.
   The recommendation is no, because the remaining risk is the kind models
   find and reading has now twice not found: both reads added rules to the
   parked half of the design.
3. **Question 9** (`TIMEOUT`'s status) holds nothing; it is one constant
   before Q3.

What stands behind the verdict:

- Decisions 12c, 12g, 12i and 12j are all in the text, 12j now marked as
  decided (it was not).
- The four mechanisms the owner asked to have read were attacked and
  stand: A4 with the id (once "found" includes the owner); the signal that
  starts again in the order world, table, object; the timer entry that
  carries an id and is looked up in a section; the deleter and the
  destroyer that always end the records themselves.
- Everything the in-line queue (Q1) and the stepped requests (Q2) rest on
  was touched by two findings only (3 and 7; 8 to 10 are wording), and
  each is one test or one place to keep two words. Findings 1, 2, 4 to 6,
  11 and 13 exist only once requests park, which is Q3; 12 is `BIND`'s; 14
  is housekeeping.
- The loom models of section 11 are now written out as five, each with
  the breakages that must make it fail. They are owed, not run.
- The calendar day has passed (first committed 2026-12-15, `70d6993`).

What does not stand behind it, and should be read as such: nothing was
executed by any of the three reads; the parked half has had a rule added by
every reader so far; and the kernel will have a fourth signaller (the
reservation work's overrun notification) that this note has not met.

Left open by design, not blocking: `BIND`'s lock protocol and its fast-path
rule, in its own note with a model before QB (12j.6; 18.1 is its start,
with one claim of it corrected by this read); the models M1 to M5 (first
commit of Q3); the record's measured size (first commit of Q2); L4's
resumable walks and the number that replaces 64 in P9 and in a signal's
section (before Q3); which rule the overrun notification's signal takes
(whichever of the two works merges second); every cost in nanoseconds (Q1).

This section does not mark the note accepted. `CONTRIBUTING.md` leaves that
to the owner, in a commit that names the readers (section 27) and the date
the proposal was committed.
