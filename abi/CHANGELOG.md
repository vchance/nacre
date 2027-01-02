# ABI changelog

The `user` library is the stable interface of Nacre, not the raw call numbers
(owner decision of 2026-12-15, `docs/review-2026-12-15.md` section 12a, item
2). The raw interface may change with the kernel. A change that alters the
meaning of an argument, a result or a status bumps the major version; one that
adds a call or a feature bit bumps the minor version. `call::VERSION` reports
both. Call numbers are never reused.

## 6.1 (2026-12-31): how good the time is

**Approved by the owner 2026-12-31** with the time design
(`docs/design-time.md`). Additive: nothing of 6.0 changes meaning.

- New `TIME_SET_FROM (clock, wall, source, bound, zone)`, call 70, feature bit
  `feature::TIME_QUALITY` (524288). It needs `rights::WRITE` on the clock, the
  right `TIME_SET` needs, so nobody gains anything. With `wall` 0 it changes
  the zone alone, without a step.
- `TIME_READ` answers three more words: the bound (nanoseconds, 0 unknown; the
  kernel grows a given one by 100 parts per million of its age), the zone
  (0 none, else minutes east of UTC plus 2000) and the standing of a boot
  reading (`abi::time::standing`). They were zero before.
- New sources `NETWORK` (5), `UNPROVEN` (6) and `ZONE` (7). `TIME_SET` still
  gives `SET`, with no bound, and leaves the zone.
- The metrics bucket of number 70 is `TIME_SET`'s.

**Correction, 2027-01-02** (no new version; read as a correction: no status
changes its meaning, and the rule was there, which one call did not keep). A thread that waits on an object is woken with `GONE` when its
domain loses the capability it waits with. `DELETE` and `REVOKE` did that; a
message that *moved* the capability away (`MOVE`) did not. The thread waited on,
could take a signal or a message that was the new holder's, and when the new
holder deleted the capability the kernel stopped on an assertion. Now a move
does as they do, when the message is delivered:

- `WAIT` and `RECEIVE` end with `GONE`, unless the domain keeps another
  capability to the object with that right. (For `WAIT`, `DELETE` and `REVOKE`
  asked only for another capability: a thread could wait on with one that only
  signals. They ask for the right now, too.)
- a `SEND` or `CALL` still queued through the moved capability when the call is
  done ends with `GONE`;
- a `REPLY_RECEIVE` whose answer moves away the last capability to receive from
  its endpoint delivers the answer, takes no message, and answers `GONE`;
- a thread that receives with a reply object that is moved away goes on: whoever
  holds the reply object answers.

**Correction, 2027-01-02** (no new version; read as a correction: no status
changes its meaning): `RECEIVE` and `REPLY_RECEIVE` on an
endpoint that a step of a `DESTROY` has closed, and later steps have yet to
take away, answer `GONE`, as `SEND` and `CALL` do. Before, the thread waited until the `DESTROY` was finished: for
ever, if the thread doing it had ended and nobody called it again. A
`REPLY_RECEIVE` refused so has not answered its caller; `REPLY` does.

**Correction, 2027-01-02** (no new version; read as a correction: no status
changes its meaning). While a budget is being destroyed, `MAP` and `MAP_INTO` of
memory it paid for answer `GONE`. The same now holds for `MAP` and `MAP_INTO` of
the registers of a device that one of its domains claimed, `DMA_MAP` of its
memory, `DMA_ATTACH` with its space or function, `REGION_ATTACH` with its memory
or endpoint, and `FAULT_HANDLER` with its endpoint. Before, who shared such an
object could add to it again between any two steps and, with the first four, keep
the `DESTROY` from ever ending.

**Change to when a call answers `GONE`, 2027-01-02, decided by the owner that day**
(no new version: `REVOKE` and its answers are as before, and `GONE` means what it
did). From the moment a `REVOKE` reaches a capability, adding to it and passing it on
answer `GONE`: `DERIVE`, `DOMAIN_GIVE`, a message that carries it (a copy, or with
`MOVE`), `MAP`, `MAP_INTO`, `DMA_MAP`, `REGION_ATTACH` (a source or the endpoint) and
`FAULT_HANDLER`. What was there goes on working until it is taken, and if the `REVOKE`
is broken off everything works again, so a program can see `GONE` from a capability that
is good afterwards. Before, all of these worked until the capability was deleted, and a
holder could add to it again between any two steps and keep the `REVOKE` from ever
ending. A `REVOKE` that is done in one step, as most are, shows nothing of this.

## 6.0 (2026-12-31): printing needs a capability

**Approved by the owner 2026-12-31:** "Printing through the kernel needs a
permission. That becomes kernel version 6.0, and all programs are adapted to
it." A major version: a 5.x program is refused at its start by `rt`'s version
check, and cannot say so (it has no way to print). Design:
`docs/design-write-capability.md`. This entry has two parts, one for each
change; each change writes its own lines.

**Printing** (this part is written by the print change):

- `WRITE` (call 0) is retired: it is in `call::RETIRED` and returns `INVALID`,
  as an unknown number does. The number is never reused.
