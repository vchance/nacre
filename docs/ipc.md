# IPC redesign

Status: **accepted** by the owner, 2026-12-18. Partly built. Of section 5, steps 1 to 5,
7 and 8 are built, step 6 in part (decisions 29 to 37), and of step 9 the
kernel's half and the `user` library's (ABI 3.6, decisions 46 to 53, read
by another in `docs/review-recover-3-6.md`, the owner's answers in
`docs/review-2026-12-15.md` 12u; the ring library's own accesses are not
guarded yet); steps 10 and 11 are not.
**Decisions 46 to 53 are accepted (2026-12-16)** for the protocol as built in
ABI 3.6: the proposal was committed the same day; the owner waived the
one-day wait `CONTRIBUTING.md` then required ("do whatever is necessary to
merge 3.6"); the hostile read is `docs/review-recover-3-6.md` (0 blockers,
1 high, 5 medium, 8 low; the fixes are in), and the hosted matrix on both
architectures was green on the merged branch (run 49975686010).
Section 5 lists what changed while building them. It replaces the
message part of ARCHITECTURE.md section 9 and refines sections 6, 8, 10 and 11
where they touch communication. Statements about other systems and performance
figures from memory are marked **(unverified)**.

In this document "thread" means a schedulable context with its own registers.
The prototype has one thread per process, so until thread objects exist a
thread is a process.

## 1. What exists today

`kernel/src/process.rs` offers four communication calls:

| Call | Behaviour |
|---|---|
| `SEND(endpoint, word, slot, keep)` | Blocks until a receiver arrives; delivers one word and optionally one capability, derived from the sender's with rights `keep`, so the sender can revoke it. |
| `RECEIVE(endpoint)` | Blocks until a sender arrives; gets the word and the new slot. |
| `SIGNAL(notification)` | Wakes one waiter with bit 1, or ORs 1 into the pending bits. |
| `WAIT(notification)` | Takes all pending bits, or blocks. |

Bulk data uses `user::channel`: one shared page, an 8-slot ring of 60-byte
messages, and two notifications (`ready`, `space`). The producer signals after
every message and the consumer after every slot it frees.

Problems this design fixes:

1. **No request/reply.** A client that wants an answer needs two endpoints and
   two blocking calls, and the server has no safe way to answer only the caller.
2. **No identity.** A server cannot tell callers apart; every holder of an
   endpoint looks the same (no badges).
3. **One word per message.** Anything larger needs shared memory, even a
   three-word request.
4. **O(processes) matching.** `send`, `receive`, `signal` scan every process
   under one global scheduler lock. That lock serialises all system calls on all
   cores.
5. **No deadlines, no cancellation.** A thread blocked on a dead or hostile peer
   waits forever unless the object is destroyed.
6. **A doorbell per message.** The ring signals on every message whether or not
   the peer sleeps, so the system-call rate equals the message rate.
7. **No account of CPU spent on behalf of others.** A server's time is its own,
   so one client can consume a shared service's CPU for everyone.
8. **Revocation kills.** A peer whose shared memory is revoked faults and is
   killed. That is right for the test, wrong for a server whose client died.

## 2. Requirements

### 2.1 Performance

Measured as ARCHITECTURE.md section 15 says (release kernels on real
hardware; which machines is open), with HVF on Apple silicon as the
development proxy. The call rows are for two domains in one trust group;
docs/speculation.md section 6 gives them with a barrier between groups.

| Measure | Target | Source |
|---|---|---|
| Null system call round trip | ≤ 150 ns | Section 15 |
| Same-core `CALL` + `REPLY_RECEIVE` round trip, 4 words, no capabilities | ≤ 500 ns | Section 15 |
| Same-core one-way fast path (`CALL` to a waiting receiver) | ≤ 250 ns | Half of the above |
| Cross-core ring, 64-byte messages, both sides polling | ≥ 10 million per second per core pair | Section 15 |
| Cross-core ring, receiver asleep: doorbell to first instruction of the receiver | ≤ 5 µs under KVM | New; bounded by IPI cost, roughly 2–5 µs in a VM without posted interrupts **(unverified)** |
| Doorbells per message at saturation | → 0 (one per batch at most) | New |
| Bulk transfer, 64 KiB buffers through a ring | Zero copies between the two peers; at most one copy where the receiver needs the bytes not to change | New |
| Kernel memory allocated per message | 0 bytes | New, hard rule |

The cross-core polling target implies 100 ns per message, which is about one
cache-line transfer between cores **(unverified: 50–100 ns on current server
parts)**. It is only reachable with batching: several messages per index
update, indices and descriptors on separate cache lines.

Cross-core synchronous calls are not a performance target. They pay two
inter-processor interrupts when the peer sleeps. Cross-core traffic goes
through rings.

### 2.2 Function

1. **Synchronous RPC**, same core and cross-core, carrying a few words and a
   few capabilities, with a reply that only the caller can receive.
2. **Asynchronous streams and bulk data** in shared memory, with zero copies
   for payloads.
3. **Capability transfer**, by derivation (revocable by the giver) or by move.
4. **Revocation of a channel** by either the side that created it or the
   authority above both, with the other side told and not killed.
5. **Back-pressure** on every path: a fast producer is slowed, never allowed
   to grow anything in the kernel.
6. **Deadlines** on every blocking call; **cancellation** of a blocked call.
7. **Multiplexing**: one blocking point for many sources (calls, doorbells,
   interrupts, timeouts).

### 2.3 Constraints

1. **Budgets pay for everything.** No kernel memory that a budget did not pay
   for; no allocation in any IPC operation.
2. **Per-core scheduling, tickless timer.** Blocking and waking use the
   per-core run queues and idle mask in `core/src/queue.rs`; no global run
   queue, no periodic tick, threads move between cores only on request.
3. **Multicore-safe without a global lock** on the IPC path.
4. **The kernel does not read payloads.** Messages beyond the registers live in
   memory the peers share; the kernel never parses or copies them (section 7).
5. **Testable on the host.** The IPC state machine lives in `nacre-core`,
   generic over threads and objects, with unit tests, property tests against a
   sequential model, and loom models of every race.
6. **Architecture-neutral.** The same calls and layouts on AArch64, x86-64 and
   later RISC-V; only the register mapping differs.
7. **Fits drivers and accelerators.** Interrupts, device completions and GPU
   fences arrive as notification bits; device buffers are memory objects;
   descriptor rings follow the same ownership rules as peer rings.

## 3. Survey

| System | What it does | Take | Leave |
|---|---|---|---|
| **seL4** | Synchronous IPC with message registers; `Call` and `ReplyRecv` so a server answers and waits in one trap; a fastpath of a few hundred cycles one way **(unverified)**; notifications as badged bit words; MCS scheduling contexts lent to the server through a call and returned on reply, with explicit reply objects. | Call/ReplyRecv, the fastpath conditions, badges, reply objects, bound notifications, scheduling-context donation. | Long messages copied through an IPC buffer by the kernel, and timeout-fault handlers (replaced by a fallback scheduling context, section 4.6). |
| **Zircon** | Channels are kernel queues of byte messages plus handles; ports collect signals from many objects; VMOs are shareable memory; `PEER_CLOSED` reports the other end's death. | Observable peer death, handles moved rather than copied for one-shot objects, VMO-style memory objects (already present). | Kernel-buffered messages: kernel memory per message, two copies, and queue limits that are policy in the kernel. Ports' packet allocation. |
| **Barrelfish URPC** | Cross-core channels of cache-line-sized messages in shared memory, polled, with a sequence or valid word per line; the kernel is not involved while both sides run. | Cache-line messages, poll then sleep, kernel only for wake-ups. | The multikernel's replicated state. |
| **io_uring** | A submission ring and a completion ring in shared memory; batching; user tags; registered buffers; an explicit cancel operation; optional kernel polling thread. | SQ/CQ split, tags, batching, registered buffer pools, cancel as a message. | The kernel as the ring's consumer (the kernel parsing hostile memory) and kernel polling threads. |
| **virtio virtqueues** | Descriptor rings with "event index" suppression: each side says when it next wants an interrupt. | Doorbell suppression, buffer ownership passing with the descriptor. | Device-specific layout as the general format. |
| **Mach** | Ports with kernel-queued, kernel-copied, typed messages; out-of-line memory by copy-on-write; port-right lookups on every send. Slow because the path was long and general, touched much memory, and parsed messages; Liedtke measured roughly 100 µs against 5 µs for L3 on the same 486 **(unverified)**. | The lesson: the IPC path must be short, untyped and allocation-free. | Everything else. |
| **L4 family** (L3, L4, Fiasco, Pistachio, NOVA, OKL4) | Short register messages, direct switch from sender to receiver without the scheduler, minimal path; memory granted and mapped through IPC (flexpages); early versions named threads globally. | Register messages, direct switch, keeping blocked threads off run queues. | Memory mapping through IPC (recursive address spaces are hard to account and revoke) and global thread ids (ambient authority; later L4s moved to capabilities). |
| **QNX Neutrino** | `MsgSend`/`MsgReceive`/`MsgReply` with kernel copying of multi-part messages and priority inheritance from client to server. | The client's priority (here: its time) follows its request. | Kernel copying of payloads. |
| **Redox schemes** | Resources named by URL scheme, served by user-space daemons; file-like calls are packetised and passed to the daemon by the kernel. | Nothing for the kernel; file-like protocols are fine as a library over rings. | The global namespace (ambient authority), kernel packet copying, POSIX shape. |

## 4. Design

### 4.1 Overview

