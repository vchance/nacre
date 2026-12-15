# The kernel queue: batched, completion-based kernel operations

Status: **proposal**, 2026-12-15. Nothing here is built. It is the design that
owner decision 3 of `docs/review-2026-12-15.md` section 12a asked for: caller-
chosen destination slots now (being built separately), a per-thread submission
and completion queue for kernel operations designed now and built with the
limits work; `CALL` and `REPLY_RECEIVE` stay synchronous; the `user` library
is the stable interface and raw call numbers may change (decision 2).

Numbers marked *estimate* are derived, not measured. Facts about other systems
carry a source in section 22 or **(unverified)**. Where two designs are
viable the text says which is recommended and why; the five choices that need
the owner are in section 23, at the end.

Words used: a **request** is one entry on the submission side, a
**completion** one entry on the completion side, **ENTER** the one system call
that drives a queue, **in flight** a request the kernel has taken and not yet
completed.

## 1. Why

Four reasons, in the order they matter for Nacre. The first is not the one
usually given for such queues.

1. **Long operations hold the caller.** `ALLOCATE`, `DESTROY` and `REVOKE`
   are already done in bounded steps (`After::Work`, `core/src/scheduler.rs`
   and `scheduler/teardown.rs`, `allocate.rs`, `revoke.rs`), but the thread
   stays in the kernel until the last step: the system call is not answered
   and the program does not run. A supervisor that destroys a sandbox serves
   nothing else meanwhile unless it spends a thread on it (review 3.2).
   `docs/limits.md` L2 and L6 add more stepped calls (`MAP` and freeing of
   large objects, a domain's end of millions of slots), and make each of
   them longer. The kernel already has asynchronous operations; it presents
   them as synchronous ones.
2. **A thread waits in one place.** Today that is one endpoint, or one
   notification, or (with `BIND`, not in the ABI) both. There is no way to
   wait for "a doorbell, or this timeout, or that teardown finishing".
3. **Entry and exit are about to get expensive on some CPUs.**
   `docs/speculation.md` 4.1 puts work on every kernel entry or exit for
   several classes: VERW at every exit on parts with MDS-class bugs, the
   branch-history sequence at entry, and on AMD Zen 1 to 4 an IBPB at every
   entry, which that note says "ends the 150 ns null call on these CPUs".
   That cost is per trap, not per operation. A batch pays it once.
4. **Traps per job.** Spawning a program is, per `user/src/spawn.rs`, a
   `DOMAIN_CREATE`, then for each segment `ALLOCATE`, `MAP`, `DELETE`,
   `MAP_INTO`, `DELETE`, then a `DOMAIN_GIVE` for each capability,
   `THREAD_CREATE` and `THREAD_START`: 20 to 40 calls for a small program
   (*estimate*, by reading). At the 150 ns target for a null call that is 3 to
   6 µs of the 100 µs target for creating a domain, so on a CPU that needs no
   entry mitigation **batching alone is worth about 5%**. It is not the main
   argument and the design should not be judged by it. The exclusive world
   lock taken once per call (review 3.2) is a larger cost of spawning, and the
   queue does not remove it: section 13.

**The lowest-slot problem is gone, and the queue depends on that.** With
kernel-chosen slots a program could not write "create an endpoint, then derive
from it" in one batch, because it did not know the slot until the first call
returned (review 2.1). With caller-chosen destination slots a later request
simply names the slot an earlier one fills. No mechanism for passing one
request's result to the next is needed, and none is designed here.

What the queue does not do: it carries no payload data (rings do, `docs/ipc.md`
4.8), it does not replace `CALL` and `REPLY_RECEIVE`, and it adds no kernel
thread.

## 2. The design in one page

- A **queue** is a kernel object, made from a budget and a memory object the
  caller allocated. It belongs to one thread.
- The memory holds two arrays: requests (64 bytes each), which only the
  program writes and the kernel reads, and completions (32 bytes each), which
  only the kernel writes. The kernel reaches them one page at a time through
  its per-core window (`docs/no-direct-map.md`); it never maps them for good.
- **One call, `ENTER`,** hands over new requests and optionally waits for
  completions, with a deadline. The indices travel in registers. The kernel
  keeps its own copy of every index and of the sizes, and reads nothing from
  the shared memory but request entries, each copied once and then checked.
- A request is one of three kinds. **Inline**: done before `ENTER` moves to
  the next request; this is most calls. **Stepped**: bounded steps of work on
  the owner's CPU time, taken while the owner is inside `ENTER`, so several
  long operations interleave and the program gets control back between
  slices. **Parked**: waiting for an event (a notification, a time); the
  event's own path marks it ready.
- **Completions are written by the owner thread only**, during `ENTER`. An
  event on another core sets a bit in kernel memory and wakes the owner or
  signals the queue's notification. So queue memory is touched by one thread
  on one core at a time, and the queue needs no lock. (The alternative, any
  core writing completions directly as io_uring does, is question 2.)
- Kernel memory for a queue is fixed when it is made and charged then. A
  request is taken only if there is already room for its completion. Nothing
  is allocated at submission and nothing can overflow.
- Synchronous calls stay. Every operation exists once in the kernel; the
  synchronous call and the queued request are two ways in.

## 3. What others do

| System | Model | Taken | Not taken |
|---|---|---|---|
| **Linux io_uring** | Two rings shared between program and kernel, mapped from kernel memory. The program advances the submission tail and the kernel the completion tail [1]; indices are masked with the ring's size mask [1]. `io_uring_enter` submits and can wait for `min_complete` completions [2]. `user_data` is "passed unchanged from submission to completion" [1]; `res` holds the result or `-errno` [1]. `IOSQE_IO_LINK` chains requests: an error breaks the chain and the rest complete with `-ECANCELED`, and chains "are not supported across submission boundaries" [2]. Registered files and buffers avoid per-request lookups [2]. `IORING_OP_ASYNC_CANCEL` cancels by `user_data` [2]; `IORING_OP_LINK_TIMEOUT` bounds a linked request [2]. `IORING_SETUP_SQPOLL` starts a kernel thread that polls the submission ring [1]. Completion overflow is a special case with its own errors (`EBUSY`, `EBADR`) [2]. | The shape: request and completion arrays, a tag echoed back, one call that submits and waits, links with cancel-the-rest, cancel by tag, a timeout as an operation. | Rings in kernel memory (ours is the caller's budgeted memory). A kernel polling thread (no kernel threads here). Completions written from any context (question 2). Overflow lists (section 9 makes overflow impossible). Hundreds of operation codes: io_uring's size is its known cost. Google reported that 60% of the exploits submitted to its kernel bug bounty in 2022 targeted io_uring and turned it off in ChromeOS, for Android apps and on its production servers [3]. The lesson taken: few operations, each the same code as its synchronous call, and no second implementation. |
| **seL4 (MCS)** | One operation per trap. Reply objects hold the reply capability and track donation; a passive server runs on its caller's scheduling context [4]. Long operations (deleting objects with derived objects) poll for interrupts at preemption points and, if one is pending, return to user level so that the call is executed again [5]; some long operations are still not preemptible in the default configuration [6]. That seL4 has no batched or completion interface is **(unverified: an absence, from memory of the manual)**. | Restartable long operations, which Nacre has as `After::Work`; reply objects and donation (`docs/ipc.md`). | Restart by re-executing the call from the program, which keeps the caller occupied exactly as today. |
| **Fuchsia (Zircon ports, FIDL)** | `zx_object_wait_async` registers interest in signals on any object and returns at once; packets are queued on a port and read with `zx_port_wait`, one packet per call, with an absolute deadline; a packet carries a `key` chosen at registration [7][8]. FIDL messages go over channels, at most 64 KiB each, with larger ones proposed to overflow into a memory object [9]. That FIDL's dispatchers sit on ports is **(unverified here; inferred from the async wait calls in the C++ transport)**. | The key (our tag). "Wait for any of many objects" as one object a thread waits on. Absolute deadlines. | Kernel-allocated packets: a port's queue is kernel memory per event. One packet per trap. Ports wait for events only; operations are still one call each. |
| **Windows I/O ring** | `CreateIoRing` makes a submission and completion queue pair; the submission size is rounded to a power of two and the completion queue is at least twice as large [10]. `BuildIoRing…` calls queue entries in user mode and `SubmitIoRing` submits them and optionally waits for a number of completions [10]. The queues are a section the kernel maps into both system and user space; a completion carries `UserData`, a result code and an information word; files and buffers can be pre-registered [11]. Whether the user view of each queue is read-only is **(unverified)**. | Completion array larger than the request array by default. | Kernel-owned queue memory. |
| **NVMe** | Queues in host memory, read and written by the device. A command is 64 bytes and a completion 16 [12]. The host tells the controller the new tail by **writing the value to a doorbell register**; a completion carries a phase bit that flips each pass so the host can tell new entries without a shared index [12]. Up to 65 535 I/O queues, so that each core can have its own pair [13]. The largest queue size is commonly given as 65 536 entries; a Linux developer reads the capability field as 15 or 16 bits and disputes it **(unverified; the specification was not read)** [14]. | **Indices travel with the doorbell, not in shared memory**: `ENTER` carries the tail in a register. One queue pair per thread of execution. 64-byte requests. | The phase bit: we return the completion tail in a register instead. |
| **Redox** | System calls go to user-space scheme servers. A "Redox-flavoured io_uring" was drafted in 2020 with kernel-managed single-producer, single-consumer rings [15]; a funded project (2025-06 to 2026-10) is adding ring buffers between drivers, services, the kernel and applications and measuring them [16]. Whether either is in the mainline kernel today is **(unverified)**. | Nothing specific; it confirms that a Rust microkernel aimed at real machines has arrived at the same need. | |
| **FlexSC** (research, 2010) | "Exception-less system calls": requests are written to a shared page and the kernel runs them in batches; the paper separates the direct cost of a trap (the mode switch) from the indirect cost (pollution of processor caches) and reports large gains for server programs [17]. | The measurement that the indirect cost matters, which is reason 3 of section 1 in an older form. | Kernel worker threads that run the calls on other cores. |