- New `PRINT (service, address, length)`, call 68. The service is a print
  capability (`Service::Print`, right `WRITE`), which the kernel gives the root
  task in `boot::PRINT_SLOT` (5; the images move up to slots 6 and on). A
  capability with a badge prints one line a call, at most 256 bytes; a line
  starts with `[badge] ` where it starts, whatever the calls it comes in. Every byte that is not printable ASCII (or
  tab and newline) is written as `?`. One without a badge prints all of up to 256 bytes as
  `WRITE` did, and only the root task holds one, to hand on. A call may take
  fewer bytes than it was given (the reply says how many; call again with the
  rest), so a kernel with a log ring can change the size without a new ABI. The reply's first
  word after the status is how many bytes it took: through a badge, the text up
  to and including the first line break, or all of it; the caller sends the
  rest with the next call. Empty text takes 0. A line that does not end in a
  newline stays open: the next call with the same badge goes on in it with no
  tag, until anyone else writes (another badge, an unbadged print, the console
  program, the kernel) or the line has 256 bytes of text; the call that reaches
  256 takes only what is left, and the next begins a line with the name. A
  program started by a supervisor prints under the supervisor's name, and a
  line of one of the two can go on the other's open line.
- `abi::PRINT_SLOT` (63, the last slot): where `rt` looks for the program's print capability. `rt::write` and `println!` use it; a program without
  one cannot print, and `rt`'s panic handler then faults on purpose, so the
  kernel's own fault line says where.
- The metrics bucket and name of number 0, `write`, are `print`'s.