Two mechanisms, chosen by the shape of the traffic:

1. **Synchronous RPC through endpoints.** Short requests that need an answer:
   open a session, hand over capabilities, control operations. A call carries
   a label, four words and up to four capabilities in registers. The kernel
   switches straight from caller to server on the same core. Through a
   *donating* endpoint, the caller's CPU time goes with the request.
2. **Asynchronous rings in shared memory with notification doorbells.**
   Streams and bulk data: network frames, block requests, GPU command buffers,
   log lines. The kernel is involved only to wake a sleeping peer, and the peer
   says when it needs waking.

Rings are set up, and capabilities exchanged, through RPC. Data never goes
through the kernel.

Rejected as the main mechanism: kernel-buffered asynchronous channels (Zircon,
Mach). They need kernel memory per message, copy twice, and put queue policy
in the kernel; rings in budgeted memory do the same job with none of that.

### 4.2 Kernel objects

| Object | State | Size, paid by |
|---|---|---|
| **Endpoint** | Spin lock; FIFO of blocked senders and callers; FIFO of blocked receivers; flag `donating`. Queues are intrusive lists through thread objects. | One object slot in a chunk (`object.rs`), creator's budget. |
| **Reply** | Spin lock; state `Idle`, `Armed(receiver)` or `Bound(caller)`; the donated scheduling context, if any. | One object slot, creator's budget (the server). |
| **Notification** | Pending bits (atomic 64-bit word); FIFO of waiters; for a bound notification, the thread it is bound to. | One object slot, creator's budget. |
| **Memory** | As today. A mapping record gains an optional unmap notice (notification, badge). | As today; the mapping record is charged to the mapper. |
| **Thread** (future) | Saved registers, IPC state, wait epoch, timer entry, home core, home and current scheduling context, bound notification. | The domain's budget. Everything a blocked thread needs is inside it. |
| **Scheduling context** (future, section 8) | Budget, period, remaining, core. | The domain's budget. |
| **Interrupt** | Bound notification and badge; masked or not. | Kernel-owned; handed out at boot. |

Capabilities gain a **badge**: a 64-bit word fixed when a capability is first
derived with one, and never changed after.

- On an endpoint capability, the badge is delivered to the receiver with every
  message sent through it. It is how a server tells clients apart.
- On a notification capability, `SIGNAL` ORs the badge into the pending bits;
  an unbadged capability ORs bit 0, as today. A badge is how a waiter tells
  sources apart.

Rights, extending `core/src/cap.rs`:

| Object | Rights |
|---|---|
| Endpoint | `SEND` (send and call), `RECEIVE`, `GRANT` (messages sent through this capability may carry capabilities) |
| Reply | Implicit; only `REPLY`, `REPLY_RECEIVE` and `MOVE` apply. Replies cannot be derived, so cannot be revoked separately from the object. |
| Notification | `SIGNAL`, `WAIT` |
| Memory | `READ`, `WRITE` |
| Budget | `SPEND` |

`GRANT` is the confinement control: a sandbox given an endpoint without `GRANT`
cannot pass capabilities out through it, whatever it writes in the words.

### 4.3 Messages and the register ABI

A system call takes eight argument words and returns eight result words, the
first of which is the status. The number goes in its own register, as today.

| Word | AArch64 | x86-64 | RISC-V (later) |
|---|---|---|---|
| number | x8 | rax | a7 |
| w0 … w7 in | x0 … x7 | rdi, rsi, rdx, r10, r8, r9, r12, r13 | a0 … a6, t0 |
| status, r1 … r7 out | x0 … x7 | rax, rdi, rsi, rdx, r10, r8, r9, r12 | a0 … a7 |

On x86-64, `rcx` and `r11` stay clobbered by `SYSCALL`. The kernel saves every
register on entry already, so using `r12` and `r13` costs nothing extra.

A **message** is:

- `info`: bits 0–31 label (meaning chosen by the protocol), bits 32–47 flags.
  Flags: `MOVE` (move the listed capabilities instead of deriving them);
  on receipt, `CALLED` (a reply is expected) and `REPLY_LOST` (the previous
  reply in a `REPLY_RECEIVE` found no caller).
- `slots`: four 16-bit capability slots, `0xFFFF` for none. On send, the
  capabilities to give; on receipt, the slots they landed in.
- `m0 … m3`: four data words, 32 bytes.

Longer messages do not exist. A protocol that needs more puts it in a page the
two sides share (each session has one, section 4.9) and sends offsets. The
kernel never copies payloads from memory.

Rejected: seL4's IPC buffer of up to about 120 words copied by the kernel
**(unverified size)**. It makes the kernel touch user memory on the IPC path,
against section 7, to save a copy that a shared page saves anyway.

**Deadlines** are absolute times in nanoseconds on the kernel's monotonic
clock. `0` means "do not block", `u64::MAX` means "no deadline". Absolute
rather than relative so a retry loop does not stretch its total wait.

### 4.4 System calls

New and changed calls. Unchanged: `EXIT`, `REVOKE`, `DELETE`. (`WRITE`, call 0, was retired in 6.0: printing is `PRINT`, through a capability, `docs/design-write-capability.md`.)
Status codes gain `TIMED_OUT`, `CANCELLED` and `REFUSED`. **ABI 2.0 changed
every call below that makes a capability, and the receiving calls: the caller
names the slot (section 4.4a).** The table shows the arguments as of 2.0;
"Decisions made while implementing" below records each as it was built.

| Call | Arguments | Results | Rights | Blocks |
|---|---|---|---|---|
| `CALL` | w0 endpoint \| accept ≪ 32 \| base ≪ 48, w1 info, w2 slots, w3 deadline, w4–w7 m0–m3 | status, info (reply's label), slots received, –, m0–m3 | `SEND`; `GRANT` if slots given | Until replied, deadline, cancel or peer death |
| `SEND` | as `CALL` | status | `SEND`; `GRANT` if slots given | Until received or deadline; deadline 0 delivers only to a waiting receiver |
| `RECEIVE` | w0 endpoint \| reply ≪ 16 \| accept ≪ 32 \| base ≪ 48, w3 deadline | status, info, slots received, badge, m0–m3 | `RECEIVE` | Until a message, deadline, cancel or a bound notification |
| `REPLY` | w0 reply, w1 info, w2 slots, w4–w7 m0–m3 | status (`GONE` if the caller went) | holding the reply | No |
| `REPLY_RECEIVE` | w0 endpoint \| reply ≪ 16 \| accept ≪ 32 \| base ≪ 48, w1 info, w2 slots, w3 deadline, w4–w7 m0–m3 | as `RECEIVE`; `REPLY_LOST` flag if the reply found no caller | `RECEIVE` | As `RECEIVE` |
| `SIGNAL` | w0 notification | status | `SIGNAL` | No |
| `WAIT` | w0 notification, w1 mask (0: all), w3 deadline | status, bits taken | `WAIT` | Until a bit in mask, deadline or cancel |
| `BIND` | w0 notification or `NONE` | status | `WAIT` | No. Binds it to the calling thread: a blocked `RECEIVE` also returns when it is signalled, with status `OK` and flag `NOTIFIED` and the bits in m0. |
| `DERIVE` | w0 slot, w1 rights to keep, w2 badge (0: keep the source's), w3 destination | status | any; setting a badge needs an unbadged source | No |
| `CREATE` | w0 budget, w1 kind (0 endpoint, 1 notification, 2 reply, 3 context), w2 destination | status | `SPEND` | No |
| `MAP` | w0 memory, w1 address, w2 notification, w3 bits (0: no notice, and w2 is not read) | status | `READ`; `WRITE` for a writable mapping; `SIGNAL` on the notification | No. When the mapping is later removed, by anything, the mapper's own `DELETE` included (decision 47), the kernel sets the bits in the notification. `SIGNAL` is checked only when the mapping is made; revoking it later leaves that notice, as an interrupt binding does (R-10). (Built, ABI 3.6; decisions 46 to 48.) |
| `RECOVER` | w0 start, w1 end, w2 resume address (all 0: none) | status | none (own domain) | No. A data fault at a PC in [start, end) resumes at `resume` with the fault address in the first argument register instead of stopping the thread. One range per domain. (Built, ABI 3.6; decisions 49 to 51.) |
| `CLOCK` | | status, nanoseconds now | none | No. A read-only time page can replace it later. |
| `CANCEL` (with thread objects) | w0 thread | status | thread capability | No. Its blocked call returns `CANCELLED`. |

`accept` (0–4) and `base` name the receiver's **window**: the slots `base` to
`base + accept - 1` of its table. The capability in position `k` of the
message's slots lands in slot `base + k`. A message with a capability in a
position at or past `accept`, or whose slot in the window holds a capability
when the message is delivered, is refused at the sender with `REFUSED`, and
the receiver keeps waiting. A receiver therefore never has its capability
table filled by a client, and a client never makes the kernel choose a slot
for it. A window that is not all slots (`base + accept` above 32) is `INVALID`
at the receiver.

### 4.4a Slots are the caller's (ABI 2.0)

Decided (owner, 2026-12-15, `docs/review-2026-12-15.md` 2.1 and 12a, items 2
and 3). The kernel used to put every new capability in the lowest free slot of
the caller's table, as POSIX does for descriptors, which has three costs: the
search ran under the table's lock for every `CREATE`, `ALLOCATE`, `SPLIT`,
`DERIVE` and receive; a program could not say "create an endpoint, then derive
from it" without a trap in between; and the threads of a program raced for slot
numbers. Now:

- Every call that makes a capability in the caller's table (`ALLOCATE`,
  `SPLIT`, `CREATE`, `DERIVE`, `THREAD_CREATE`, `DOMAIN_CREATE`,
  `DEVICE_MEMORY`, `INTERRUPT_CREATE`, `PORTS_CREATE`) takes the destination
  slot as an argument and returns no slot. `DOMAIN_GIVE` already did.
- A destination that is not a slot is `INVALID`; one that holds a capability
  is `OCCUPIED` (new, status 10). Both are answered before anything is
  charged or changed. For a call in steps (`ALLOCATE`) the slot is checked
  again at the last step, and a slot taken meanwhile by another thread of the
  program answers `OCCUPIED` and gives back every page.
- Received capabilities go to the window the receiver names (above). The
  result's slots word says where each landed.
- The kernel keeps no "any free slot". An escape would bring back the search,
  and with it the one lock that every creation in a table shares. Programs
  that want one use the `user` library's `slots` module (a bitmap in user
  space, highest slot first), which tries the next slot when one answers
  `OCCUPIED`. The `user` library, not the call numbers, is the stable
  interface (decision 2 of 12a); `abi/CHANGELOG.md` lists the changes.