## 4. The queue object

**Making one.** `QUEUE_CREATE(budget, memory, geometry, notification, badge,
destination slot)`. `budget` needs `SPEND` and pays for the kernel's part
(section 9). `memory` is a memory object of RAM with `READ` and `WRITE`, of
exactly the size the geometry asks for; device memory is refused (`INVALID`),
since reading device registers has effects. `notification` is optional
(`NO_SLOT`), needs `SIGNAL`, and is signalled with `badge` when a parked
request becomes ready (section 7). The new capability lands in the slot the
caller chose.

**Who owns the memory.** The caller. It allocates the memory object from its
own budget with `ALLOCATE` and maps it in its own domain with `MAP`, as it
would for a ring. The queue keeps a reference to the object and records its
use of it the way a mapping is recorded: as a record under the capability it
was made through (`docs/limits.md` 4.2). So the same three things that remove
a mapping remove the queue's hold on the memory, and each makes the queue
**dead** (section 11): `REVOKE` reaching that capability, the object's
destruction with its budget, and deletion of the queue.

*Recommended over* kernel-allocated queue memory mapped into the caller
(io_uring, Windows): the pages are then sandbox frames on the caller's budget
like any other, the kernel's map does not grow, and the no-direct-map rule is
kept in its present form. The cost is that the kernel must reach the pages
through the window, section 5.

**Who may use it.** The thread that made it, and no other: `ENTER` by another
thread answers `NOT_PERMITTED`. One queue per thread in the first version.
*Recommended over* a queue shared by a domain's threads: with one producer
and one consumer per array there is no lock in user memory (which the kernel
could not trust) and none in the kernel; and two creations in one shared
queue do not commute, which is the scaling objection the review made to
lowest-free slots [18]. A program that wants parallel kernel work gives each
thread a queue. Question 4.

**Geometry.** One word: request pages `s` and completion pages `c`, each a
power of two, and the number of in-flight records `f`.

| | Smallest | Largest | Entries |
|---|---|---|---|
| Request array | 1 page | 64 pages | 64 a page: 64 to 4 096 |
| Completion array | 1 page | 128 pages | 128 a page: 128 to 16 384 |
| In flight, `f` | 0 | 256 | records in kernel memory |

The memory object is `s + c` pages: the request array from offset 0, the
completion array from the first page boundary after it. Both entry sizes
divide 4 096 and both arrays start on a page boundary, so **no entry crosses a
page** and one window mapping reaches a whole entry. Entries are aligned to
their size; all fields are little-endian and naturally aligned. The smallest
queue is two pages, 8 KiB, of the caller's memory.

**No header page.** The sizes are fixed at creation and kept in the kernel
object. The indices are kept in the kernel object and passed in registers.
There is nothing in shared memory that tells the kernel where anything is, so
there is nothing there to corrupt. The `user` library keeps its copies in its
own memory.

**Indices and wraparound.** Four free-running unsigned 32-bit counters:

| Counter | Advanced by | Kept by | Told to the other side |
|---|---|---|---|
| request tail | program, after writing requests | library | argument of `ENTER` |
| request head | kernel, as it takes requests | kernel object | result of `ENTER` |
| completion tail | kernel, as it writes completions | kernel object | result of `ENTER` |
| completion head | program, as it reads completions | library | argument of `ENTER` |

An entry's place is `counter & (n - 1)`, where `n` is the array's entry count
from the kernel object, a power of two. Counters wrap at 2^32 by ordinary
wrapping arithmetic; `n` is at most 2^14, so `tail - head` (wrapping) is always
the true number of entries. `ENTER` checks, on the values in its registers:
`0 <= tail - kernel_head <= n` for requests, and `completion_head` between the
last value it was given and the kernel's completion tail. A value outside
those answers `INVALID` and changes nothing; it does not end the thread.

## 5. Reading and writing the memory

### 5.1 The rule (the exception to "the kernel does not read sandbox memory")

The review asked that this be decided as a rule and not case by case (3.2).
Proposed, as question 1:

> The kernel reads program memory in two places only: the bytes of a `WRITE`,
> and request entries of a queue the calling thread owns. It writes program
> memory in one place besides zeroing and loading: completion entries of that
> queue. In each case it goes through the per-core window, one page at a time,
> with raw pointers and volatile accesses, never a Rust reference. It copies a
> request out once and uses only the copy. It never follows an address or an
> offset found in program memory, and it never reads back what it wrote.

What the rule keeps true: no kernel mapping of a sandbox frame outlives one
`with_window` call, on one core, with interrupts masked
(`docs/no-direct-map.md` section 7), so what a speculative gadget in the
kernel can reach is unchanged except for the one page under the window at
that instant, which belongs to the calling program.

**No fault is possible.** The kernel uses the frames the queue recorded at
creation, not the program's addresses. If the program unmaps the memory from
its own address space, the kernel is unaffected and the program faults on its
own next access, like any fault. So the queue needs no `RECOVER` range and no
guarded copy in the kernel.

**Cost.** One window use is a page-table entry written and a local TLB
invalidation (`invlpg`, or `tlbi vaae1`). An `ENTER` that takes a few requests
and writes a few completions uses the window twice, more only when a batch
crosses a page. Tens of nanoseconds each on current cores *(estimate, not
measured)*. The window has two slots a core; the queue uses slot 1 so that an
operation which itself uses slot 0 (zeroing, `WRITE`) cannot collide if the
two are ever nested.

### 5.2 Copy, then validate

For each request: map the page, copy the 64 bytes to the kernel stack with one
volatile read per word, unmap; from then on only the copy is used. Checks are
made on the copy: operation code known, reserved fields zero, flags known,
link structure sound, then the operation's own checks, which are those of the
synchronous call. A program that rewrites a request while the kernel copies it
gets some mixture of the bytes it wrote, which is a request it could have
written outright. This is the rule the ring library already follows for a
hostile peer (`ring/src/lib.rs`), and the one Linux enforces with `READ_ONCE`
on request fields; double reads of fields in shared request memory were still
being found and fixed there in 2025 and 2026 [19], which is the argument for
copying the whole entry once and not field by field.

A bad request is **not** an error of `ENTER`. It gets a completion with
`INVALID`, and the batch goes on (subject to links, section 6.3).

### 5.3 Ordering and the memory model

**In the recommended design there is no concurrent access to order.** The
owner thread writes requests in user mode; the kernel reads them inside the
owner's own `ENTER`, on the core the owner is running on. The kernel writes
completions inside that `ENTER`; the owner reads them after it returns. The
request tail and the completion head are register values. Between the write
and the read lies a kernel entry or exit on the same core, or, if the thread
moved to another core in between, the scheduler's lock, whose release and
acquire order everything before and after. So:

| Access | By | Required |
|---|---|---|
| write a request | owner, user mode | plain stores; done before the `ENTER` that passes the new tail |
| read a request | kernel, in the owner's `ENTER` | volatile reads into a copy; no barrier |
| write a completion | kernel, in the owner's `ENTER` | volatile writes; no barrier |
| read a completion | owner, after `ENTER` returns | plain loads |

The library still treats the arrays as shared memory in Rust's sense: it
reaches them through raw pointers or atomics with `Relaxed`, never `&` or
`&mut`, because the kernel writes them outside Rust's view.

Another thread of the domain, or another domain that maps the same memory
object, may read or scribble on the arrays. That thread gets no ordering
guarantee, and what it writes into the request array is run with the owner's
authority when the owner next enters. A program that shares its queue memory
has given its authority away; the library never does, and section 14 says why
the kernel does not try to prevent it.

**If completions are ever written from another core** (question 2, option b)
or a kernel-side poller is added, the rules become those of a single-producer,
single-consumer ring, and the layout above is chosen so that this can be added
without moving anything: a header page would be added in front, with one
counter per 64-byte line. For the record, the exact rules would be:

| Step | Rust ordering | x86-64 | AArch64 |
|---|---|---|---|
| Producer writes the entry, then publishes its tail | `store(Release)` | plain `mov` (stores are not reordered with other stores) | `stlr`, or `str` followed by `dmb ishst` |
| Consumer reads the tail, then the entry | `load(Acquire)` | plain `mov` | `ldar`, or `ldr` followed by `dmb ishld` |
| Consumer publishes its head | `store(Release)` | plain `mov` | `stlr` |
| Sleeper sets "wake me", then re-checks the tail; waker publishes the tail, then checks "wake me" | on each side `store`, `fence(SeqCst)`, `load` | `mfence` between them, or make the store a locked instruction (`xchg`, `lock or`) | `dmb ish` between them |

The last row is the store-then-load pattern of the ring doorbell
(`docs/ipc.md` 4.8) and of the world lock (`docs/locking.md` 4.1). It is the
only one that needs a full barrier, and on x86-64 the only one that needs any
instruction at all: x86 lets a load pass an older store to a different address
that is still in the store buffer, and nothing else. The instruction mappings
are the published C++11 ones (`mfence` and `dmb ish` for a sequentially
consistent fence) [20]; that current compilers emit `stlr` and `ldar` on
AArch64 for release and acquire is **(unverified: from memory of compiler
output; check the disassembly when it is built)**, and the x86 statement is
**(unverified against the Intel manual; standard, from memory)**. The
recommended design needs none of this, which is one of the reasons it is
recommended.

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

Flags:

| Flag | Meaning |
|---|---|
| `LINK` | The next request starts only when this one has completed with `OK`. Otherwise the rest of the chain completes with `CANCELLED` and is not run. |
| `QUIET` | No completion is written if this request ends `OK`. Failures are always written. For batches where only the last answer matters. |
| `WIDE` | Reserved (stage Q4): the next entry holds eight more words, for operations that need more than six. |

Unknown flag bits answer `INVALID`, so that they can be given meaning later.

**Slots.** Every operation that makes a capability takes its destination slot
as an argument, exactly as the synchronous call does after decision 3. That is
the whole mechanism for using one request's result in the next.

**Deadline.** Every stepped or parked operation takes an absolute deadline in
`a5`, on the kernel's monotonic clock, `NEVER` for none, as every blocking
call does. Section 8.

**No pointers.** No argument is an address in the program that the kernel
reads or writes. (`MAP` takes an address to map at; that is a number given to
the page-table code, as now.)

### 6.2 Operations

Operation codes are their own small numbering (`abi::queue::op`), not the
system-call numbers, which decision 2 lets change. Each is the same kernel
function as its call, with the same rights checks and the same answers.