**Limits** (this part is written by the limits change; design:
`docs/design-program-limits.md`). Approved by the owner 2026-12-31 ("Each
program gets its own limits"; "build the limits into 6.0"):

- New `LIMITS (budget, set, domains, threads, dma)`, call 69, feature bit
  `feature::LIMITS` (262144). It returns two words of three counts, a byte
  each (domains, threads, DMA spaces; `abi::limits`): what the budget may still
  take of the kernel's fixed tables, and what it was given. `set` 0 reads
  (right `SPEND`). `set` 1 sets the totals (right `DESTROY`, which the one that
  split the budget off has): the difference moves between the budget and its
  parent, so a program cannot give itself more than it has, nor a budget it
  splits off more than its own left. `NO_MEMORY` if the parent has too little
  or the budget has used more than the new total; `NOT_PERMITTED` for a budget
  with no share of its own; `GONE`; `INVALID` for `set` above 1, a count above
  255, or a nonzero word past the fifth. `SPLIT` is unchanged.
- A domain, thread or DMA space is charged to the budget that pays for it and
  given back when it ends. Past the budget's share the call answers `NO_MEMORY`,
  the status a full table of domains or threads gave (`DMA_CREATE` past its share
  answers `NO_MEMORY` too, where a full table of DMA spaces answers `FULL`).
- **A change of behaviour:** in a kernel with the shell (`full` and the like),
  a budget that is split off has, until `LIMITS` sets it, 1 domain, 4 threads and
  no DMA space, taken from its parent's (less if the parent has less). A program
  that made a fifth thread, a second domain or a DMA space on a budget it was
  given by `run` now gets `NO_MEMORY`. Other kernels copy the parent's counts
  and so change nothing for their programs. The root task sets the shares of
  our own drivers and services (`share_of` in root.rs).
- The metrics bucket of number 69 is `SPLIT`'s.

## 5.2 (2026-12-31): a driver may ask for MSI

**Approved by the owner 2026-12-31.** A minor version: a program that passed
0 in the third word of `MESSAGE` (all of them: the `rt` wrapper always did)
sees no change.

- `MESSAGE (function, destination, how)`: the third word is `message::DEFAULT`
  (0: MSI-X when the function has it, else MSI, as before) or `message::MSI`
  (1: MSI only). A function without an MSI capability asked for MSI is
  `NOT_PERMITTED`: nothing is programmed, and MSI-X is not used in its place.
  Any other value is `INVALID`. Why: a function with both capabilities may
  route its causes to MSI-X vectors only through registers a driver written
  for one MSI never sets.
- `rt::message_msi`.
- A raw caller that left something other than 0 in the third word (none in this
  repository: only `rt` makes the call, and it passed 0) now gets `INVALID` or MSI.
- A function has one message at a time; delete the first interrupt before asking again.
  A `MESSAGE` whose destination slot is taken now fails before anything is programmed.

## 5.1 (2026-12-30): donation, step 6a

**Approved by the owner 2026-12-30**, with the change to decision 1 of
2026-12-13: a server may run at its caller's level above its own domain's
ceiling (`docs/realtime.md` 1 and 9.13). A minor version: nothing a 5.0 program
passed changes meaning.

- `CREATE` of an endpoint takes the flag `endpoint::DONATING`: a server that
  receives a call through it runs on its caller's context until it answers.
  Only a thread with a context of its own may receive there. A server that
  ends answers `GONE` to every call it took there and had not answered when it
  last received. A caller is charged for what the server ran on its context and
  no more, also when the loan is taken back from another core.
- `REPLY_INFO (reply)` (67): what became of the call the reply object answers,
  the bits `reply::BOUND`, `LENT` and `WITHDRAWN`.
- The info bit `LENT`, set by the kernel in a message received on a loan.
- The feature bit `DONATION`.

## 5.0 (2026-12-29): reservations by deadline and a driver band

**Approved by the owner 2026-12-30**, the change to decision 12h.3 included.
`docs/realtime.md` 7c. A major
version: arguments that 4.5 accepted change meaning or are refused.

- `CONTEXT_SET (context, level, core, budget, period)`: the budget and the
  period are required (both 0 was "no budget" and is `INVALID`). The second
  word is a band level, 1 to 16 (was a priority, 1 to 256; above 16 is
  `INVALID`), or 0 (was `INVALID`): a **reservation**, scheduled earliest
  deadline first below the band, with the constant bandwidth server's wake
  rule. A reservation needs no ceiling.
- **The CPU share is charged at `CONTEXT_SET`** (was: at `CONTEXT_BIND`), to
  the caller's domain, for band contexts and reservations alike, and stays
  with the context until the context goes. `NOT_ADMITTED` at `CONTEXT_SET`;
  `CONTEXT_BIND` no longer answers it. A second holder that sets the context
  pays from then on. A domain that ends leaves what it set, and others still
  hold, to the domain that gave it its share. This changes owner decision
  12h.3 (approved 2026-12-30).
- `DOMAIN_CEILING`: when a domain ends before one it gave a share to, its
  own giver becomes that domain's, may change the share if it holds a
  capability to the domain with `CONTROL`, and has it back when that domain
  ends (before: lost). What an ended domain's share holds for
  contexts others still hold, or for rates still leaving, comes back later.
- What a context had ahead of its rate stays counted, on its core and in its
  payer's share, until its zero-lag time or, gathered with others, up to two
  of the longest periods. So `CONTEXT_SET` can answer `NOT_ADMITTED` for a
  moment where the same numbers are admitted later. Numbers replaced before
  their first period began have had nothing and are not counted; on one core
  the old rate and the new count as the larger of the two, not the sum. The
  kernel records this for 4 contexts of each paying domain at a time; with
  none free the whole old rate counts beside the new, and `NOT_ADMITTED` can
  answer what would else be admitted, a lowering too.
- **The share counts what the core counts:** budget over period, and for a
  reservation the kernel's longest hold (100 us unless set) with the budget,
  so 10 us in 1 ms takes 11% of a core.
- **A new budget or period may take effect at once** (was: at the next
  period): a new period starts at the context's zero-lag time, which is now
  for one that is not ahead of its rate; until then its thread waits. The
  same for a change of core or class. While it waits, `CONTEXT_INFO` shows
  the new budget and period and `left` 0.
- Unbinding a thread that runs on another core uses up the rest of the
  budget of its period.
- `CONTEXT_INFO`'s `periods` also counts a period a reservation begins when
  its thread wakes, and one a change starts.
- A share with ceiling 0 gives guaranteed CPU: its domain sets reservations.
- **Unused argument words must be 0**, else `INVALID`: `CONTEXT_SET` words 6
  to 8, `CREATE` word 4, `CONTEXT_BIND` word 3, `CONTEXT_NOTIFY` word 4,
  `CONTEXT_INFO` word 2, `DOMAIN_CEILING` word 4. The `user` library already
  passes 0.
- `DOMAIN_CEILING`: a level above 16 is `INVALID`. A domain the kernel
  starts has ceiling 16 (was 256).
- Admission (3.5) counts a reservation as one (its budget and one kernel
  hold over its period) and a band context as before.
- `abi::sched::LEVELS` is 16; `abi::sched::RESERVATION` is new;
  `feature::DEADLINE`. No call or status is added.
- The `user` library: `context_set` (a priority with no budget) is gone;
  `context_set_budget` sets a band context or a reservation and
  `context_set_reservation` a reservation.
- What a program built for 4.x sees: nothing of the above. The library ends
  a program at its start on a kernel of another major version ("abi
  mismatch", `check_version`), so every program is rebuilt.

## 4.5 (2026-12-27): 64 places in a capability table, 24 boot images

- `SLOTS` goes from 32 to 64. `BUDGET_SLOT` stays **31**: it is its own
  number now, not the last place. `boot::MAX_IMAGES` goes from 18 to 24.
- No call, argument or status is added or changed. A place from 32 to 63,
  refused until now (`INVALID` as a destination, `NO_CAPABILITY` as a
  source), is accepted. This is read as a minor version: no correct program
  depends on the refusal.
- What a program built for 4.4 or earlier sees: its budget where it was;
  places from 32 up, which its `user` library takes to be in use and never
  hands out; its receive windows still valid. One that reads the boot
  information refuses a list of more than the 18 images it knows
  (`user::boot::Boot::read`).
- Its library also cannot `reserve` or `release` a place from 32 up that a
  parent gives it. That is harmless; a parent of such a program should give
  it places below 31.
- `VERSION` reports 4.5. A program built for 4.5 takes places from the top,
  so on an older kernel it could not work: it ends at once
  (`user::check_version`).

## 4.4 (2026-12-27): console output in turn with the kernel

- `CONSOLE_WRITE` (66) `(serial port capability, length, bytes, bytes)` ->
  `(taken, cut)`: writes at most 16 bytes, carried in registers, to the serial
  port of the kernel's log, what the transmit FIFO takes now. `cut` says, once,
  that the kernel ended the caller's unfinished line to write its own
  (`docs/terminal.md`). The capability is the port's I/O ports (x86-64) or
  registers (AArch64) with the write right. It takes nothing, rather than wait,
  while something else is writing.
- Since 4.4 the kernel may signal the bits bound to the serial port's interrupt
  with no interrupt of the device: when a refused writer may try again, and
  when it has ended an unfinished line. The line is not masked or counted. Both
  follow a `CONSOLE_WRITE`, so a system with no caller of it gets none. To a
  holder of the interrupt that does not expect it, it is an interrupt with no
  cause, which a driver reads the port for, finds nothing and acknowledges, as
  the console built for 4.3 does.
- `user::console_write`, `abi::serial`. `VERSION` reports 4.4. As before, a
  program built for 4.4 ends at once on an older kernel (`user::check_version`);
  one built for an older version runs unchanged and may still write the port
  itself. Metrics layout 14 (one more system-call bucket).

## The boot information lists up to 18 images (2026-12-27)

`boot::MAX_IMAGES` goes from 17 to 18: the `full` kernel carries the `nvme`
driver beside `block` (`docs/design-one-kernel.md`). No call, argument, result
or status changes, and `VERSION` stays 4.3. A program built for 17 refuses the
information of a kernel that lists more (`user::boot::Boot::read`).

## 4.3 (2026-12-25): a function that shares its isolation group

- `PCI_CLAIM` takes a fourth argument, `accept`. A function marked
  `quality::SHARED` is given only with `dma::accept::SHARED`, else
  `NOT_PERMITTED`; the claim switches the others of its group off for the boot.
  Any other bit is `INVALID`.
- `PCI_INFO` with `which` 5 answers the function's shared group.
- `dma::reason::GROUP_UNSAFE` (13), `GROUP_CHANGED` (14) and `HELD_OFF` (15).
- For a `SHARED` function its group is read again before it is attached, and a
  window on its own memory BARs is `INVALID`.
- A USB xHCI is `NOT_PERMITTED` if its registers do not show that the firmware
  has let it go. `VERSION` reports 4.3. (This entry was added on 2026-12-27.)

## 4.2 (2026-12-21): a domain's end as an event

- `DOMAIN_NOTIFY` (65) `(domain, notification, bits)`: when the domain
  reaches `ENDED` (what `DOMAIN_INFO` answers), the kernel signals `bits` on
  the notification, once. Needs `CONTROL` on the domain and `SIGNAL` on the
  notification (a badge limits the bits). A domain that has ended already
  signals at once. One registration a domain, owned by its maker: only the
  owner replaces it or takes it back (`abi::NONE`), another caller gets
  `NOT_PERMITTED`; it survives `REVOKE` of the capability used, and lapses without a signal when the domain
  that made it ends, or the notification is destroyed
  (`docs/design-restart.md` 4, R4).
- `user::domain_notify`. `VERSION` reports 4.2. Metrics layout 13 (one more
  system-call bucket).

## 4.1 (2026-12-20): an endpoint behind a root port

`PCI_INFO` and `PCI_CLAIM` may now hand out an endpoint behind a PCIe root
port, which they refused before (`docs/design-nvme.md`, K1): the port must be
on a root bus, alone in its device, with one bus below it, and the endpoint
the only function on that bus. Before the claim the kernel turns on the port's
ACS isolation (its control set to exactly Source Validation, Translation
Blocking, Request and Completion Redirect, Upstream Forwarding, those it has) and its memory and bus-master forwarding; a port
that does not take them refuses the claim.

- `dma::reason::SHARED_PORT` (9), `SHARED_GROUP` (10), `PORT_REFUSED` (11),
  `HOT_PLUG` (12). `PORT_REFUSED` also when the port or the endpoint no
  longer reads as at boot, checked at the claim and at `DMA_ATTACH`.
  `BEHIND_BRIDGE` (3) now means a bridge other than such a root port.
- `VERSION` reports 4.1. No call changes.

## 4.0 (2026-12-19) Demand-paged regions

- Rebuild programs against ABI 4.0. `RECOVER` now writes the failure
  cause or zero in the second argument register (x1 or rsi), previously
  preserved. Failed region accesses carry a cause in the supervisor label.
- Calls 61 through 64 add `REGION_CREATE`, `REGION_ATTACH`, `REGION_MAP`
  and `REGION_UNMAP`. `PAGE` uses rights bit 11. The region fault label is
  `0xffff_fffd`. The next two labels mean pager gone and timeout.
- `feature::REGIONS` uses bit 15. `VERSION` reports 4.0 and features
  `0xffff`. See `docs/pager.md` for the protocol.
- A region outlives the deletion of one of several `CONTROL` capabilities.
  A fault above the region's ceiling is an ordinary fault, not the pager's.
  A fault the tables already allow is retried without a message. Changing
  a region's endpoint or badge delivers waiting faults again. One
  `REGION_MAP` maps across any table boundary. `REGION_UNMAP` frees and
  refunds the leaf tables it empties.
- A domain has as many regions as its budget pays for: `REGION_CREATE` no
  longer answers `FULL` for a 65th. `REGION_ATTACH` answers `FULL` when the
  region's domain has 128 attached regions (`region::MAX_ATTACHED`) or the
  1 024 pager places, one pool for all domains, are taken.

## 3.9 (2026-12-19): a message interrupt

A claimed PCI function can be given one interrupt that it raises by a
message. The kernel writes the remapping entry for that function's
requester ID and programs MSI, or names the MSI-X table entry the caller
fills. `INTERRUPT_BIND` and `INTERRUPT_ACK` are unchanged. A machine that
does not remap interrupts refuses the call, so a driver keeps polling.

- `MESSAGE` (60) `(function, destination)`.
- `feature::MESSAGE` (bit 14). `VERSION` answers 3.9 and features `0x7fff`.

## 3.8 (2026-12-19): a range of blocks

A caller can be kept inside a range after the program that handed the range
out is gone. The kernel checks the bounds. It does not know which device a
root names: the driver that creates the root remembers the origin
`RANGE_INFO` reports, and refuses a range that names a different one.

- `RANGE_CREATE` (57) `(budget, start, blocks, write, destination)`. `write`
  is 0 or 1. `blocks` is not zero, and `start + blocks` does not wrap.
  The capability has `rights::READ`. It costs a share of an object chunk.
- `RANGE_DERIVE` (58) `(range, start, blocks, write, destination)`. The child
  stays inside the parent. A writable child of a read-only parent is
  `NOT_PERMITTED`. The child stores the parent's origin: a root's own packed
  id (generation in the high 32 bits, index in the low 32, never zero), or
  the origin the parent already stores.
- `RANGE_INFO` (59) `(range)` answers `(start, blocks, write, origin)`.
- `feature::RANGE` (bit 13). `VERSION` answers 3.8 and features `0x3fff`.

## 3.7 (2026-12-18): where a virtio structure sits

`docs/virtio-blk.md` is accepted (12x, 2026-12-18). This is the one kernel change it
names, recorded so a program can find the registers before it claims the
function. Callers that pass zero are unchanged, and the major version is not.

- `PCI_INFO` reads a fourth word, `which`. Zero is the BAR answer of 3.6.
  1, 2, 3 and 4 ask for the virtio common, notify, ISR and device structure.
  The last four result words are then the BAR number, the offset, the length,
  and the notify multiplier (zero for the other three). A length of zero means
  there is none, or the first of that kind does not fit its BAR. Anything
  else in `which` is `INVALID`. The call does not require the claim.
- `feature::VIRTIO` (bit 12). `VERSION` answers 3.7 and features `0x1fff`.

## 3.6, a note (2026-12-17): seventeen images

`boot::MAX_IMAGES` is 17, from 16 (owner, 2026-12-17): the test kernel
carries the file service's image, `files` (`docs/filesystem-service.md`).
Nothing a call takes or answers changes, so the version does not: the boot
information lists as many images as the kernel has, as before, and a root
task built for 16 reads a kernel that has 16 or fewer. A root task has one
slot fewer for what it makes when the kernel has 17: the test kernel's
needs nine at most and has ten once it has given up the boot seed.

## 3.6 (2026-12-16): unmap notices and recoverable faults

Why: a service maps memory its client pays for, and the memory goes when the
client does. A service thread reading it at that moment took a memory fault,
which ended the service and every other client's session with it
(`docs/ipc.md` 4.15 and step 9; `docs/review-filesystem-f3.md`, finding F-1).

Added:

- `MAP` reads two more words, `(memory, address, notification, bits)`. With
  `bits` zero, which is what every program before 3.6 passes, the third word
  is not read and nothing changes. Otherwise the kernel sets `bits` in the
  notification (which needs `rights::SIGNAL`, and a badge that has the bits
  if it has one) when the mapping has been removed, whoever removed it: a
  `REVOKE`, a `DESTROY`, the end of a domain, and the mapper's own `DELETE`
  too (owner, `docs/review-2026-12-15.md` 12u; as first written the
  mapper's `DELETE` was silent, and a removal that a `REVOKE` began and the
  mapper's `DELETE` finished told nobody, `docs/review-recover-3-6.md` R-1).
  Once, when the last page is out. A `MAP` that fails gives none. The kernel holds no reference to the
  notification; one that has gone is not signalled.
- `RECOVER` (56) `(start, end, resume)`: the calling domain's one recovery
  range. A thread of the domain that takes a memory fault reading or writing
  at an instruction in `start..end` runs on at `resume` with the address in
  its first argument register (x0, rdi) and every other register unchanged;
  no handler is told and nothing ends. Every data fault in the range
  recovers, whatever the address and whatever the cause (a write to a
  read-only page too): `user::guarded` says what a program does about
  that. The kernel counts recovered faults for each domain, and its exit
  line says how many. All three zero removes the range.
  `INVALID` if `start` is not below `end`; `BAD_ADDRESS` outside program
  memory.
- `feature::RECOVERY` (bit 11); `VERSION` answers 3.6 and features `0xfff`.
- `user`: `map_with_notice`, `recover`, `has_recovery`, and the module
  `guarded` (`arm`, `copy`, `copy_in`, `copy_out`, `Lost`, `Lost::within`):
  copy routines that are the recovery range, and answer `Err` with the
  address when a byte could not be reached. `map_with_notice` and `arm`
  answer `Invalid` on a kernel without `feature::RECOVERY`. The rule for
  `Lost` is in the module: check the address, close the session by
  deleting its capability, take the notice without waiting.

Not in 3.6: the `ring` crate's own accesses to its region are not guarded
(owner, 12u.2: it moves next, before the first disk driver). A service is
safe from a client's end outside the ring library only.

Unchanged: `MAP_INTO` takes no notice. A fault outside the range, a fault
fetching an instruction, an illegal instruction and a breakpoint are what
they were.

Changed in size, not in meaning: a mapping's record is 96 bytes, so a page
of them holds 42 mappings where it held 50 (`docs/limits.md` 4.2). A domain
that maps many small objects pays a page of records for every 42.

## 3.5 (2026-12-16): admission, and a CPU share for domains

Why: a budget limited its thread and promised nothing, since a core could be
given more budgets than it has time (`docs/realtime.md` 7b; owner's
decisions of `docs/review-2026-12-15.md` 12h).

Added:

- `status::NOT_ADMITTED` (12).
- `feature::ADMISSION` (bit 10); `VERSION` answers 3.5 and features `0x7ff`.
- `sched::SHARE_WHOLE` and `sched::RESERVE`.
- `user`: `Error::NotAdmitted`, `domain_share`.

Changed in meaning (3.4 is a day old, and only programs that set budgets
see it, so the major version stays):

- `CONTEXT_SET` with a budget is refused with `NOT_ADMITTED` when the
  context's core cannot promise it. It always succeeded.
- `DOMAIN_CEILING` reads a third word, the domain's CPU share. A program
  that passes 0, as every program before 3.5 does, gives a share of 0, and the
  domain can bind no context with a budget: `CONTEXT_BIND` answers
  `NOT_ADMITTED`. Contexts without a budget are bound as before.
- A thread that runs beyond its budget pays it back from its next periods
  (it kept what it ran inside the period).

## 3.4 (2026-12-15): CPU budgets on scheduling contexts

Why: a thread with a priority could keep its core for ever. A scheduling
context can now carry a budget and a period, the first of the four stages
that make CPU time a reservation (`docs/realtime.md` 7a; owner's decision 6
of `docs/review-2026-12-15.md` 12a).

Added:

- `CONTEXT_SET` reads two more words, `budget` and `period`, in
  nanoseconds. Both 0, which is what every program before 3.4 passes, is a context
  with no budget, as before. Otherwise the period is `sched::PERIOD_MIN_NS`
  (1 ms) to `PERIOD_MAX_NS` (1 s) and the budget `BUDGET_MIN_NS` (10 us) to
  the period, else `INVALID`. The thread bound to the context runs at most
  `budget` in each period and is then set aside until the next begins.
- `CONTEXT_NOTIFY` (43) `(context, notification, bits)`: an overrun (the
  budget used up before the period's end) signals the bits. The context
  must be bound; unbinding it ends the binding.
- `CONTEXT_INFO` (44) `(context)` answers `(overruns, misses, used ns,
  periods, budget, period, left)`.
- `feature::BUDGETS` (bit 9); `VERSION` answers 3.4 and features `0x3ff`.
- `user`: `context_set_budget`, `context_notify`, `context_info` and
  `ContextInfo`. `context_set` is unchanged and sets no budget.

Changed in behaviour, not in any argument or result:

- A core no longer takes threads from another core's queue. `THREAD_START`
  puts a thread that has no context on the next core in turn; it went to the
  caller's core and could be taken by an idle one. A program that started
  more threads than there are cores and relied on idle cores finding them
  still has them spread, but only once, at the start.
- The 10 ms slice applies only while another thread is queued on the same
  core; a thread alone on its core is not interrupted by it.

## 3.3 addendum (2026-12-16): entropy and clock calls made stricter

Done with the review fixes of `docs/review-entropy-and-queue.md`; no layout
change and no new call, but a program that was sloppy now sees `INVALID`:

- `ENTROPY_ADD` answers `INVALID` for nonzero bits past `length` and in the two
  unused argument words.
- `TIME_SET` answers `INVALID` for a time of 2^63 ns or more.
- A reseed before the generator is seeded no longer changes weak keys; a
  refused read no longer loses partial credit.

## 3.3 (2026-12-15): PCI functions and DMA spaces

Why: a driver in user space could be given a device's registers and its
interrupt, but nothing bounded what the device itself wrote to memory, so no
device that does DMA could be handed out (`docs/iommu.md`). A PCI function is
now a capability, handed out only if the kernel knows what confines it, and
its holder says what memory the device may reach.

Added (nothing existing changes; a program built for 3.2 runs unchanged):

- `feature::DMA` (256).
- `PCI_INFO` (48), `PCI_CLAIM` (49), `DMA_CREATE` (50), `DMA_ATTACH` (51),
  `DMA_MAP` (52), `DMA_UNMAP` (53), `DMA_INFO` (54), `DMA_PHYSICAL` (55), and
  the module `dma`: the marks (`dma::quality`: `CONFINED`, `WEAKER`,
  `TRUSTED`, `FAULTS_OFF`, `CLAIMED`, `SPENT`, `ATTACHED`), the reasons a
  function is not handed out (`dma::reason`), `dma::access` and the limits.
  Numbers 43 to 47 are not used by this version.
- `DEVICE_MEMORY` also gives a memory BAR of a PCI function that is held
  (`PCI_CLAIM`), as `PCI_INFO` reports it.
- `DELETE`, `REVOKE`, `DESTROY` and a domain's end remove DMA windows as they
  remove mappings: a window goes with the memory capability it was made
  through, and the device cannot reach the pages before they are used again.
- In `user`: `pci_info`, `pci_claim`, `dma_create`, `dma_attach`, `dma_map`,
  `dma_unmap`, `dma_info`, `dma_physical`.

## 3.2 (2026-12-15): memory objects of any size

Why: a memory object held at most 512 pages (2 MiB), because its pages were
listed in one frame and mapped, unmapped and freed in one hold of the kernel's
lock (`docs/limits.md` 1.2 and 4.1). Its pages are now listed by a tree of up
to three levels, and everything done to them is done 512 pages a hold
(`docs/limits.md` 4.4 step 3).

Added:

- `MEMORY_PAGES_MAX` (133 431 296 pages, 509 GiB) and `memory_cost(pages)`,
  what an object costs its budget.

Changed, no argument or result moves; a program built for 3.0 or 3.1 runs unchanged
(nothing that succeeded now fails):

- `ALLOCATE` takes up to `MEMORY_PAGES_MAX` pages; it answered `INVALID`
  above 512. An object of more than 512 pages costs its pages, a page for
  every 512 of them, a page for every 262 144 above 260 608, and one more.
- `MAP` and `MAP_INTO` map 512 pages a hold. Between holds the caller can be
  preempted, other threads may see the first part of the object mapped, and
  the capability can go: the call then answers `GONE`. Whatever the failure,
  nothing stays mapped when the call answers (what was mapped is unmapped
  first, in the same steps).
- `DELETE`, `REVOKE`, `DESTROY` and a domain's end unmap 512 pages a hold,
  and free the pages of a memory object of more than 512 pages 512 a hold.
  The object itself is gone at once (capabilities to it are gone, nothing
  can map it); its pages are *being freed* and stay charged to its budget
  until each is free. The call that dropped the last reference answers when
  they all are, so `user::delete` followed by `user::allocate` of the same
  size succeeds as before.
- A thread stopped (`THREAD_STOP`, its domain's end) in the middle of
  freeing leaves the pages being freed. They are freed by the `DESTROY` of
  the budget, by the end of a domain that budget pays for, or by the next
  `ALLOCATE` from the budget that it cannot otherwise pay, which frees them
  and tries once more. Other calls that charge the budget (`CREATE`,
  `SPLIT`, `DOMAIN_CREATE`, `THREAD_CREATE`, the page tables and records of
  `MAP`) do not: they may answer `NO_MEMORY` until one of the three has run.
- Device memory of any size is mapped and unmapped in the same steps (a
  screen of 16 384 pages was mapped in one hold).
### The `user` and `loader` libraries at 3.2 (no kernel change)

The libraries no longer cut what they ask the kernel for into 2 MiB
(`docs/limits.md` 4.4 step 4):

- `loader`: an image has any number of loadable segments, each of any size,
  and a plan is one memory object a segment and one for the stack.
  `Image::segments` and `Plan::steps` are iterators (they were slices of a
  fixed table); `MAX_SEGMENTS`, `MAX_OBJECT_PAGES`, `MAX_MAPPINGS`,
  `ElfError::TooManySegments` and `PlanError::TooManyMappings` are gone.
  New: loadable segments must be in ascending order of address, as ELF has
  them (`ElfError::Unordered`); images built by the toolchains in use are.
- `user::heap`: the heap grows by one memory object of whatever size is
  needed (it grew 2 MiB at a time, a capability slot each). Its addresses
  moved to 256 GiB into program memory (`heap::BASE`), with 128 GiB kept for
  it; it was within the first 1.5 GiB, where it met the stack. A program
  that mapped its own memory at fixed addresses from 256 GiB to 384 GiB
  must move it.
- `user::spawn` fills a segment through a window at 384 GiB (64 GiB of
  addresses), and `user::boot` maps the boot images from 448 GiB, 1 GiB of
  addresses each: an image is no longer limited to 2 MiB.

## 3.1 (2026-12-15): entropy and wall-clock time

Why: the first two devices of the plan (`ARCHITECTURE.md` sections 10 and 16
item 7). Nothing could get a random number or the date. Design, threat model
and what is not built: `docs/entropy-and-time.md`.

Added, nothing existing changes meaning:

| call | arguments | results |
|---|---|---|
| 39 `ENTROPY_READ` | entropy, flags | quality, then 32 bytes as four words |
| 40 `ENTROPY_ADD` | entropy, length \| credit << 32, four words | none |
| 41 `TIME_READ` | clock | wall, monotonic, info, boot |
| 42 `TIME_SET` | clock, wall | none |

- `status::NOT_READY` (11): the generator is not seeded, or the machine has no
  clock and none was set. Neither call waits.
- `feature::ENTROPY` (64) and `feature::WALL_CLOCK` (128); `feature::ALL` is
  now `0xff`.
- `abi::entropy` (the `ALLOW_WEAK` flag, the quality word) and `abi::time`
  (sources, `EARLIEST`).
- No call reads or writes the caller's memory: bytes travel in argument and
  result words. `user::entropy::fill` and `user::time::now` are the interface.

Changed in `abi::boot` (the contract between a kernel image and the root task
built into it, not a system call): the root task's slots 2 to 4 now hold the
entropy capability (`ENTROPY_SLOT`), the wall clock (`CLOCK_SLOT`) and the boot
seed (`SEED_SLOT`), and the images start at slot 5 (`IMAGE_SLOTS`, was 2). The
boot information still says where each image is, so a root task that reads it
needs no change.

Programs that ran under 3.0 run unchanged. `user` asks for a kernel of at least
its own minor version, so programs built against 3.1 do not start on a 3.0
kernel, whether or not they use the new calls.

## 3.0 (2026-12-15): mappings without a limit, `DELETE` in steps

Why: a domain held at most 24 mappings in a fixed array, and deleting a
capability, ending a domain or moving a capability searched or unmapped all
of them in one hold of the kernel's lock (`docs/limits.md` 1.2 and 4.2). A
mapping is now a record paid for by the budget of the domain it is in, on
rings the kernel walks a bounded number at a time (`docs/limits.md` 4.4 step
2; owner decision in `docs/review-2026-12-15.md` 12d).

Changed, no argument or result moves:

- `MAP` and `MAP_INTO` never answer `FULL`. A domain holds as many mappings
  as its budget pays for: each page of mapping records (50 records) is one
  page of the budget of the domain mapped into, as its page tables are.
  `NO_MEMORY` when the budget cannot pay.
- `DELETE` removes what was mapped through the capability at most 16 mappings
  a hold of the lock, and the caller can be preempted between holds. Until
  the last is gone the capability is *being deleted*: it stays in its slot
  (a call that names the slot as a destination answers `OCCUPIED`), every
  other call that names it answers `GONE`, and another `DELETE` of the slot
  carries on with the same work and answers when the capability is gone. A
  thread stopped in the middle of its `DELETE` leaves the capability being
  deleted; the next `DELETE` of the slot, or the domain's end, finishes it.
  `user::delete` is unchanged: it returns when the capability is gone.
- A capability sent with `MOVE` keeps what the sender mapped through it: the
  mappings stay in the sender's domain and go with the capability, as what
  `MAP_INTO` derives from one does. The receiver's `REVOKE` of the capability
  removes them; its `DELETE` leaves them to the capability it was derived
  from. Before 3.0 the move unmapped them, which one hold cannot do for any
  number of mappings. A receiver that needs the sender out of the memory
  revokes what it received, as it already had to for capabilities the sender
  derived before moving.
- Deleting the last capability to a device-memory object removes every
  mapping of it, in steps as above, before the object goes.

Programs built for 2.x must be rebuilt: `user` checks the major version.

## 2.1 (2026-12-15): a budget counts pages only

Why: kernel memory (page tables, object chunks, page lists) came from a pool
much smaller than the sandbox, while a budget was sized by the sandbox, so a
budget with pages left could find the pool empty (`docs/limits.md` 1.3). The
fix of "kernel pages" in a second currency is gone: kernel memory grows from
sandbox memory, one account (`docs/limits.md` 3).

Changed, no argument or result moves:

- `SPLIT` takes pages only. The new budget no longer gets a share of "kernel
  pages", and there are none to run out of. Every page a budget holds is
  spendable on memory objects, page tables and kernel objects alike.
- A budget with pages left is not refused a frame for them while the machine
  has free memory; `NO_MEMORY` still means the budget or the machine is out.
- The root budget is the sandbox's free pages less a reserve of 32 (the
  devices' slots).

Programs that ran under 2.0 run unchanged; they may split smaller budgets than
before. `user` checks `minor >= 2.0`'s minor, so it still starts on 2.0 kernels.

## 2.0 (2026-12-15): the caller names the destination slot

Why: the kernel put every new capability in the lowest free slot of the
caller's table. That made two creations in one table not commute (they search
the same table), made it impossible to say "create an endpoint, then derive
from it" without a trap in between, and made multi-threaded programs race on
slot numbers. Review section 2.1.

Changed (every call that makes a capability in the caller's table):

| call | arguments before | arguments now | result before | result now |
|---|---|---|---|---|
| `ALLOCATE` | budget, pages | budget, pages, destination | slot | none |
| `SPLIT` | budget, pages | budget, pages, destination | slot | none |
| `CREATE` | budget, kind | budget, kind, destination | slot | none |
| `DERIVE` | slot, keep, badge | slot, keep, badge, destination | slot | none |
| `THREAD_CREATE` | budget, domain | budget, domain, destination | slot | none |
| `DOMAIN_CREATE` | budget, name0, name1 | budget, name0, name1, destination | slot | none |
| `DEVICE_MEMORY` | control, base, pages | control, base, pages, destination | slot | none |
| `INTERRUPT_CREATE` | control, line | control, line, destination | slot | none |
| `PORTS_CREATE` | control, first, count | control, first, count, destination | slot | none |

`CALL`, `RECEIVE` and `REPLY_RECEIVE`: bits 48 to 63 of the first argument are
now the first slot of the receiver's window (`abi::RECEIVE_BASE_SHIFT`). The
capability in position `k` of a message lands in slot `base + k`, not in the
lowest free slot. `accept` (bits 32 to 47) is now the length of the window and
not a count: a capability in position `k >= accept` is refused, as is one whose
slot is taken when the message is delivered (`REFUSED`; the sender is told, the
receiver goes on waiting). A window that is not all slots is `INVALID`.

Statuses: new `status::OCCUPIED` (10) for a destination that holds a
capability; a destination that is not a slot is `INVALID`. Both are answered
before anything is changed or charged. `DOMAIN_GIVE` answers `OCCUPIED` where it
answered `FULL` for a taken slot. `FULL` no longer means "the caller's table is
full" for any call: it keeps its other meanings (`SPLIT` too deep, mappings
exhausted, a device range held).

There is no "any free slot". A program that wants one asks the `user`
library's slot allocator (`user::slots`), which keeps a free list in user
space, and tries the next slot on `OCCUPIED`. Reason: an escape in the kernel
would bring back the search through the table, which is what this change
removes (`docs/locking.md`, "Slots are the caller's").

Unchanged: the kernel's own placement of the first capabilities of a program
(`abi::boot`, and the capabilities `spawn` is given, which a parent places with
`DOMAIN_GIVE`).

## 1.6 and before

See the history of `abi/src/lib.rs`.