- The first capabilities of a program the kernel starts are placed by the
  kernel, in the order given, from slot 0, with the budget in `BUDGET_SLOT`
  (`abi::boot`): a boot contract, not a choice made on a call.

What this makes possible: a batch of calls (the submission queue of review
3.2) can refer to the results of earlier entries, since the
slot is known before the call is made; and two threads of one program creating
capabilities no longer depend on each other's results.

A capability given without `MOVE` is derived from the sender's, with the same
rights and badge, as a child in the derivation tree: the sender can revoke it.
To give fewer rights, the sender `DERIVE`s first. With `MOVE`, the sender's
capability leaves its table, keeping its place in the tree. Replies can only
be moved.

`RECEIVE` always takes a reply object. A server that serves `n` calls at once
creates `n` reply objects; that is its concurrency limit and its cost. When
the message came from `SEND`, the reply stays armed and the `CALLED` flag is
clear.

### 4.5 Call, reply and reply objects

1. The server creates a reply object and calls `RECEIVE(endpoint, reply)`.
   The reply becomes `Armed(server thread)` and the thread joins the
   endpoint's receiver queue.
2. A client calls `CALL(endpoint, …)`. The kernel takes the first receiver,
   writes the message, badge and received slots into its saved registers,
   binds the reply to the caller (`Bound(caller)`), and blocks the caller on
   the reply. If there is no receiver, the caller joins the sender queue with
   its message held in its own saved registers: no kernel memory.
3. The server answers with `REPLY_RECEIVE(endpoint, reply, …)`. The kernel
   delivers the answer to the bound caller, wakes it, re-arms the reply, and
   the server waits again, all in one trap.

Only the holder of the reply can answer, and it can answer only the one
caller bound to it. The reply can be moved to another thread or domain, for
example a front-end server passing the request to a worker; the answer then
comes from the worker, still to the right caller.

### 4.6 Scheduling-context donation

Built as stage 6a of `docs/realtime.md` section 9 (ABI 5.1, approved
2026-12-30), which has the whole of it; this is the outline.

- An endpoint created `DONATING` lends the caller's scheduling context to the
  receiving thread for the duration of the call. The server's work is charged
  to the client's CPU budget, so one client cannot exhaust a shared service's
  time for everyone, and the server runs at the client's rate, not its own.
- A thread receiving on a donating endpoint is **passive** while idle: it
  consumes nothing. It must have a **home** scheduling context, to finish on
  if the lent one is taken back. `RECEIVE` and `REPLY_RECEIVE` on a donating
  endpoint by a thread with none are `INVALID`.
- A caller with no context lends nothing: the server runs as best effort, and
  goes home when a caller with a budget queues (on one core).
- Nested calls pass the context on; each reply on the way back returns it one
  step.
- **Scheduling contexts belong to cores.** A thread that receives a lent
  context runs on that context's core, so the server thread moves to the
  caller's core. That is the server's request, made by choosing a donating
  endpoint.
- **Withdrawal.** The kernel takes the context back and the server finishes on
  its home context. If the caller's deadline passed, the caller ended or was
  cancelled, or its budget was destroyed, its `REPLY` returns `GONE`. **If the
  context only ran out of budget, or was unbound, deleted or given another
  core or class, the reply stays bound and the late answer is delivered.**
  `REPLY_INFO` tells the server which happened.
  Rejected: seL4's timeout-fault handler. It needs a fault endpoint, a
  handler, and a protocol to resume or reset the server; the home context does
  the same job with one rule.

Non-donating endpoints keep today's model: the server runs on its own time.
They are for services that serve only trusted callers, or that do their own
fair queueing.

### 4.7 Notifications, doorbells and multiplexing

- `SIGNAL` atomically ORs the capability's badge into the pending word. If a
  thread waits and a bit in its mask is now pending, the kernel takes the
  masked bits for it and wakes it. The signaller keeps running: there is no
  handoff, since doorbells are asynchronous.
- `WAIT` takes the pending bits in its mask, or blocks. Bits outside the mask
  stay pending and do not wake it, so a server can stop listening to a noisy
  source without losing its bit.
- A notification multiplexes up to 64 sources. That is the "wait on a set" of
  section 9: one notification, many badged signal capabilities. More sources
  than 64 share bits and the waiter checks their rings.
- `BIND` lets a server block in one place for both calls and doorbells.
- Interrupts signal a bound notification with a badge; the driver acknowledges
  through the interrupt capability. Device completions (virtio used rings) and
  GPU fences arrive the same way.

### 4.8 Rings

Rings are a library protocol on memory objects and notifications, not a kernel
object. The layout is fixed and versioned so that services written separately
interoperate:

- **Header page.** Producer index, consumer index and each side's wake flag,
  each on its own 64-byte line. A version and the ring sizes, written once by
  the creator and validated by the other side.
- **Submission ring and completion ring**, each a power-of-two array of
  64-byte descriptors: opcode, flags, 64-bit tag (user's, echoed in the
  completion), buffer reference (pool, offset, length), four inline words. A
  request is one descriptor; small payloads go inline.
- **Buffer pools.** Separate memory objects both sides map. Descriptors name
  (pool, offset, length), checked against the pool's size after copying the
  descriptor out. Ownership of a buffer passes with its descriptor and returns
  with its completion, as in virtio.

**Doorbell suppression** (virtio event index, simplified):

1. A consumer that finds the ring empty polls for a bounded time (section 8:
   the bound is part of its budget), then sets its wake flag, issues a full
   barrier, checks the producer index again, and only then calls `WAIT`.
2. A producer publishes its index with release order, issues a full barrier,
   and calls `SIGNAL` only if the consumer's wake flag is set, clearing it.

Under load both sides stay awake and no system calls happen. The protocol is
a store-then-load on each side, so it needs the full barrier; it is the first
loom model for the ring library.

**Back-pressure** is the ring's size. A producer with a full ring sets its
own wake flag on the completion side and waits for space, by the same
protocol in the other direction. Servers bound work per client by the ring
size they agree to at connection time.

**Hostile memory** (section 9): descriptors are copied out with volatile
reads, then validated. Payload buffers are not copied by default: a consumer
that only forwards bytes (the network multiplexer) or that treats them as
opaque (a block service writing them to disk) reads them once. A consumer
that parses and then acts on the parse must copy first. The library offers
both, and the copy-free path is marked as such in its API.

Not in the first version: making a buffer immutable by unmapping it from the
producer while the consumer reads it. A TLB shootdown per buffer costs more
than copying anything below tens of kilobytes **(unverified threshold)**.

### 4.9 Sessions: how two domains connect

A service publishes a donating or plain endpoint. A client's session:

1. The client `CALL`s the service's endpoint (badged per client by whoever
   gave the client the endpoint) with an "open" label. With it, it moves a
   budget split from its own (`SPLIT`), sized for the session.