| Kind | Operations | When |
|---|---|---|
| **Inline** | `NOP`; `CREATE`, `DERIVE`, `DELETE`, `SPLIT`; `MAP`, `MAP_INTO` of at most 512 pages; `DOMAIN_CREATE`, `DOMAIN_GIVE`, `DOMAIN_END`, `DOMAIN_CEILING`; `THREAD_CREATE`, `THREAD_START`, `THREAD_STOP`; `CONTEXT_SET`, `CONTEXT_BIND`; `FAULT_HANDLER`; `SIGNAL`; `INTERRUPT_ACK`; `CANCEL` | Q1 (`CANCEL` Q2) |
| **Stepped** | `ALLOCATE`, `DESTROY`, `REVOKE`; then with limits L2 and L6 the large `MAP`, `MAP_INTO`, the freeing `DELETE`, a domain's end | Q2, then as each is built |
| **Parked** | `WAIT` (once, or `MULTI`: a completion each time bits arrive, until cancelled), `TIMEOUT` (completes `TIMED_OUT` at a given time) | Q3 |
| **Later** | `SEND` with deadline 0 and `REPLY`, with capabilities, through `WIDE` entries | Q4 |
| **Never** | `CALL`, `REPLY_RECEIVE` (owner decision); `RECEIVE` (section 16); `EXIT`, `THREAD_EXIT` (they do not return); `VERSION`, `CLOCK`, `WRITE`, `DOMAIN_INFO` (nothing to gain); `QUEUE_CREATE`, `ENTER` | |

Device, interrupt and port claims enter the world lock exclusively and are
rare; they can be requests, but nothing is gained and they come last.

### 6.3 Order

- Requests are **taken** in array order, and inline requests are **done** in
  array order. A batch of inline requests behaves exactly like the same calls
  made one after another, with nothing of the caller's in between.
- A stepped or parked request does not hold up the requests after it, unless
  it has `LINK`. So a long `ALLOCATE` and the ten small requests behind it do
  not wait for each other.
- A **chain** is a run of requests each with `LINK` but the last. It is
  strictly sequential, whatever kinds are in it. A chain must lie within one
  `ENTER`'s batch (as io_uring requires [2]): if the batch ends on a request
  with `LINK`, that request is taken as the end of its chain.
- A chain broken half way leaves what was done: there is no rollback across
  requests. The idiom for spawning is the one programs already use: make the
  child's budget first, and on any failure `DESTROY` it.

*Recommended over* "sequential unless marked parallel": most kernel requests
are inline, so order is already total for them; and a parked `WAIT` that held
up everything behind it would be a trap for every user. This is io_uring's
choice, so the rule is one people know. Not taken from io_uring: hard links
(continue after failure) and drain; no use is known yet.

## 7. Completions

32 bytes, 128 to a page.

| Offset | Size | Field | |
|---|---|---|---|
| 0 | 8 | `tag` | from the request |
| 8 | 4 | `status` | an `abi::status` code |
| 12 | 2 | `flags` | `MORE`: further completions with this tag will follow (a `MULTI` wait). `PARTIAL`: the operation stopped early and `r0` says how far it got. |
| 14 | 2 | reserved | 0 |
| 16 | 16 | `r0`, `r1` | result words of the operation |

**Errors at three levels, kept apart.**

1. `ENTER`'s own status: `NO_CAPABILITY`, `NOT_PERMITTED` (not the owner),
   `GONE` (the queue is dead), `INVALID` (indices out of range),
   `TIMED_OUT` (the deadline passed before `wait` completions were there; the
   results are still valid). Nothing else.
2. A request that fails its checks: a completion with `INVALID`.
3. The operation's answer: the status the synchronous call would give.

One code is new: **`CANCELLED`**, which `docs/ipc.md` 4.4 already names and
`abi` does not yet have. It means: not run because an earlier request in the
chain failed; or stopped by `CANCEL`; or stopped because the queue died.

**Partial results.** Each stepped operation says what stopping early leaves:

| Operation | Stopped early (cancel, deadline, queue death) | Completion |
|---|---|---|
| `ALLOCATE` | Nothing: frames freed, charge refunded, no object (as today when it is dropped half way, `allocate.rs`) | `CANCELLED` or `TIMED_OUT` |
| `REVOKE` | What was deleted stays deleted; the rest stays | `PARTIAL`, `r0` = capabilities and mappings removed |
| `DESTROY` | The budget stays dying; nothing can be charged to it; a later `DESTROY` by any holder goes on (`docs/teardown.md` decision 2) | `PARTIAL`, `r0` = steps done |
| large `MAP`, `MAP_INTO` (L2) | The mapping record and the pages mapped so far are removed (`docs/limits.md` 4.1) | `CANCELLED` or `TIMED_OUT` |
| freeing `DELETE`, a domain's end (L2, L6) | Cannot be undone; continues from where it is when asked again, or is finished by teardown | `PARTIAL` |

**When they are written.** By the owner thread, inside `ENTER`: for an inline
request as soon as it is done; for a stepped one at the step that finishes it;
for a parked one at the first `ENTER` after its event. The program never sees
the completion array change except across its own `ENTER`.

**How the owner learns that a parked request is ready** when it is not inside
`ENTER`: the event's path signals the queue's notification with the badge
given at creation. That is one atomic OR, and a wake-up only if a thread
waits. A server that already waits on a notification for its ring doorbells
gives the queue a badge on the same one, and so still waits in one place
(`WAIT`, or `RECEIVE` with `BIND`). It then calls `ENTER` with `wait` 0 to
collect. If the owner is blocked inside `ENTER`, it is woken directly.

The price of this choice is one trap to collect completions of parked
requests, where io_uring's reader needs none. Section 10 and question 2 weigh
it.

## 8. Entering the kernel

One call.

| | |
|---|---|
| `ENTER` in | w0 queue, w1 request tail, w2 completion head, w3 deadline, w4 `wait` |
| out | status, request head, completion tail, requests in flight |

`wait` is how many completions the caller wants to find between its
completion head and the returned tail before the call returns; `deadline` is
absolute, 0 for "do not block or step", `NEVER` for none, as in every other
call.

What it does, in order:

1. **Check** the capability, the owner and the indices. Note the caller's
   completion head: that frees completion places.
2. **Flush**: write completions for parked requests whose events have
   happened.
3. **Take** new requests, one at a time, each only if a completion place and
   (for stepped or parked ones) an in-flight record are free. Inline ones are
   done and completed. Stepped ones take their first step. Parked ones are
   put on what they wait for. Requests that cannot be taken yet stay in the
   array; the returned request head says how far the kernel got. That is
   back-pressure, not an error.
4. If the completions ready are at least `wait`, or the deadline is 0:
   **return**.
5. Otherwise **work**: take one step of one stepped request, round robin,
   flush, and go to 3 (requests held back by a full in-flight table or by
   links may now start). With no stepped request in flight, **block** until an
   event readies a parked one or the deadline passes.

Between any two requests in step 3 and any two steps in step 5 the thread is
left as a `DESTROY` leaves it today (`After::Work`): no lock held, the core
takes its interrupts and may preempt the thread, and the call goes on from
kernel state, not by running the instruction again. So an `ENTER` of 4 096
requests is 4 096 short holds, not one long one.

**Giving work a time slice.** `wait` larger than what can complete, with a
deadline a millisecond away, means "work on what is in flight for one
millisecond, then give me control". A deadline of 0 never steps beyond each
new request's first step.

**The notification-driven wake** is section 7's: the thread sleeps wherever
it likes on the queue's notification, and enters to collect.

Rejected: a mode in which a kernel thread polls the request array so that no
call is needed (io_uring's `SQPOLL` [1]). The kernel has no threads of its own
and no CPU time that is not some program's (`docs/teardown.md` decision 2:
"no kernel background task").

## 9. Budgets and kernel memory

**Fixed at creation, charged at creation, to the budget named.** A queue is:

| Part | Size (*estimates*) |
|---|---|
| the record: owner, sizes, four counters, the notification, the ready bits | about 128 bytes |
| the frame numbers of its `s + c` pages, so that no page list is walked per access | 8 bytes a page: 16 bytes smallest, 1.5 KiB largest |
| `f` in-flight records, each with the tag, the operation's state (what `Thread::work` and `Scheduler::making` hold today), the links for waiting on an object and on a timer | about 128 bytes each |

A queue with 16 in-flight records fits in one kernel page; the largest (256
records, 192 pages) takes about nine. After limits L1 that is charged to the
one account; until then to both counts, as a chunk is.

**Nothing is allocated when a request is submitted.** The three things a
request can need already exist:

- *a completion place*: a request is taken only while `in flight + completions
  not yet collected < completion entries`. The kernel computes "not yet
  collected" from the completion head the program last passed, which can only
  be behind the truth, so the kernel only ever under-uses the array. **The
  completion array cannot overflow**, and there is no overflow list in kernel
  memory, the part of io_uring that needed `EBUSY`, `EBADR` and a feature
  flag [2]. A `MULTI` wait writes its next completion only when a place is
  free; until then its bits stay pending in the notification, where they are
  not lost.
- *an in-flight record*, for stepped and parked requests: `f` of them, or the
  request waits in the array.
- *whatever the operation itself allocates*: charged exactly as the
  synchronous call charges it, to the budget the request names, before or as
  it is taken. `ALLOCATE` charges its whole cost at its first step, as now.

So the kernel memory a program can make the kernel hold through a queue is
bounded by what the program paid at `QUEUE_CREATE`, plus what its operations
are charged for. A program with many threads pays for many queues.

**CPU time.** Every inline request and every step runs on the owner thread,
on its scheduling context, and is charged to its reservation like any time in
the kernel on its behalf (`docs/realtime.md` section 8). An event that readies
a parked request costs the signaller what waking a waiting thread costs it
today: constant, no window use, no write to anyone's memory.

**The request and completion pages** are the program's own memory, on its
budget, by construction.

## 10. Inline, stepped, parked: where the work runs

| | Runs | On whose time | Blocks later requests |
|---|---|---|---|
| Inline | to the end, in `ENTER`, in order | the owner's | until done (it is short) |
| Stepped | a bounded step at a time, in `ENTER`, interleaved with other stepped requests | the owner's | only its chain |
| Parked | not at all: it waits; the event's path marks it ready | the event's path pays a constant | only its chain |

**"Asynchronous" here means interleaved on the caller's own CPU time, not
done by someone else.** A supervisor that submits a `DESTROY` gets its thread
back between slices and can serve its endpoint and its rings; it does not get
the teardown done in parallel on another core. A program that wants that uses
a second thread, with its own queue and its own reservation, as it would
today. This is deliberate:

- It is the owner's standing decision for teardown: the caller does the work,
  in bounded, preemptible steps, on its own time, with no kernel background
  task (`docs/teardown.md` decision 2).
- CPU time stays honest. Work done by a kernel worker has to be charged to a
  reservation and scheduled at a deadline; doing it on the thread that asked
  gets both right with no new mechanism.
- The queue's state is then touched by one thread, which is what makes
  sections 5.3 and 13 short.

*The alternative*, steps taken by the kernel whenever the owner's core is idle
or while the owner is blocked in `RECEIVE` or `WAIT`, gets work done sooner
for a thread that would otherwise sleep. It makes a thread both "waiting on an
endpoint" and "running", which the same-core fast path's test (the partner is
parked) does not allow for. Not in the first version; question 3.

**A single-threaded server with a long operation in flight** stays responsive
like this: while stepped work is in flight it alternates a short slice
(`ENTER` with a deadline some hundreds of microseconds away) with `RECEIVE`
at deadline 0. That is not idle polling: the thread has CPU work to do for as
long as the loop runs, and the extra cost is one trap per slice. Once nothing
stepped is in flight it blocks in `RECEIVE` as it always did, with the
queue's notification bound. Its callers wait at most one slice, and their
calls take the general path while it is working, since it is not parked.

## 11. Cancellation, deadlines, and the queue's death

**`CANCEL(tag)`** is an inline request. It finds the in-flight request with
that tag (a scan of at most `f` records; the oldest, if several) and stops it:

- a parked one is taken off what it waits for, under that object's lock, with
  the wait-epoch check that every wake already uses (`docs/ipc.md` 4.12): if
  its event got there first, the cancel finds it already ready and the
  request completes normally;
- a stepped one is between steps by construction, because the cancel runs on
  the only thread that takes its steps. What is left is section 7's table;
- an inline one is never in flight.

The cancelled request completes with `CANCELLED` (or `PARTIAL`), and `CANCEL`
itself with `OK`, or `GONE` if nothing in flight has the tag. A flag cancels
everything in flight.

**Deadlines** come in three places, all absolute:

- `ENTER`'s bounds the call, not the requests.
- A stepped or parked request's own (`a5`): when it passes the request ends as
  if cancelled, with `TIMED_OUT`. A parked request uses a timer entry in its
  in-flight record, so timers too are paid for at creation. A stepped request
  is checked at each step; it is on the owner's time, so "late" means the
  owner did not give it time.
- `TIMEOUT` as a request of its own, for an event loop's next timer.

Not taken: io_uring's separate link-timeout request [2]. A deadline field on
the request does the same in one entry.

**The queue dies** when its capability's last reference goes, when the memory
it was made on is revoked or destroyed, when its budget is destroyed, and when
its owner thread ends. Then:

- `ENTER` answers `GONE`.
- Every in-flight request is ended as if cancelled, but **no completion is
  written**: there may be nobody to read it, and the memory may no longer be
  the program's.
- Ending them is bounded work done by whoever caused the death, in its own
  steps: one in-flight request a step, exactly as a `DESTROY` step today drops
  one half-made `ALLOCATE` (`docs/teardown.md`, "Steps"). Parked ones are
  unlinked from what they wait on before the record is freed, so nothing is
  left pointing at it (the rule `docs/limits.md` section 6 sets for threads).

## 12. Revocation, teardown and faults

**Revocation.** A request names slots; the capability is looked up when the
request **starts**, which for a linked request is later than when it was
submitted. That is what lets a chain name a slot an earlier request fills, and
it means a capability revoked before the request starts gives
`NO_CAPABILITY` or `GONE`, as a call made at that moment would. After it
starts:

- a stepped request holds what its call holds today and checks what its call
  checks: `ALLOCATE` remembers the slot and the capability's id and answers
  `GONE` if it has left the slot; `REVOKE` goes on only while the slot still
  holds the same capability (`docs/revocation.md`, "`GONE`"); `DESTROY` holds
  a reference to the budget;
- a parked `WAIT` is found the way a queued send through a revoked capability
  is found today, by the capability's id (`Parcel::via`,
  `docs/revocation.md`), and completes with `GONE`;