2. The service allocates the session's memory (header, rings, pool, a page
   for long RPC arguments) **from that budget**, maps it with an unmap notice
   (its own notification, the session's badge), derives the client a
   capability to it, and creates or reuses a doorbell bit. It replies with the
   memory capability and a signal capability for its doorbell, badged for the
   session; the client gives its own doorbell signal capability in the same
   exchange.
3. From then on, data moves through the rings; RPC is for control.

So **the client pays** for the session: memory and the service's page tables
for it. The service's own budget only bounds how many sessions it keeps.

### 4.10 Capability transfer

Capabilities move only through `CALL`, `SEND`, `REPLY` and `REPLY_RECEIVE`,
up to four per message. They do not move through rings: shared memory cannot
carry authority. A ring protocol that occasionally needs to send a capability
(a server returning a file to a client) does it with a call on the session's
endpoint, and refers to it from ring descriptors by the slot it landed in.

Rejected: a kernel queue of capabilities per channel referenced by sequence
number from ring messages (ARCHITECTURE.md section 9's sketch). It is kernel
memory per in-flight capability, needs a size limit that is policy, and must
be kept consistent with the ring's order; calls are rare enough that this is
not worth it.

### 4.11 The per-core fast path

`CALL` takes the fast path when all of these hold, and otherwise the general
path, which gives the same result:

1. w0 names an endpoint with `SEND` (index masked against the table size
   before the load, for Spectre v1).
2. No capabilities given, no deadline (`u64::MAX`).
3. The endpoint's lock is free (try-lock; contention goes to the slow path).
4. A receiver waits whose thread is on this core, or is passive and the
   endpoint donates.
5. No trust-group boundary that requires a barrier (docs/speculation.md
   sections 3 and 6), or the barrier is folded into the switch.

It then: dequeues the receiver; binds the reply; writes badge, info and
m0–m3 into the receiver's saved registers; for a donating endpoint moves the
scheduling context (the armed timer stays as it is, since the context is the
same); marks the caller blocked on the reply; switches the address space (ASID
or PCID tagged, no flush); and returns to user mode in the receiver. No run
queue is touched and no timer is reprogrammed.

`REPLY_RECEIVE` is the mirror: the bound caller blocked on this core, no
capabilities, no other receiver work; deliver, re-arm, queue the server as a
receiver, switch to the caller.

FP and SIMD state: the prototype saves it whenever a thread stops running.
On the fast path that is the largest cost after the switch itself. The first
version keeps eager save and restore (lazy switching has leaked across trust
boundaries through speculation on some x86 parts **(unverified for Arm)**),
skipping the save when the hardware reports the state unmodified (x86
`XSAVEOPT`) or the thread is marked as not using FP. Measure before doing
more.

The fast path is written in safe Rust over the same `nacre-core` state machine
as the slow path, so both are tested by the same model.

*Built in step 7 (decisions 38 to 45):* the fast path needs no machine code of
its own. It is `Scheduler::handoff`, which does the call under the locks the
general path would take, minus the run queue and timer queue, and tells the
core which process to run next (`After::Switch`); the kernel's run loop then
activates that process's tables, which also leaves the caller's, and parks the
caller. Items 2 to 4 above hold as written, with item 4 read as "the partner
last ran on this core and is parked"; item 3 is not a try-lock (the object's lock
is taken as on the general path; there is no contention case to avoid, since
it is not held across anything), item 1's index is bounds-checked by the
capability table, not masked (docs/speculation.md section 2), and item 5 does
not arise yet (no trust groups).

### 4.12 Blocking, waking, idle and timers

- **Blocked threads are on no run queue.** They hang off the object they
  wait on (endpoint, reply, notification). Every blocked thread carries a
  **wait epoch**, incremented on each block. Every way of waking it (message,
  reply, signal, timeout, cancel, object death) does so under the lock of the
  object it waits on, checking the epoch; the loser of a race sees the thread
  already woken and does nothing.
- **Same-core wake from a call or reply** switches directly (handoff).
- **Other wakes** push the thread onto its home core's queue. If that core is
  idle, the existing kick in `RunQueues` wakes it. If it is busy, the woken
  thread goes to the front of the queue and the core gets a reschedule
  interrupt, so a woken peer does not wait out a 10 ms slice. With scheduling
  contexts, this preemption is bounded by the woken thread's own budget; until
  they exist, the risk is a ping-ponging pair taking more than its share of a
  core.
- **Deadlines.** Each core keeps a timer queue ordered by deadline, threaded
  through the thread objects (one entry each, so no allocation). Before running
  anything the core arms its one-shot timer for the earlier of the slice end
  and the first deadline (since `docs/realtime.md` 7a: also the running
  thread's budget and the next replenishment, and the slice only while
  something else is queued); an idle core with no deadline sleeps with no timer,
  as now. A deadline set on one core and woken on another is cancelled lazily:
  the entry stays until it fires or is reached, and the epoch check makes it a
  no-op. The timer interrupt pops expired entries under the timer-queue lock,
  releases it, then wakes each thread under its object's lock.
- **Polling** before sleeping (section 8) is in user space, in the ring
  library. The kernel has no spin-wait call.

### 4.13 Locks and multicore safety

The global scheduler lock is gone from the IPC path. Locks, in the one order
they may be held together, outermost first; `core/src/sync.rs` names the ranks,
and host builds (tests, the fake machine, loom) check every acquisition against
the locks the thread already holds and panic on a violation:

1. **The global lock**: processes' address spaces, mappings, the object table
   and what objects cost, which IPC slots are taken. Taken by everything that
   is not a plain IPC call, and by an IPC call that carries capabilities.
2. **A domain's capability table**, by domain number. A plain IPC call holds
   only its caller's. A call that holds the global lock holds every table,
   taken in ascending order (the doc's "two tables, lower first", made
   simpler: see decision 31). Then an **interrupt line's lock**, one at a
   time (`docs/devices.md` section 8).
3. **One IPC object lock**: an endpoint or a notification. Then
4. **a reply object's lock**: the only nesting is endpoint then reply, during
   `CALL`, `RECEIVE` and `REPLY_RECEIVE`.
5. **A thread's link** (where it waits, its place in a list): never two at
   once, and never contended, since the object's lock already keeps others
   from it; it exists so a deadline or a deletion can read where a thread
   waits without the object's lock (decision 33).
6. **A thread's record**: its saved registers and wake-up flags. A wake-up is
   made, and the thread queued, with the lock of the object it waited on held.
7. **The per-core timer queue lock** (never held while taking anything above).
8. **Run-queue locks**, in core order, as now.

No lock is held across a context switch, or while a program runs: a core leaves
the kernel with none. A plain call (`SEND`, `CALL`, `RECEIVE`, `REPLY`,
`REPLY_RECEIVE`, `SIGNAL`, `WAIT` with no capabilities in the message) takes
its caller's table, then the endpoint or notification it names, then the reply
object, then the wake-up locks; it never takes the global lock. A call finds
the capability it names in its own table, where each capability says what kind
of object it names and which slot of the kernel's table of endpoints,
notifications or reply objects holds it, so no object is looked up under any
shared lock; the capability keeps the object, and so the slot, alive, and the
table lock is held until the object's is, so a deletion cannot take either
from under the call.

The fast path takes only the caller's table, an endpoint lock and a reply lock
(and the partner's thread lock to hand it over); it takes no run-queue lock. Capability transfer and revocation stay on the slow
path, under the global lock and the tables. A `SIGNAL` with no waiter is not yet
one atomic OR without a lock (section 5, step 6).

Waking across cores (section 4.12): every wake-up is made under the lock of the
object the thread waits on, by whoever finds the wait still current. The thread
itself leaves the kernel in two steps: the system call that blocks it returns,
and the core switches away from the thread's page tables, and only then does it
`park` it. A wake-up before that sets the thread's results and notes it was
woken; the core's `park` finds the note and runs the thread again at once. A
wake-up after it queues the thread on its home core, which kicks it if idle.
Either way each wait ends once, and a thread is never run by a core while
another still has its page tables active.

A fault, and a reply that answers one, take the global lock and every table
before any object, and end threads and domains only after letting the object
locks go (`docs/faults.md` section 8).

### 4.14 Memory accounting

| What | Paid by |
|---|---|
| Endpoint, notification | Creator |
| Reply object | The server that creates it; its number bounds the server's concurrency |
| A blocked thread's message, queue link, timer entry | Nothing extra: inside the thread object, paid by the thread's domain |
| Capabilities received | The receiver's table, in the window it named; a taken slot refuses, the table never grows |
| Session memory and the service's page tables for it | The client, through the budget moved at open |
| Mapping records and unmap notices | The mapper |
| Per message | Nothing, by rule |

### 4.15 Revocation

- **Endpoint access.** Revoking a client's endpoint capability (`REVOKE` on
  the parent) deletes it. A thread of the client blocked in `CALL` on it
  before delivery wakes with `GONE`; a call already delivered completes
  normally, since the reply is bound to the thread, not the capability.
- **Session.** The library closes a session by revoking the three capabilities
  derived for the client (memory, doorbell signal, and any per-client
  endpoint). Each revocation is bounded and charged to the revoker. Revoking
  the memory removes the client's mappings with a TLB shootdown, exactly as
  the producer and consumer test does today.
- **The client revoking the service.** The client cannot revoke what it moved
  (the session budget). It can only destroy its own budget, which is how it
  dies.
- **Destroying a budget** destroys everything it paid for, including session
  memory the service maps. The kernel unmaps it from the service and signals
  the service's unmap notice. A service thread that touches the memory before
  it sees the notice faults inside its `RECOVER` range and gets an error, not
  death. That is why ring library copies go through a small set of guarded
  copy routines.
  Rejected: keeping the frames alive until the service unmaps them, charged to
  the service. It lets a dying client move cost onto the service.

### 4.16 Failure semantics

| Event | Caller sees | Server sees |
|---|---|---|
| Server dies before receiving | `GONE`. Decided (owner, 2026-12-13): an endpoint knows whether any capability with `RECEIVE` rights to it remains; when the last goes (the server died, dropped it, or it was revoked), every queued caller and sender wakes with `GONE`, and later `CALL` and `SEND` return `GONE` at once, whatever their deadline. The count is kept under the global lock where capabilities are made and deleted; the closed flag is in the endpoint, under its lock. A closed endpoint never reopens, since no capability can gain `RECEIVE`. An endpoint that never had a receiver is not closed | — |
| Server dies while handling | `GONE`; donated context returned. (A thread that ends while it serves a lent call: `GONE`, even if the reply object lives on in its domain) | — |
| Caller dies while queued | — | Nothing; it is removed from the queue |
| Caller dies while being served | — | Donated context gone, server continues on its home context; `REPLY` returns `GONE` (or `REPLY_LOST` on `REPLY_RECEIVE`) |
| Lent context out of budget, unbound, deleted, or given another core or class | Waits on; the late answer is delivered | Continues on its home context; `REPLY` delivers |
| Caller's deadline passes while served | `TIMED_OUT`; context returned | As above |
| Caller cancelled | `CANCELLED`; context returned | As above |
| Ring peer dies | — | Unmap notice bit; guarded copies fail; doorbell signal capability `GONE` |
| A slot of the receiver's window taken, or a capability past its `accept`, or no `GRANT` | `REFUSED`, receiver unaffected | — |

A thread stopped on a fault (`docs/faults.md`) waits as a caller does, but is
never told anything: if its handler's endpoint closes while it is queued, the
fault goes to the next handler or ends the domain, and if the reply object it
is bound to is deleted, the thread ends.

### 4.17 Drivers and accelerators

- **Virtio in the kernel (section 10).** The kernel transport holds a reference
  to every memory object with a buffer on a device queue, as a mapping does, so
  revocation never frees a frame the device may still write. The object dies
  when the device returns the descriptor. Completions signal the driver's
  notification.
- **User-space drivers behind an IOMMU (bare metal).** A device's DMA mappings
  are mapping records like a process's, charged to the budget of whoever asked
  for the buffer, with unmap only after the IOTLB invalidation completes. The
  driver serves clients through sessions and rings exactly like any service.
- **GPUs (section 11).** A client context is a session: command buffers in the
  session's pool, submissions on its submission ring, fences as completions
  plus a notification bit. GPU time is a budget the driver enforces; memory the
  GPU maps is charged to the client's session budget.

### 4.18 Security analysis

**Confused deputy.**

- A server identifies a client only by the badge, which the client cannot
  choose or change. It never acts on a slot number or address from a message
  as if it named the server's own resources.
- Capabilities in a request are derived from the client's, with the client's
  rights. A server acting on one acts with the client's authority.
- Buffer references are (pool, offset, length) relative to the session's own
  pool and bounds-checked after copying, so a client cannot point a service at
  another client's memory or the service's own.
- A reply can answer only the caller bound to it.

**Denial of service.**

| Attack | Defence |
|---|---|
| Server never replies | Caller's deadline; calls flow towards more trusted services only. A trusted service never `CALL`s an untrusted client; it uses rings, notifications and `SEND` with deadline 0. |
| Client floods a shared service with calls | Donating endpoints charge the service's time to the client. FIFO order per endpoint; a service needing strict per-client fairness gives each client its own endpoint, which the client pays for. |
| Client fills the server's capability table | `accept`; refused at the sender |
| Client exhausts kernel memory | No per-message memory; every object paid by a budget; session memory paid by the client |
| Client signals a doorbell in a loop | Costs the client a system call per signal and the service at most one wake-up per signal, an amplification of perhaps 10 times **(unverified)**. The service masks the badge's bit in `WAIT` and checks that ring on its own schedule. |
| Client corrupts ring indices | The library treats out-of-range indices as `Corrupt` and closes the session |
| Client dies mid-call | Section 4.16; the server continues on its home context |
| Client time-outs in a loop to make the server do cleanup on its own time | Bounded by the server's home context; the server can close a session that does this |

**Covert channels accepted.** Between two domains that can already
communicate, nothing is lost. Between domains that should not communicate but
share a service, these remain: the service's response time and queue length
(visible as latency), shared caches and predictors on the same core outside
trust-group flushes, timing of cross-core cache traffic (section 3 does not
promise this), the order of FIFO service, and budget exhaustion of a shared
parent. A domain with no `SEND` capability to any endpoint and no shared
memory is confined except for timing.

## 5. Migration plan

Each step keeps `cargo host-test`, the loom tests and `scripts/test-matrix.py`
passing, and changes the matrix's expected lines only where stated.

Reordered (owner, 2026-12-13, after the design review): before steps 9 and
10 come thread, domain and address-space objects with generation-checked
handles and spawning from user space; then budget teardown that reclaims
(ARCHITECTURE.md section 6); then the linked derivation tree with preemptible
revocation. Step 10 follows the scheduling model of ARCHITECTURE.md section 8
(since 2026-12-15: deadline reservations and a driver band, docs/realtime.md;
no automatic stealing).

1. **Move the IPC state machine into `nacre-core`.** New `core/src/ipc.rs`,
   generic over thread handles: endpoint and notification wait queues as
   intrusive lists, the wait epoch, `SEND`/`RECEIVE`/`SIGNAL`/`WAIT` with
   today's semantics. `process.rs` calls it instead of scanning processes.
   Host tests: unit tests, and a property test comparing random operation
   sequences against a sequential reference model. No user program changes.
2. **Eight-word system-call ABI.** `arch` saves and returns w0–w7;
   `user::syscall` gains an eight-word form; existing calls keep their numbers
   and ignore the extra words. Matrix unchanged; the fuzzer passes random
   values in all eight.
3. **Badges and `DERIVE`.** `Capability` gains `badge`; `SIGNAL` ORs it;
   `RECEIVE` returns it. Host tests for "badge set once". The fuzzer learns
   `DERIVE`. Programs unchanged.
4. **Deadlines and `CLOCK`.** Per-core timer queue, `WAIT` with mask and
   deadline, lazy cancellation. Loom model: `SIGNAL` racing a deadline on
   another core. New program `clock` waits 10 ms on a notification nobody
   signals; matrix line `clock: timed out after`.
5. **Reply objects, `CALL`, `REPLY`, `REPLY_RECEIVE`, new `SEND`/`RECEIVE`.** *(Done; see decisions 13 to 28.)*
   Up to four capabilities per message, `MOVE`, `GRANT`, `accept`.
   Old `SEND`/`RECEIVE` numbers retired in the same step.
   - `producer`: its three `send_capability` calls become one `SEND` with three
     slots.
   - `consumer`: creates a reply object from its budget, takes all three in one
     `RECEIVE` with `accept` 3; matrix line unchanged ("was handed
     capabilities in slots …").
   - New `echo` (server) and `client` programs: 1000 calls, checked answers,
     the average round trip printed in counter ticks. Matrix line
     `client: 1000 calls answered`.
   - `fuzzer`: new call numbers; keeps away from its own reply object as it
     does from its budget.
   - `kmain.rs`: wiring for the new programs.
6. **Per-object locks.** *(Done, in part; see decisions 29 to 37.)* Endpoint, reply
   and notification locks; capability
   table lock per domain; the global lock remains for everything else for now.
   Loom models: `CALL` racing endpoint destruction; `REPLY` racing caller
   death; two `SIGNAL`s and a `WAIT` on three cores. Matrix unchanged; run it
   with `--repeat 20` on 4 and 12 cores.
   - Done: the three kinds of object each have a lock, one per slot of a table
     in the scheduler; every domain has a table lock and a thread record; the
     IPC calls take no global lock unless they carry capabilities; the loom
     models run the real scheduler (decisions 29 to 37).
   - Left for later: a call that carries capabilities, a `REVOKE`, a `DELETE`,
     `MAP`, `CREATE` and the rest still take the global lock and every table,
     so a plain call waits while one runs. Taking only the tables such a call
     touches needs a lock order for the derivation tree's links, which cross
     tables (docs/revocation.md: the tree is linked, but still changed only
     with every table held); and the
     lock-free `SIGNAL` with no waiter of section 4.13. The loom models of the
     step's list that are not in `core/src/loom_tests.rs`: `REPLY` racing the
     caller's *death* (the caller ends under the global lock and every table,
     so it cannot interleave with a plain `REPLY` finer than whole calls; the
     reply racing its *deadline* is modelled), and the three-core `SIGNAL`s
     and `WAIT` (two cores: `loom_a_signal_racing_a_wait_on_two_cores`).
7. **Fast path.** *(Done; see decisions 38 to 45.)* Same-core `CALL` and
   `REPLY_RECEIVE` as in section 4.11. The single-core matrix entries take the
   fast path and the matrix checks they did (the kernel counts each program's
   direct switches in its exit line); timing is read from HVF runs, not from
   TCG, in the matrix's `arm-hvf-1` entry as well as the multi-core ones.
8. **Ring library v2 and doorbell suppression.** *(Done.)* A new `no_std` crate
   (`ring/`) that builds on the host, with loom models of the suppression
   protocol and a cargo-fuzz target playing a hostile peer. `producer` and
   `consumer` move to it; their matrix lines stay. The consumer prints how many
   doorbells it took for 12 messages, which must be below 12.
9. **Unmap notices and `RECOVER`.** *(Built, ABI 3.6; decisions 46 to 53.
   The ring move's matrix runs have not been run.)* `MAP` gains the notice;
   the ring library's copies go through guarded routines. The consumer, after
   revocation, first sees a guarded-copy error and its notice bit (new matrix
   line `consumer: access revoked, told`), then does one raw read and is
   killed as now (existing line kept), so both properties stay tested.
   Built: the notice, the call, the guarded routines (`user::guarded`, copies
   and word accesses in one section), the consumer's line, a test in the
   `threads` program in which a thread copies from memory a split budget paid
   for while the budget is destroyed (`rt/src/recover.rs`), and the `ring`
   crate's region accesses through those routines (`ring::Access`: `Plain` on
   the host, `Guarded` on the machine). A fault in one is `ProtocolError::Lost`.
   See decision 52.
10. **Threads, scheduling contexts, then donation.** Section 8's work; then
    `DONATING` endpoints, passive threads, home contexts, withdrawal, and
    `CANCEL`. `echo` becomes passive; the matrix checks that a client's
    context, not the server's, was charged.
11. **Documents.** ARCHITECTURE.md section 9 points here; the channel sketch
    there is replaced.

Unchanged throughout: `spinner`, `heap`, `intruder`.

### Decisions made while implementing (steps 1 to 6)

Where this document was silent or ambiguous, the code chose as follows.

1. **Call numbers.** The document gives none. After `DELETE` = 11: `DERIVE` =
   12, `CLOCK` = 13. Status codes: `TIMED_OUT` = 8; `CANCELLED` and `REFUSED`
   are not added until a call returns them (step 5).
2. **Wait queues (step 1).** Endpoint and notification objects hold the two
   ends of intrusive lists (two 16-bit thread numbers per list) through one
   `Link` per thread in `ipc::Threads`; an object is still one slot in a chunk.
   The thread handle is the process index, as the document says for the
   prototype. Order is simply arrival order, so the `since` counter went away.
   A waiter always holds a capability, so an object never goes while someone
   waits on it; a process that loses its last capability to what it waits on
   leaves the queue first and is woken with `GONE`, as before.
3. **Epochs.** One counter per thread, never reset when a process takes the
   index of one that ended, so a deadline of the old process cannot reach the
   new. `is_waiting(thread, epoch)` is the check every wake-up that cannot be
   taken back makes.
4. **Result words.** A call returns up to four words in the scheduler (status
   plus three) and zero in the rest; widening it is step 5's work. `RECEIVE`
   returns the badge in the fourth word (r3), after the message and the slot.
5. **x86-64 registers.** As the table in section 4.3 says. In the kernel's
   frame the arguments and results are indexed in `user.rs`, and `r13` is read
   but not written. `rcx` and `r11` are untouched by the kernel except as
   `SYSRET` uses them. Unused results are zero, not the arguments' leftovers.
6. **Badges.** Zero means "none", so a `DERIVE` badge of zero keeps the source's
   badge and a badge cannot be set to zero. Setting a badge on a capability
   that has one is `NOT_PERMITTED`. `DERIVE` works on every kind of object, and
   a table that is full is `FULL` (as built; from 2.0 the destination slot
   taken is `OCCUPIED`). `DERIVE` is a child of its source for
   `REVOKE`. A capability given by `SEND` keeps the badge it has. A message
   carries the badge of the sender's endpoint capability, read when the send
   begins, so deleting that capability while the sender waits does not change
   it.
7. **`SIGNAL` and masks.** `SIGNAL` sets bits first and then serves waiters in
   arrival order: each takes the pending bits in its mask and leaves; one
   signal may thus wake several waiters with different masks. Waiters whose
   mask has nothing pending do not move.
8. **`WAIT` deadlines.** Bits that are already pending are taken whatever the
   deadline. Otherwise a deadline not after `CLOCK` (0 included) returns
   `TIMED_OUT` without waiting, and `u64::MAX` waits for ever. The old
   `user::wait` passes `u64::MAX`; a raw `WAIT` with zero in word 3 no longer
   blocks.
9. **Timer queues.** One sorted array per core with one entry per thread: a
   thread that blocks again on a core that still holds its old entry replaces
   it, so `MAX_THREADS` entries per core can never overflow. Entries are never
   taken back when a wait ends early (lazy cancellation); the stale one fires,
   fails the epoch check and does nothing, and costs at most one timer
   interrupt. An entry is inserted on the core the call ran on, under the
   scheduler's lock; a core reads when it is next due without a lock.
10. **Timer arming.** The arch layer offers `now_ns`, `arm_timer(at)` and
    `disarm_timer`; the slice is the run loop's own state (`slice_end`), not the
    hardware's. Before each run the one-shot is set for the earlier of the
    slice end and the first deadline; before an idle sleep, for the first
    deadline or off. A deadline that interrupts a running program takes the
    same path as any interrupt (the program is requeued), after which the core
    wakes the timed-out process before choosing what to run.
11. **The end of the run.** A core that finds nothing to run and nothing queued
    does not declare the work finished while a process waits with a deadline;
    that wake-up is still coming.
12. **x86-64 clock.** The time stamp counter, scaled by the frequency measured
    against the PIT at boot (clamped below 2^32 Hz). If the PIT is absent the
    clock runs at an assumed 2 GHz and deadlines are only as accurate as that.

13. **Call numbers (step 5).** `CALL` = 14, `SEND` = 15, `RECEIVE` = 16, `REPLY` =
    17, `REPLY_RECEIVE` = 18. The retired one-word calls kept no behaviour:
    numbers 2 and 3 are now "no such call" and end the caller. `CANCELLED` is
    still not a status (nothing returns it before `CANCEL`); `REFUSED` = 9.
14. **Packed first word.** `RECEIVE` and `REPLY_RECEIVE` take endpoint slot in
    bits 0 to 15, reply slot in bits 16 to 31, `accept` in bits 32 to 47. `CALL`
    takes the endpoint in bits 0 to 15 and, from bit 32, how many capabilities
    its reply may carry: the document gives a caller no `accept`, but a reply
    with capabilities needs one for the same reason a message does. It is 0 if
    unset, so a reply carrying a capability is `REFUSED` to the server, and the
    caller waits on. `accept` above 4 is `INVALID`. (ABI 2.0: bits 48 to 63 are
    `base`, the first slot of the window `accept` slots long; section 4.4a.)
    `REPLY`'s first word is the reply slot alone. Result words are as in the table: `RECEIVE` returns info,
    slots, badge in r1 to r3 and the words in r4 to r7; `CALL` returns info,
    slots, 0 and the words.
15. **Info and slots.** Only the label (bits 0 to 31) and `MOVE` (bit 32) are
    taken from a sender; the kernel sets `CALLED` (bit 33) and `REPLY_LOST`
    (bit 34) on receipt and clears everything else. The four slots keep their
    positions: a capability sent in field 2 lands in field 2 of the received
    slots word, and an empty field stays `0xFFFF`. The same slot twice in one
    message is `INVALID`; an empty or wrong-kind slot is `NO_CAPABILITY`; slots
    without `GRANT` on the endpoint capability are `NOT_PERMITTED` (replies
    carry capabilities without `GRANT`, which belongs to endpoint capabilities).
16. **Rights.** `GRANT` is rights bit 128, so `ALL` is 255. A capability made by
    `CREATE` for an endpoint has `SEND | RECEIVE | GRANT`. A reply object's
    capability has no rights at all; the checks are "is a reply object" and "the
    holder". The kernel-spawned capabilities in `kmain.rs` give the producer
    `SEND | GRANT`.
17. **No rights argument to give.** The old `SEND`'s "rights to keep" is gone, as
    the document says: a capability travels with the rights it has, and a
    sender that wants to give fewer `DERIVE`s first. The producer does that and
    sends the three derived capabilities with `MOVE` in one `SEND`.
18. **Delivery is all or nothing.** Before anything moves, the receiver's
    `accept`, its free slots, and every capability (still there, with the id it
    had when the send began) are checked; only then are they given. `REFUSED`
    (too many, or table too full) goes to the sender, a blocked one is woken
    with it and the next is tried, and the receiver is unaffected. A capability
    that was revoked or deleted while its sender waited is `NO_CAPABILITY`, or
    `GONE` if the slot now holds another, as before.
19. **`MOVE`.** The capability itself changes hands: same id, same place in the
    derivation tree, so its parent can still revoke it. The mappings the sender
    made through it stay, and go with the capability as what `MAP_INTO`
    derives from one does (ABI 3.0; before, they were removed in the
    delivery, which is not bounded for any number of mappings): the new
    holder's `REVOKE` removes them, so none is one its revocation would
    miss. The sender's threads that wait on a moved endpoint or notification
    with nothing left to wait with are woken with `GONE` in the hold that
    delivers it, as by a `DELETE` (2027-01-02). A reply object may only be moved: sending it without `MOVE`, or
    `DERIVE`, is `NOT_PERMITTED`.
20. **One deadline per call.** `CALL`'s deadline covers waiting for a server and
    then for the answer: the caller keeps the wait, and so its epoch and its
    timer entry, when a receiver takes it from the queue, so no second timer is
    needed and a stale one still does nothing. A `CALL` whose deadline has
    already passed (0 included) returns `TIMED_OUT` without sending, even to a
    waiting server, since no answer could come in time. `SEND` and `RECEIVE`
    with such a deadline do what they can without waiting: `SEND` delivers to a
    receiver that is already waiting, `RECEIVE` takes a sender that is already
    queued, and otherwise `TIMED_OUT`.
21. **Reply object states.** `Idle`, `Armed(thread)`, `Bound(thread)` as in
    section 4.2, plus the `accept` of the armed receiver or bound caller. A
    receive needs an `Idle` reply (`INVALID` otherwise; `REPLY_RECEIVE` also
    accepts a `Bound` one, which it answers first). A `SEND` delivered to a
    waiting receiver leaves its reply `Idle`, not armed: nobody waits with it
    any more. A receive that gives up (deadline, loss of its endpoint) or
    whose process ends disarms it.
22. **`REPLY` to nobody.** A reply object that is not bound to a caller (the
    caller's deadline came, the caller ended, or it was never bound) makes
    `REPLY` return `GONE` and `REPLY_RECEIVE` set `REPLY_LOST` on what it
    receives next, including when that comes only after it waited. A reply object
    carries no generation: a worker holding a stale reply could answer the
    next caller the server binds to it. A server that moves its reply to a
    worker must not receive with it again until the worker has answered.
23. **Death.** A reply object's last capability going (deleted, or its holder
    ending) wakes whoever waits on it with `GONE`: a bound caller, or a server
    that is armed with it. A caller that ends while waiting for an answer
    releases the reply, which is then `Idle`; a caller ended while queued
    leaves the endpoint's queue. A process that ends while blocked first leaves
    whatever it waits in, so its index can be reused. Only `end_all` ends a
    blocked process in the kernel today; the tests end blocked processes
    directly.
24. **Objects and cost.** A reply object is `Object::Reply`, made by `CREATE`
    kind 2 with the creator's budget paying its share of a chunk, like an
    endpoint. Kernel-made ones (the test rig) hold a reference that keeps them
    alive after their holders go; then the wake-up on loss does not happen.
25. **Process table.** `MAX_PROCESSES` is 16 (it was 8): the boot set is now 12
    programs. Everything sized from it follows.
26. **Boot wiring.** `echo` is given the number of clients as its argument and
    the receive side of one endpoint; each of three `client`s gets the send
    side and its number, and derives its own badge from it (the kernel does not
    yet hand out badged capabilities at spawn). `echo` ends when each client
    has sent `DONE`, so the end of the run needs no "waiting for something that
    cannot come". The round trip is printed in nanoseconds of `CLOCK`, not
    counter ticks, and on the test machines includes being preempted by the
    other programs.
27. **Model and tests.** The wait-queue property test's reference model gained
    calls, held callers and answers. `Scheduler::check_waits`, used by the test
    rig after every call, checks that each receiving or calling process and
    each reply object agree about each other. The random-call test drives all
    five new calls, with two reply objects shared by its processes. Loom models:
    a reply racing the caller's deadline on two cores, and a late deadline not
    touching the caller's next call.
28. **Fuzzer.** It calls 14 to 18 with deadlines and its own-object rule: it
    skips `CALL`, `SEND`, `RECEIVE` and `REPLY_RECEIVE` on endpoints it made
    (taking the endpoint from the low 16 bits of the first word), and gives them
    finite deadlines as a second guard. It no longer uses 2 and 3.

29. **Lock order (step 6).** Global lock, tables (ascending), endpoint or
    notification, reply object, thread link, thread record, timer queue, run
    queue: section 4.13. It is written into the code as ranks
    (`sync::rank`), and `SpinLock::lock_rank` checks each acquisition against
    what the thread holds in every host build, so every host test and loom model
    checks the order of the paths it runs. The doc's order is extended at both
    ends (the global lock, which the doc kept for "everything else", is
    outermost; link and thread locks sit between the objects' and the timer's).
30. **Object slots.** An endpoint, notification or reply object is counted and
    charged as before, in a chunk; its state (queues, bits, who is armed) is in
    a slot of one of three tables in the scheduler, each entry under its own
    lock. `Object::Endpoint(slot)` and its kin say which. A capability carries
    the kind and slot of its object, set when it is made and copied by every
    derivation and transfer, so the IPC path never reads the object table. Each
    table has 1024 slots (4 under loom), about as many as the places of the 16
    tables of 64; the kernel's own are counted among them. A slot is taken when the
    object is made (`NO_MEMORY` if none) and freed, checked idle, when the
    last reference goes.
31. **Two paths.** A call runs `Fast`, holding only its caller's table, or
    `Slow`, holding the global lock and every table. A call is `Slow` from the
    start if it names capabilities to send. A `RECEIVE` or `REPLY_RECEIVE`
    that finds a queued sender carrying capabilities, which it cannot know
    before it holds the endpoint's lock, answers `RETRY` before it has changed
    anything and is made again `Slow`; it does so when *any* queued sender
    carries some, not only the first, so that it never has to retry after
    waking a refused one. Everything else (`CREATE`, `MAP`, `DELETE`,
    `REVOKE`, ...) is `Slow`. All tables rather than the two a transfer needs,
    because the derivation tree's links, which `DELETE` and `REVOKE` change,
    cross tables (docs/revocation.md): this is the part left for later.
32. **Parking.** `finish` may return `After::Stop` for a process that blocked
    in the same call, and from that moment another core can wake it. The core
    must switch away from the process's page tables and then call
    `Scheduler::park`, which returns the process if it was woken meanwhile (the
    waker having left its results in the saved context and not queued it) and
    otherwise marks it parked so the waker queues it. A process that ended
    returns nothing. The kernel's run loop does this where it used to
    drop the global lock; the test rig calls it at once.
33. **Waits are read twice.** A deadline, a deletion or the end of a process
    must find the lock of the object a thread waits on without holding any: it
    reads the thread's link (epoch, which list, which slot), takes that lock,
    reads the link again and, if it changed, as a caller does when a server
    takes its call (queue, then reply object, in the same wait), takes the
    lock the new link names. The change from a sender queue to a reply object
    is one step in the link, so there is no instant in which the thread waits
    for nothing and a deadline could pass it by. The same read, under the lock,
    is what makes every wake-up of a wait the only one.
34. **Deadlines** are entered on the core's timer queue, under the object lock,
    by the core that blocks the thread, so the entry is there before anyone can
    wake the thread, and a core reading its own `earliest` never misses its own.
    The end of the run (`end_if_stuck`) asks twice whether a process waits for a
    deadline, before and after asking whether the queues are empty, because a
    deadline wake-up needs no core to be busy.
35. **`Scheduler` is `&self`.** The kernel's static is the scheduler, not a lock
    around it. `Scheduler::global()` gives tests the global state (the
    processes' address spaces, the object table). `Scheduler::slow_calls`
    counts takings of the global lock, which the tests use to show a plain
    call never takes it.
36. **Run queues and timers.** Unchanged in design: each core's lock, ranked
    last and in core order (`quiescent` takes all).
37. **Model checks.** The loom models in `core/src/loom_tests.rs` build the real
    `Scheduler` on a machine of statics (`LoomHost`), spawn processes without
    programs (`spawn_bare`) and make system calls on loom threads standing for
    cores, stopping and parking each blocked process as the kernel does:
    `CALL` racing the revocation and deletion of its endpoint (the server
    waiting, or not); `REPLY` racing the caller's deadline; `SIGNAL` racing
    `WAIT`; two senders on one endpoint; a deadline racing the `RECEIVE` that
    takes the call. Each asserts that every wait ended exactly once, the object
    is gone with nobody waiting on it, and `check_waits` agrees. Mutating
    the code (a lost early wake-up, a deadline entry that leaves the sender
    queue before it joins the reply) makes the models fail. They share
    statics and hold `SERIAL`.
38. **Where the fast path lives.** `Scheduler::handoff`, called first by
    `ipc` for `CALL` and `REPLY_RECEIVE`. It checks everything it needs before
    it changes anything, and returns `None` if any check fails, whereupon the
    unchanged general path makes the call; so a fallback has the effect it
    always had. It holds the caller's table, then the endpoint, then the reply
    object, then (one at a time) thread locks: the order of section 4.13, and
    checked by the host build as every other path is. It never takes the global
    lock (`slow_calls` does not move), a run-queue lock or the timer queue.
39. **What qualifies.** A `CALL` with no capabilities in its slots (so the
    capability checks and `parcel` that the general path does are all there is),
    no deadline (`NEVER`), a `SEND` capability, `accept` in range, a receiver
    waiting on the endpoint, which is alive, `parked` and whose `last_core` is
    the caller's. A `REPLY_RECEIVE` with no capabilities and no deadline, whose
    reply object is bound to a caller that is `parked` and last ran on this
    core, and whose endpoint has no sender waiting (else the general path takes
    that message at once instead of waiting). Not qualifying: a capability in
    the message, a deadline on the call, no receiver, a receiver or caller on
    another core or not yet parked, a reply object with no caller (the caller's
    deadline passed: the answer is lost and `REPLY_LOST` is set), a queued
    sender, any error (which the general path reports). `CALL`'s deadline is
    left to the general path rather than put on the timer queue, so the fast
    path never touches that; a client that wants one pays for the queue. The
    server's own `RECEIVE` deadline and a bound caller's deadline need no work:
    their entries stay on the timer queue and their epochs make them no-ops, as
    they do after any other wake-up.
40. **The hand-over.** `wake_directly` does what `wake` does to the partner (state,
    results in its saved context, `timed` cleared) but leaves it with its
    context and `parked` cleared instead of queueing it; `finish` then returns
    `After::Switch(Run)`, the partner. The caller's thread is as after any blocking call
    (`Calling`, or `Receiving` with its reply object armed) and it is not
    parked yet. A new `Flow::Handoff(partner)` carries the choice out of `ipc`.
41. **The core's side.** `run_core` on `After::Switch`: marks the caller not
    running (`Shootdown::stopped`), makes the partner `current`, and remembers
    the caller. The next trip round the loop skips the timer expiry and
    re-arming (a handoff adds no deadline and consumes none, and the slice
    does not restart), enters the partner as usual (`Shootdown::enter`, tag,
    stale flush) and activates its tables, and only then `park`s the caller; if
    the caller was woken meanwhile (the endpoint deleted from another core) it
    is queued on this core. The run's one unit of "busy" passes from caller
    to partner, so `quiescent` cannot see a gap. Writing the partner's page
    table root replaces the caller's, which is the "switch away from the page
    tables" decision 32 needs; no `deactivate` is done in between. Nothing in
    `arch/` changed: the fast path is entirely in the portable run loop and
    `core`, so AArch64 and x86-64 are symmetric by construction. FP and SIMD
    state is saved and restored by `arch::run` as before (eager, section 4.11).
42. **Preemption and fairness.** The slice is not restarted by a handoff, so a
    pair that ping-pongs is preempted when the slice ends like any program, and
    what else is runnable then gets the core. A handoff does skip the queue,
    so work waiting behind the pair waits until then: the cost the doc already
    accepts for `CALL`/`REPLY` (section 4.12).
43. **Observing it.** `Scheduler::fast_calls()` and `fast_replies()` count hits;
    `set_fast_path(false)` turns it off, for tests that compare the two paths.
    Each process counts its own hits, and `ExitDetail` appends `, N direct
    switches` to its exit line (only if N is not 0), because a program cannot see
    which path its call took and no new system call was wanted. The matrix reads
    `client exited` and `echo exited` lines: on single-core machines at least 2700 of
    3003 client calls and 3003 server replies must have been handed over; on
    others it only reports.
44. **Tests.** `core/src/tests/fast.rs`: what takes the path and what falls
    through, each also run with the path off and compared (`same_both_ways`),
    and a property test running random calls by three processes on two cores
    with and without it and requiring the same transcript. The test rig counts
    `After::Switch`es. Loom: a same-core call racing a call from another core;
    a same-core `REPLY_RECEIVE` racing a call from another core; each racing the
    deadline of the partner (the timer is on the partner's core in the kernel,
    so on the same core it cannot overlap the call; the model lets it, which
    covers more); and a `REPLY_RECEIVE` racing the deletion of its endpoint.
    The existing deletion and deadline models run the fast path wherever their
    processes share a core.
45. **Not done.** No lazy FP switching, no predictor flush, no donation (item 4's
    "passive" receiver); a call with a deadline or capabilities takes the general
    path, which is the only one that sets a timer or takes a global lock.

### Decisions made while implementing (step 9)

46. **No notice is asked for with bits of zero.** The table had "w2
    notification or `NONE`". Every program before 3.6 passes zero in both
    words, and slot 0 is a slot, so `NONE` in w2 could not be what says "no
    notice" without breaking them. `MAP` reads w3 first: zero is no notice
    and w2 is not read; otherwise w2 must hold a notification with `SIGNAL`.
    The word is **bits**, as for `INTERRUPT_BIND` and `CONTEXT_NOTIFY`, with
    the same rule: a badge on the capability says which bits it may set.
    `MAP_INTO` takes no notice: the mapper of a session maps into itself.
47. **When the notice is given.** Once, in the hold that takes the mapping's
    last page out of the tables and removes its record: a mapping of many
    pages goes over several holds, and a thread may fault on its upper pages
    before the bits are there. A `MAP` that fails or is cut short gives
    none (its answer says so). Every removal of a finished mapping does:
    `REVOKE`, `DESTROY` of a budget, the end of a domain, the mapper's own
    included, and **the mapper's own `DELETE`** (owner,
    `docs/review-2026-12-15.md` 12u.1). The table had the mapper's `DELETE`
    silent, and it was first built so, by asking who took the last page
    out. That lost a notice: a `REVOKE` or a `DESTROY` takes a large
    mapping out over several holds, and if the mapper's `DELETE` took the
    last of them nobody was told (`docs/review-recover-3-6.md`, R-1). Now
    nothing is asked. A service gets the bits of sessions it closed itself
    and ignores them; and when its `DELETE` has answered, the bits are
    there, which is what lets it take them without waiting before the bit
    is used again.
48. **The mapping does not keep the notification.** A record names it by id
    (place and generation) and holds no reference: a notification can be
    named by any number of mappings, and destroying it must not walk them.
    If it has gone when the mapping goes, nothing is signalled; the
    generation keeps a newer object in its place from being taken for it.
    The record grew from 80 to 96 bytes (42 a page, from 50).
49. **`RECOVER` recovers every data fault in the range.** The table had "on
    a shared mapping". When the fault comes the mapping is gone, and with it
    everything that said the address was ever shared; keeping that would
    mean a record of dead mappings somebody pays for. So the kernel looks at
    the instruction pointer and at what the access was (a read or a write),
    and not at the address. The routine in the range gets the address and
    may judge it. It follows that the range must hold nothing but the copy
    loop: a bug that makes the loop touch the program's own unmapped memory
    is recovered too. It also follows that a recovered fault does **not**
    say the mapping has gone: a write to memory a client handed over
    without `WRITE` recovers with the mapping still there, and no notice
    is on its way. The rule for a service (`rt/src/guarded.rs`, R-3 of
    the review): check that the address is inside the session's mapping
    (outside, it is the service's own bug: end); close the session by
    deleting the capability; never block on the notice; after the `DELETE`
    has answered, take the session's bits without waiting.
50. **What does not recover.** A fault fetching an instruction, an illegal
    instruction, a breakpoint, and on x86-64 an access to a non-canonical
    address (a general-protection fault, which carries no address). The
    first keeps a `resume` that is not mapped from looping for ever.
51. **Before any handler, and after a pager.** A recovered fault is not
    delivered to a fault handler and is not counted among the domain's
    faults delivered, resumed, ended or unhandled; it has a count of its
    own for the domain (`Metrics::domain_faults_recovered`, layout 10),
    which the domain's exit line prints, so that a program spinning on
    recovered faults can be seen (owner, 12u.4; a parent's switch to forbid
    `RECOVER` waits until a supervisor needs it). The order with a *pager*
    is the other way round (owner, 12u.3): when regions exist
    (`docs/filesystem.md` 12.4), a fault in a region goes to its pager
    first, which loads the page and the access is retried, and the
    recovery range applies only to a fault the pager fails. No region
    exists yet, so the code has one order; whoever builds regions puts
    their test before `recovered` in `Scheduler::fault`. A domain's
    ordinary fault handler stays after `RECOVER`: a program that maps
    lazily from a handler and also uses guarded copies gets `Lost` for a
    page its handler would have mapped. The address arrives in the first *argument* register
    (x0, rdi), so the resume point can be written as the tail of a function
    of one argument; every other register is as the fault left it. The range
    is kept in the domain, under the global lock the fault path takes
    anyway: no new lock, no new order.
52. **The ring library.** Decided (owner, 12u.2): 3.6 merges with the file
    service paying for session memory from its own budget and touching
    client-paid memory only through `user::guarded`; the ring crate moves
    next, before the first disk driver. One range has one resume address, so
    every guarded routine (copies and atomics) lives in `user::guarded`, in
    one section with one exit, `ring` reaches them through a trait whose host
    implementation is the plain access, and `user::recover` stops being
    something a second library can call (R-5). Built: the routines are in
    `user::guarded`, one section `.text.nacre_guarded`, one resume
    `nacre_guarded_fault`; `ring::Access` is `Plain` on the host (the atomics
    and volatile copies the loom models and the fuzz target build against)
    and `Guarded` on the machine; `recover` is crate-private. A fault in a
    ring access is `ProtocolError::Lost`. The consumer still arms before it
    uses the ring, and still ends on one plain read after the guarded copies.
    This wants its own review and matrix runs; those have not been run.
53. **Left for later, on record** (`docs/review-recover-3-6.md`): on
    AArch64 every data abort in the range recovers, alignment faults and
    external aborts among them (R-7). A mapping keeps its notice after the
    right to signal is revoked: `SIGNAL` is checked only when the mapping
    is made, the same house rule as an interrupt binding, and that is
    written on `MAP` above. A weak name can meet its generation again
    after 2^32 objects; that is noted where the counter lives, and nothing
    is done about it (R-10). The on-target `fuzzer` program passes
    zero in `MAP`'s fourth word three calls in four, and otherwise names a
    notification it still holds and sets one bit, so a random fourth word
    no longer stops most of those calls at the notification check (R-12).

## 6. Open questions

1. **How many data words in registers?** Recommended: four, plus label and
   slots. Measure label usage in the first real services (block, network
   control); move to six on AArch64 only if more than a fifth of calls need a
   shared page for arguments.
2. **Donation on by default for shared services?** Recommended: yes for every
   service that untrusted sandboxes call; plain endpoints only between trusted
   domains. Without donation, the first DoS against a shared service is free.
3. **Cross-core synchronous calls: move the server or wake it at home?**
   Recommended: a passive server on a donating endpoint runs on the caller's
   core; an active server wakes on its home core. Never steal blocked IPC
   partners. Revisit if the network multiplexer shows cache misses from
   migration.
4. **Recoverable faults (`RECOVER`) or keeping dead peers' frames alive?**
   Recommended: `RECOVER`. It is about fifty lines of kernel, keeps "the client
   pays" true, and matches how kernels already copy from user memory.
   Built as recommended (ABI 3.6, decisions 49 to 51).
5. **Should notifications allow several waiters?** Recommended: yes, FIFO, all
   masked bits to the first waiter; the fast path assumes one.
6. **Full derivation tree or revocable proxies (section 17, item 2)?**
   Recommended: keep the tree. Session revocation is three bounded revokes in
   the library; add a session object only if measurement shows revocation
   cost matters.
7. **FP and SIMD on the fast path.** Recommended: eager, with hardware
   "unmodified" tracking where it exists; measure before trying lazy schemes.
8. **Hardware user interrupts** (x86 user IPIs on recent Intel server parts
   **(unverified availability under KVM)**, RISC-V AIA extensions) for
   cross-core doorbells without the kernel. Recommended: not now; revisit on
   bare metal once ring doorbell latency is measured.
9. **Time page instead of `CLOCK`.** Recommended: `CLOCK` first; a read-only
   kernel page with the counter scale once a profile shows `CLOCK` matters.
10. **Typed messages.** Recommended: labels plus fixed Rust structs in the
    shared page, per section 9; no schema language until two services exist.