- a capability already moved or derived by a completed request is in the
  derivation tree like any other.

A revocation of something a request in a chain depends on breaks the chain at
that request; the rest complete `CANCELLED`.

**Teardown of the caller mid-flight.** The owner thread can be ended at a step
boundary (`THREAD_STOP`, its domain's end, a `DESTROY` of what pays for it),
never within a step: these are exclusive holders of the world lock, and steps
are shared or exclusive sections of it, so the argument is the one
`allocate.rs` makes today ("seen at a step and never within one"). The queue
then dies as in section 11. What each operation leaves is section 7's table,
and it matches today: a half-made `ALLOCATE` is undone, a `DESTROY` is
finished by any other holder of the right or by the teardown that is ending
the caller, a `REVOKE` stops.

A `DESTROY` request whose budget pays for the owner itself behaves as the call
does: everything that can be done without the caller first, then the last of
it in one go, and the thread is gone with no completion.

**Faults.**

- The kernel cannot fault on queue memory (section 5.1).
- A thread that faults in user mode stops and waits for its handler
  (`docs/faults.md`). Its queue is untouched: parked requests stay parked and
  their events are noted; stepped requests make no progress, because nobody
  is entering. If the handler resumes the thread, it carries on; if it ends
  the thread, the queue dies.
- A fault is still delivered as a message on the fault endpoint and received
  with `RECEIVE`. A supervisor that wants fault messages and completions in
  one wait binds the queue's notification.
- A request cannot produce a fault. A bad argument is a status.
- Memory removed from another program by a queued `REVOKE` or `DESTROY` makes
  that program fault on its next touch, exactly as the synchronous calls do.

## 13. Locking

**The queue has no lock.** Its record, its counters, its in-flight table and
its pages are touched only by the owner thread executing in the kernel on the
core it currently runs on. Three things reach it from elsewhere, each without
a lock of its own:

| From outside | How |
|---|---|
| An event readies a parked request (a `SIGNAL` on another core, a timer) | Under the lock of the object waited on, where the record is linked as a waiter beside thread waiters: the event's result is stored in the record and one bit is set in the queue's atomic ready bits; then the owner is woken (thread lock, run queue, as any wake) or the queue's notification signalled. Ranks as today: object, then thread, timer, run queue (`docs/locking.md` section 5). |
| The queue is killed (thread end, revoke, teardown) | By an exclusive holder of the world lock, which no step overlaps. |
| A half-made `ALLOCATE`'s frames are taken by a `DESTROY` | The `making` lock, as built, moved from the thread to the in-flight record. |

**Each request takes what its call takes**, and enters the world lock in the
mode its call uses: shared for `ALLOCATE`, `CREATE` and `SPLIT`
(`docs/locking.md` 3.9), exclusive for the rest until they are converted. The
mark or the exclusive hold is for one request or one step and never spans
two, which is already the rule ("never across a step boundary").

**Completions are posted without any global lock**: the owner writes its own
array through its own core's window, with nothing held.

**What the queue does not fix.** A spawn's twenty-odd requests are still
twenty-odd exclusive holds while those calls are exclusive. Running several
requests under one exclusive hold would cut the entries and lengthen the hold,
and the longest hold is the term the real-time admission test carries
(`docs/realtime.md` section 8). *Recommended:* one request a hold, always. The
remedy for exclusive holds is to convert calls to shared, which is the paused
locking plan's business (decision 5), not this note's. The queue makes that
conversion more valuable, since with caller-chosen slots two threads' batches
on different tables have nothing left in common.

Similarly, consecutive requests on the caller's own table could share one hold
of the table lock. Not in the first version: measure first.

## 14. Hostile memory, denial of service

| Concern | Answer |
|---|---|
| The program rewrites a request while the kernel reads it (TOCTOU) | One copy, then checks on the copy (5.2). A test counts reads per entry. |
| The program lies about indices | They are register arguments checked against the kernel's own counters and sizes; out of range is `INVALID`. The kernel reads no index and no size from shared memory. |
| The program corrupts the completion array | The kernel never reads it. The program misleads only itself. |
| Another domain maps the queue's memory object and forges requests | They run with the owner's authority when the owner enters. The kernel does not prevent sharing the object (it would have to track every derived capability and mapping, the cost revocation already has); the library never shares it. This is the same exposure as a program that lets another write its stack. |
| The memory is revoked or freed while the kernel reads it | The queue holds a reference; removing it is an exclusive-mode step, which no `ENTER` step overlaps, and it kills the queue first. No frame is freed while under a window. |
| A huge batch monopolises a core | Every request and step is a preemption point; the time is the caller's, charged to its reservation and throttled with it. |
| Many queued long operations exhaust kernel memory | Fixed at creation (section 9). |
| A batch of exclusive-mode requests hammers the world lock | It can enter exclusively about as fast as a loop of calls can, a little faster for the traps saved. Exclusive entry is fair and a shared call waits at most one exclusive hold (`docs/locking.md` 4.1), so the bound per hold is unchanged; the rate is not a new attack. |
| A flood of events readying parked requests | Each costs the signaller a constant, as waking a thread does. `MULTI` waits coalesce in the notification's bits. |
| Completion array full | Requests are not taken (section 9). The program stalls itself only. |
| Device memory as queue memory | Refused at creation. |
| Window abuse | The window is per core, interrupts masked, local invalidation only: no shootdown and no other core involved, as for `WRITE`. |

## 15. Speculation

`docs/speculation.md` 4.1 and 4.2 require that every value a program supplies
that indexes a kernel table is clamped by a mask before use, in one helper
(the technique Linux documents as `array_index_nospec` [21]); that helper does
not exist yet (its section 2). The queue adds these program-supplied indices
and must use it for each from the first commit:

| Value | Treatment |
|---|---|
| operation code, into the table of operations | bounds check, then the clamp; unknown codes take a fixed `INVALID` path |
| position in the request or completion array | `counter & (n - 1)` with `n` from the kernel object: masked by construction, no branch to mispredict |
| the page of the array, into the queue's frame table | derived from the masked position; clamped to `s + c` |
| slots named in arguments | the same clamped capability lookup the calls use |
| in-flight record, found by `CANCEL` | found by comparing tags over at most `f` records; the tag is never an index |

The copied request is program-chosen data on the kernel stack, which is what
the argument registers already are. The page under the window is the caller's
own.

Batching **reduces** exposure to the per-entry classes: one entry and one exit
for many operations means one VERW, one history clear, one IBPB where those
apply. The barrier between trust groups is at a switch, which the queue never
causes: an inline `SIGNAL` wakes a thread through the run queue, and queued
`SEND` and `REPLY` (Q4) never hand off.

Timing: when a parked request completes is visible to its owner as it is for
a blocked call. Nothing new crosses domains.

## 16. Interaction with the IPC fast path

The rule: **the fast path does not learn that queues exist.**

- `CALL` and `REPLY_RECEIVE` are untouched and look at no queue state. Their
  conditions (`docs/ipc.md` 4.11) do not change.
- Completions are flushed only in `ENTER`. *Rejected:* flushing on every
  return to user mode, which would let a program see completions without a
  trap of its own but puts a test and a possible window use on every exit,
  the fast path's included.
- A thread blocked inside `ENTER` is not a receiver on any endpoint and is
  never a handoff partner. A thread taking steps is running, not parked, so a
  `CALL` to it takes the general path (section 10).
- `RECEIVE` is not a request. A receive that completes later would need the
  message stored somewhere that is not the receiver's registers, and four
  capabilities installed while the receiver runs: per-message kernel state,
  which `docs/ipc.md` 4.14 rules out ("Per message: nothing, by rule").
  Servers receive synchronously and learn of everything else through one
  notification.
- Queued `SEND` (deadline 0: deliver only to a waiting receiver) and `REPLY`
  in Q4 use the general path and never switch to the partner, because the
  sender has more requests to run. A server that answers one caller and waits
  should use `REPLY_RECEIVE`, which keeps the direct switch. Queued `REPLY` is
  for the case review 3.5 describes: a server that parked several reply
  objects and answers them together.
- The thread record gains one field, the queue. Nothing on the path reads it.
- The deadline defect of review 3.3 (a deadline turns the fast path off) is
  separate and is not touched here.

## 17. Real-time bounds

`docs/realtime.md` section 7 lists every long hold. The queue's rule is that
it adds no row longer than the ones there.

- **Per request:** the hold of the same call, plus two constants with
  interrupts masked and no lock: copying 64 bytes in and writing 32 out, a
  window use each.
- **Per `ENTER`:** unbounded in total, bounded between preemption points:
  one request or one step, then the core takes interrupts. The longest
  stretch with interrupts masked is therefore the longest single hold already
  in the table, and the term L in the admission test (`docs/realtime.md`
  section 8) does not grow. Going round the `After::Work` loop per request
  costs something; taking several cheap inline requests per stretch is an
  optimisation to consider only with measurements, and only with a fixed
  count.
- **What a long operation does:** it is preemptible at each step, it runs at
  its owner's deadline or band level, and it spends its owner's budget. When
  the reservation runs out in the middle of an `ENTER`, the thread is
  throttled at a step boundary holding no lock, and goes on at its next
  period. Holds marked "remains" in that table (a domain's end, large
  mappings, `DELETE` of a capability with many children) are exactly as long
  as a request as they are as a call; the queue neither helps nor hurts, and
  limits L2 and L6 shorten them for both.
- **A band (driver) thread** should keep stepped work out of its hot path, or
  bound it with `ENTER`'s deadline. Its latency-critical wait stays the
  synchronous `WAIT` or `RECEIVE`: a parked `WAIT` costs one more trap between
  the event and the program seeing it.
- **Wake-ups:** an event that readies a parked request wakes at most one
  thread, the owner.
- **The frame allocator** is lock-free and not wait-free
  (`docs/realtime.md` section 3). That caveat applies to a queued `ALLOCATE`
  as to a called one.

## 18. Servers and drivers

**A driver's completion path** (a user-space virtio or NVMe driver, band
level, behind the IOMMU):

1. It blocks in `WAIT` on its notification: interrupt badge, client doorbell
   badges, the queue's badge.
2. The device interrupts; the kernel signals the badge; the driver wakes.
3. It harvests the device's used ring and writes completions into its
   clients' rings. No kernel involvement.
4. One `ENTER`: `INTERRUPT_ACK`, a `SIGNAL` for each client whose wake flag
   was set, perhaps a `TIMEOUT` for its watchdog; `wait` 0. With eight
   clients to wake that is one trap in place of nine.
5. Back to 1.

The doorbell suppression of `docs/ipc.md` 4.8 is unchanged: a `SIGNAL`
request is still issued only if the consumer's wake flag was set. Session
setup and close (map, derive three capabilities, give them; later revoke
three) become one chain each.

**A server that calls onward** (a file service using a block service) parks
the client's reply object, sends the onward request on a ring, and later
replies; the queue gives it the single wait and, from Q4, batched replies.
This is the pattern review 3.5 asks to be the documented default.

**A supervisor** submits `DESTROY` for a sandbox and keeps serving, in the
loop of section 10.

**The `user` library** offers three layers: the synchronous functions it has
now (unchanged signatures, apart from destination slots); a batch builder
(`Batch::new().create(..).derive(..).submit()`) that allocates destination
slots from the library's slot allocator, writes the requests, enters and
checks the completions; and, for runtimes, the raw queue with tags, to put
under an executor. The second is how `spawn` gets rewritten.

## 19. Migration and versioning

- **A feature bit**, `feature::QUEUE`, in `VERSION`. `QUEUE_CREATE` takes the
  layout version (1) in its geometry word and refuses others with `INVALID`.
  Request and completion layouts are defined once, in `abi`.
- **Stable interface:** the `user` library (decision 2). Operation codes, like
  call numbers, may change with the kernel; a program built against one
  kernel's `abi` and run on another checks the feature bit and the layout
  version at start, as it checks `VERSION` now.
- **Reserved fields must be zero and unknown flags and codes answer
  `INVALID`**, so each can be given meaning later without breaking a correct
  program.
- **What moves first:** the spawn sequence (Q1), because it is the longest
  run of calls and is all in one library function. Then the three stepped
  calls (Q2), which is where behaviour improves and not only speed.
- **What stays synchronous for good:** `CALL`, `REPLY_RECEIVE`, `RECEIVE`,
  `EXIT`, `THREAD_EXIT`, `VERSION`, `CLOCK`, `WRITE`, `ENTER`,
  `QUEUE_CREATE`.
- **What stays synchronous as well as queued:** everything else. A program
  with no queue (the smallest ones, and a thread before it has made one)
  must still be able to make every call, and a single operation is cheaper as
  a call than as an `ENTER` with one request (*estimate*: by two window uses).
  Inside the kernel there is one implementation: from Q2 the synchronous
  `ALLOCATE`, `DESTROY` and `REVOKE` are the same step functions, with their
  state in a record that belongs to the thread in place of a queue. Question
  5 is whether to drop any synchronous call later.

## 20. Testing

- **Against a model** (proptest, in the manner of `set_shared_calls(false)`):
  any batch, entered in any number of slices with any `wait` and deadlines,
  must leave the same capability tables, objects, budgets and per-request
  statuses as the same operations made as synchronous calls in an order the
  queue's rules allow (array order for inline requests and within chains).
  Random cancels, revocations of slots that requests name, destruction of the
  queue's budget, and the owner's end are mixed in; afterwards budgets return
  to their starting counts and `check_waits` holds.
- **Loom models:** an event readying a parked request against the owner going
  to sleep in `ENTER` (no lost wake-up); `CANCEL` against the event (exactly
  one of them completes the request); the owner's end against an event (no
  record touched after it is freed); a `DESTROY` on another core against a
  stepped `ALLOCATE` in an in-flight record (the existing model, moved); two
  `MULTI` waits and a full completion array (no bits lost). If question 2
  goes to option b, the publish and wake-flag protocols of 5.3 as well.
- **Hostile memory:** the fake machine's `with_window` gains a hook that
  rewrites the page between reads; a test asserts each request is read once
  and that no check is made on memory. Miri over the copy routines.
- **Fuzz** (nightly, with the others): a target that feeds arbitrary bytes as
  request pages and arbitrary register values to `ENTER` against
  `nacre-core`'s fake machine, asserting no panic, no leaked frame, no
  capability the model does not predict; a second that interleaves two
  threads' queues with teardown.
- **In the matrix:** spawn through a batch, with traps counted before and
  after; a `DESTROY` in flight while the same thread answers calls; the
  latency test of `docs/realtime.md` section 7 with the low thread driving a
  queue; exhaustion (completion array full, in-flight table full, budget
  short at `QUEUE_CREATE`).
- **Measured before anything is claimed:** the cost of one window use on both
  architectures; `ENTER` with 1, 8 and 64 `NOP`s against as many null calls;
  spawn time, on release kernels, on a CPU with and without entry
  mitigations.

## 21. Build plan

Sizes are lines of Rust, *estimates*, kernel and `core` code first, tests
after the plus sign. Each stage ends with the matrix passing and leaves
programs that make no queue behaving as before. None starts until this note
is accepted under the rule in `CONTRIBUTING.md`.

| Stage | What | Needs | Size |
|---|---|---|---|
| Q0 | Caller-chosen destination slots; owning object handles (decision 4); `status::CANCELLED`; the index-clamp helper of `docs/speculation.md` | in progress, separately | not counted here |
| Q1 | The queue object, `QUEUE_CREATE`, `ENTER`, window slot 1, copy-then-validate, inline operations, `LINK`, `QUIET`; `abi::queue`; the `user` batch builder; `spawn` through it | Q0 | 700 + 600; `abi` 100; `user` 350 |
| Q2 | In-flight records; `ALLOCATE`, `DESTROY`, `REVOKE` as stepped requests, with the synchronous calls on the same step functions; `CANCEL`; request deadlines; the queue's death in steps | Q1; limits L2, so that stepped `MAP` and freeing are written once, in this form | 800 + 700 |
| Q3 | Parked requests: in-flight records as waiters and timer entries; `WAIT`, `MULTI`, `TIMEOUT`; the queue's notification | Q2; limits L4, which turns waiter and timer queues from arrays of 64 threads into lists through records | 500 + 500 |
| Q4 | `WIDE` entries; queued `SEND` (deadline 0) and `REPLY` with capabilities; a domain's stepped end | Q3; limits L6 (capability spaces, where slot numbers outgrow 16 bits and the `slots` word must change anyway) and whatever the locking decision makes of capability transfer | 400 + 400 |
| Q5 | Measure on real machines. Only then decide: completions from any core (question 2), steps while blocked (question 3), several inline requests per stretch, a shared table hold | Q3 | none planned |

Q1 is useful alone (spawn, driver wake-ups) and is the cheapest test of
whether the window cost is what the estimate says. If it is not, the place to
change is 5.1, before Q2.

## 22. Sources

Checked on the web, 2026-12-15 (pages or search summaries of them, not
specifications or papers in full, unless said):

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

Not verified, and marked so where used or stated from memory: that io_uring's
rings are allocated by the kernel; that FlexSC runs the batched calls on
kernel threads on other cores; that NVMe's queue count is meant for a pair a
core; that seL4 has no batched interface;
that FIDL's dispatchers wait on ports; whether Windows maps either queue
read-only for the program; NVMe's largest queue size, and anything else from
the NVMe specification itself; whether Redox's rings are in its mainline
kernel; the instructions compilers emit for release and acquire on AArch64;
the x86 store-buffer rule as the Intel manual words it; what an IBPB, a VERW
or one use of the window costs in nanoseconds.

## 23. Questions for the owner

None of these is decided. Each has a recommendation.

1. **The memory rule.** May the kernel read request entries from, and write
   completion entries to, memory the program owns?
   (a) Yes, as the rule in 5.1: through the window only, one copy, no
   pointers followed, nothing read back; `WRITE` and the queue are the only
   two places.
   (b) No: queue memory comes from the kernel's pool, mapped into the program
   (io_uring's way). The rule "the kernel does not read sandbox memory" stays
   without exception, at the price of kernel-owned pages per thread, a
   kernel mapping per queue, and a shootdown when one goes.
   (c) No queue memory at all: batches of at most a few requests in
   registers.
   **Recommend (a).** It keeps the no-direct-map property (nothing mapped
   beyond one page for one moment on one core) and costs two window uses an
   `ENTER`; (b) weakens the property it is trying to protect; (c) cannot
   carry a spawn.

2. **Who writes completions.**
   (a) Only the owner thread, during `ENTER`; events on other cores set a bit
   and wake or signal (sections 7, 13).
   (b) Whatever core the event happens on writes the completion directly, as
   io_uring does; the program can then collect without a trap.
   **Recommend (a)**, and revisit at Q5 with numbers. (a) needs no lock on the
   queue, no memory-ordering protocol between kernel and program, no window
   use by a signaller on someone else's behalf, and keeps `SIGNAL` constant
   time. It costs one trap to collect parked completions. (b) saves that trap
   and needs a per-queue lock for concurrent posters, the barriers of 5.3,
   and a header page; the layout leaves room for it.

3. **Where stepped work runs.**
   (a) Only inside `ENTER`, on the owner's time (section 10).
   (b) Also while the owner is blocked in `RECEIVE` or `WAIT`: a thread with
   work in flight never sleeps while there is a step to take.
   (c) On kernel worker contexts on any idle core, charged to the owner's
   reservation.
   **Recommend (a) now, (b) as the candidate for later, never (c).** (a) is
   the teardown decision carried over unchanged. (b) removes the
   slice-and-poll loop of section 10 but makes a thread both waiting and
   running, which touches the fast path's partner test. (c) is kernel threads
   by another name and needs its own answer for scheduling and accounting.

4. **One queue per thread, owned by its maker.**
   (a) As designed: one a thread, only that thread enters.
   (b) Several a thread (for example one for a runtime, one for a library).
   (c) A queue a domain shares, any thread entering.
   **Recommend (a), with (b) allowed later at no cost in design** (the queue
   is an ordinary capability; "one" is a check). (c) puts a lock in memory
   the kernel cannot trust or a lock in the kernel on every request, and
   brings back the ordering problem that caller-chosen slots removed.

5. **The synchronous calls afterwards.**
   (a) Keep every synchronous call; the queue is an additional way in
   (section 19).
   (b) Once the library uses the queue everywhere, remove the synchronous
   forms of `ALLOCATE`, `DESTROY` and `REVOKE`, so that no thread is ever
   held in the kernel by a long operation.
   (c) Remove every synchronous non-IPC call; the kernel interface is `CALL`,
   `REPLY_RECEIVE`, `RECEIVE`, `WAIT`, `ENTER` and little else.
   **Recommend (a) now and decide (b) at Q5.** Decision 2 makes removal cheap
   later, since programs call the library and not the numbers. Removing early
   forces every small program to carry a queue (8 KiB and a kernel page)
   before anything is measured; (c) is attractive as a small interface and
   should be judged with the window cost in hand.
