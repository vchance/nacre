# Regions

Status: **accepted**, 2026-12-18. The portable implementation covers the
region index, attachment and fault delivery policy, reply validation,
page-table updates and bounded teardown. See `core/src/pager.rs`,
`core/src/pager/binding.rs` and `core/src/space.rs`. Host tests exercise
these operations. Loom models the reply, deadline and teardown race.

ABI 4.0 exposes the four M1 calls through `user::pager`. The scheduler
serializes reservations, attachment, page-table updates and teardown
under the world lock. See `core/src/scheduler/mapping/regions.rs` and
`core/src/scheduler/faults.rs`. Ordinary mappings check reservations
even when resuming a partially completed map.

The matrix runs two guest checks. In `lazy`, the parent fills a page
on a write fault and retries the instruction. In `filetest`, one thread
faults on a historical file page and a second thread fetches it over a
file session, maps the frame read-only and replies. The reader checks
the saved bytes and zero tail. A separate test checks visibility before
and after explicit private write-back.

This is the kernel design behind `docs/filesystem.md` section 12.4.4.
That section is the requirement. A name or an argument here may change.
A bound there may not be weakened: 512 pages, 2 048 entries read, at
most three new page-table frames, at most three index frames read to find
a region, no allocation on the fault path, and no hold longer than
`docs/realtime.md` section 7. (Until 2026-12-19 the fourth was at most 64
regions a domain, in one frame; the owner changed it.)

The file-service protocol in `docs/filesystem-service.md` also supports
eager snapshots, private edits and explicit write-back. The test pager
runs in the client and copies a page from a session buffer. Cross-client
cache sharing and a pager loop inside the file service remain future work.

## 1. What a region is

A region is a range of one domain's addresses. Nothing is mapped when
it is made. A holder with the `PAGE` right may later fill the range
from memory that holder owns, and faults inside the range go to an
endpoint that holder names. The kernel does not read a device, allocate
or free a page because of a fault, track dirty pages, or choose a
victim. Those stay in the file service (12.4.2).

The client, or the task that made the client, creates the region. The
pager does not. The client keeps a capability that can delete the
region and derives one with `PAGE` only. The original carries `CONTROL`
and `PAGE` (bit 11). Deleting a `PAGE`-only child leaves the region
intact. Its holder cannot raise the ceiling, change the deadline or
map outside the region. Deleting a capability that has `CONTROL` removes
the region only if no other capability with `CONTROL` names it.

## 2. The record

Each reservation uses a budgeted region object and one mapping record.
The target domain pays for an index of its regions by address: a B+tree of
frames, 100 regions a leaf and 250 children a frame above, at most three
frames high (`core/src/pager/index.rs`). A domain has as many regions as
its budget pays for. Three levels hold over a million and a half before
`FULL` could be answered. Finding a region reads at most three frames and
allocates nothing. `REGION_CREATE` allocates what the insertion needs, at
most three frames, before it changes the tree, and answers `NO_MEMORY`
with nothing changed. Removal joins neighbouring frames that fit in one,
and returns those it empties.
Attaching a pager currently costs one additional frame per attached
region for binding state and one pooled record per source. This is more
space than the original single-record estimate. Failed attachment
returns any new records and leaves a previous attachment intact.
An attached region also takes a place in the kernel's derivation tree, for
the endpoint capability it holds. There are 1 024 such places for all
domains together, and one domain has at most 128 attached regions
(`abi::region::MAX_ATTACHED`, owner 2026-12-19), so that it cannot take them
all alone. `REGION_ATTACH` of an unattached region answers `FULL` at either
bound. Attaching an attached region again takes no new place. A region stays
attached, and counted, until it or one of its sources ends: the end of its
endpoint does not detach it. Unattached regions are bounded by budgets only.
These are the fixed bounds left here, until places move into what holds them
(`docs/limits.md` L6).

The record holds:

| Field | Rule |
|---|---|
| Domain | The domain whose addresses these are. The domain's end is one teardown path (section 8) |
| Start, pages | Page aligned, inside program memory, no overflow. Zero pages is `INVALID`. A range that overlaps a region or a mapping of this domain is `OCCUPIED` |
| Ceiling | The most any entry may allow: read; read and write; read and execute. The same three values as `abi::memory`, and no other. Write and execute together is `INVALID`, as `MAP_INTO` already refuses |
| Deadline | Nanoseconds a thread of the domain may stay stopped on a fault in this region. `NEVER` (`u64::MAX`) arms no timer. Any other value arms the thread's one timer entry. The pager cannot change it |
| Sources | Up to two memory objects the pager holds, named by `REGION_ATTACH`. Empty until then |
| Endpoint, badge | Where a fault in the range is queued, and the badge on that message. Empty until attach. The kernel holds a capability derived from the one given, as `FAULT_HANDLER` does |

The record is linked on the domain's mapping ring and, once attached,
on each source object's mapping ring. `REVOKE`, `DELETE` and a domain's
end walk their own rings (`docs/limits.md` 4.2). Destroying either
source finds the region without a search.

Each source link keeps its memory object alive until the final shootdown.
The frames stay charged to their original budget. Losing the last source
capability, revoking the derivation or destroying the source budget
drains both links before those frames can be reused.

## 3. Calls

Calls 61 to 64 are `REGION_CREATE`, `REGION_ATTACH`, `REGION_MAP`
and `REGION_UNMAP`, respectively. The caller supplies capability slots
from its own table. Creation takes the destination slot as argument six.
A successful unmap returns 1 in the second result register when complete
or 0 to repeat with the same arguments.

`REGION_MAP`, `REGION_UNMAP` and `REGION_PROTECT` are operations of the
same kind as `MAP` (`docs/queue.md` 6.2). They need the queue's stage
Q1 only, and they are not queued until M2. Fault messages are not
queued operations: `RECEIVE` stays a call.

### 3.1 M1

`REGION_CREATE (domain, address, pages, ceiling, deadline, destination)` → a region
capability. Needs `CONTROL` on the domain. The domain's budget pays the
record and the index frames the insertion needs, if any.
`NO_MEMORY` if it cannot. `GONE` if the domain is ending. The overlap
test reads the index (at most three frames, twice) and the page-table
entries that cover the range. The range is aligned so that "empty" is
read from those entries and the read is at most 2 048 of them. A range
whose alignment would make the read longer is `INVALID`, not stepped.
A 64 GiB span meets the bound when it is aligned to entries above the
leaves, which is what 12.4.5 asks the library to reserve. The hold
stays inside the bound by that alignment, not by splitting the span.
Each table is scanned in place, one read an entry. A table left empty by
an ordinary `UNMAP` stays and costs 512 reads. A hold that runs out of
reads frees the tables below the root that it read from end to end and
found empty (at most four), after a shootdown, refunds them to the
domain, and the kernel makes the call again after the caller has been
preemptible: the caller sees one call. Every hold starts the check from
the beginning, so the last one sees the whole range at once. If a hold
that runs out found no such table, the answer is `INVALID`. Tables freed
before a later `OCCUPIED` or `NO_MEMORY` stay freed. A thread that keeps
mapping and unmapping in the range keeps the call going; it stays
preemptible.

The test sees page-table entries and reservations only. The unmapped
tail of a `MAP` still being made is not seen: the region is made over it,
and that `MAP` answers `BAD_ADDRESS` when its next step reaches it,
undoing what it mapped.

`REGION_ATTACH (region, source0, source1, endpoint, badge)`. Needs
`PAGE` on the region. `source0` is a memory capability the caller holds,
or `NO_SLOT`. `source1` is the same. At least one source is required.
The endpoint needs `SEND`. The kernel derives a capability from it and
keeps that child in the region, in no table. A second attach replaces
the sources and the endpoint: the old derived capability is deleted,
and the region is unlinked from the old objects' rings and linked onto
the new ones. The binding refuses a change of source or source rights
while translations remain. Otherwise a surviving translation could name
a frame whose object no longer knows to unmap it. Unmap first and wait
for the last shootdown. An endpoint-only change can preserve mappings.
During an unmap or source teardown the binding refuses all reattachment.
The badge is the caller's word and is not interpreted.

A fault waiting on the old pager when the endpoint or the badge changes
is delivered again to the new one, keeping the deadline it had. An answer
through the old reply object is `GONE`. With the same endpoint and badge
the fault is left where it is, and the pager that has it may answer it.

`REGION_MAP (region, page, source, object page, count, access)`. Needs
`PAGE`. `source` is 0 or 1 and must be one `REGION_ATTACH` named.
`page` and `object page` are page offsets. `count` is at most **512**.
A larger count is `INVALID`, not stepped: the caller repeats the call.
`access` is within the ceiling, contains `READ`, and is not write and
execute together. The pages lie inside the region and inside the
source object. The call writes the entries. It may fill a hole or
replace an entry. It does not raise access; that is M2. A replace that
would raise access is `INVALID` in M1. New page-table frames, at most
three for 512 pages, are taken from the region's domain. `NO_MEMORY`
if it cannot pay, and nothing this call wrote is left behind: the
frames it took and the entries it wrote are released before it
answers, as a `MAP` that cannot finish unmaps what it mapped. A
shootdown happens only when an entry was replaced. Filling a hole has
none.

A run across a 1 GiB boundary of a fresh address space can need four or
five new table frames. The kernel then takes the call in two holds: the
first links three of the tables, empty, and writes no entry; the second,
after the caller has been preemptible, checks everything again and maps
the whole run. The caller sees one call that maps everything or nothing.
If the budget cannot pay for all the tables the first hold answers
`NO_MEMORY` and links none. If the second fails after all (the budget was
spent in between, or the region or source went), the empty tables stay,
charged to the region's domain, like other empty tables. A replacement clears the old entries, publishes
the clears, performs one synchronous shootdown and installs the new entries.

`REGION_UNMAP (region, page, count)`. Needs `PAGE`. Clears entries. One
hold clears at most **512** present pages or reads at most **2 048**
entries, whichever comes first, and does one shootdown if it cleared a
present page. A last-level table from which it cleared the last entry is
unlinked before the shootdown, freed after it and refunded to the
domain; the reads that find it empty are among the 2 048. Teardown
(section 8) does the same. The record remembers how far it got. The caller repeats
the call until it answers done. Between holds the caller is
preemptible. A `REVOKE` or a domain end that meets a half-finished
unmap continues it, as a half-made mapping is continued today.

### 3.2 M2, not part of the first build

`REGION_PROTECT (region, page, count)` removes write from entries and
leaves them readable. The hold bound is `REGION_UNMAP`'s. It does not
change the ceiling.

Raising an entry's access, still within the ceiling, is allowed from
M2. Raising is a replacement and takes a shootdown. Both architectures
have to drop the old translation. A raise above the ceiling stays
`NOT_PERMITTED`.

`REGION_AGE` is M3 and is not specified here. 12.4.4 asks for it only
by measurement.

## 4. Faults

A data or instruction fault at an address inside a region of the
faulting thread's domain goes to the region's endpoint. It does not go
to the thread's fault endpoint, and it is not recovered. The test is
the first thing `Scheduler::fault` does, before `recovered`
(`docs/ipc.md` decision 51). An address in no region takes today's
path.

Two faults in a region take another path. An access the ceiling never
allows (a write to a read-only region, a fetch from a region without
execute) is an ordinary fault, with no cause. And if the page's entry
already allows the access, because the pager mapped it for another
thread's fault meanwhile, the thread runs the instruction again and
nothing is delivered. That is done only for a translation or permission
fault: a misaligned access or a bus abort is delivered as below.

The kernel stops the thread, arms the deadline (section 6), and queues
a message as if the thread had called. The queue entry is the thread.
Nothing is allocated. Info is `FAULT | CALLED`. The label is a new
kind, **region**, distinct from memory, illegal instruction, breakpoint
and other, so a pager cannot mistake it for a fault it is supposed to
answer as a supervisor. Only the kernel sets `FAULT`.

Words, and nothing else:

| Word | Contents |
|---|---|
| 0 | the region's badge |
| 1 | the faulting page's offset in the region, in pages |
| 2 | the access: read, write or execute, the values in `abi::fault` |
| 3 | zero |

No instruction pointer and no register is sent (12.4.4). The pager
learns which region and which page, not where in the client the access
was.

`REPLY` label **1**, with every word zero, resumes the thread at the
faulting instruction. The access is retried. A nonzero word on that
reply is badly formed.

`REPLY` label **4**, word 0 the cause and the other words zero, fails
the fault (section 5). Label 4 is not the handler answer that ends a
thread or a domain. Those stay labels 2 and 3 on a fault delivered to
a fault endpoint.

Any other reply — label 2, label 3, another label, a capability, a
nonzero spare word — is badly formed. A badly formed reply **fails the
fault** with cause `PAGER_GONE`. It does not end the thread and it does
not end the domain. A pager must not be able to do, through a reply,
what 12.4.8 says it cannot do.

A fault in flight holds one reply object, the one `RECEIVE` bound. That
object is the pager's, created by the pager, and the number of them is
the pager's limit. The kernel's limit is the endpoint's queue, which is
the threads themselves. Further faulting threads wait on the endpoint,
inside the deadline that was armed when each faulted.

A fault in the pager's own domain is not redirected by a region the
pager attached for a client. The faulting thread's domain is what is
searched.

## 5. Failing a fault

The kernel then raises an ordinary memory fault for that thread, kind
memory, with the address, the instruction pointer and the access, as
`docs/faults.md` section 8. The cause is carried with it.

On that second fault the order of decision 51 applies: a data fault
whose instruction is in the domain's `RECOVER` range is recovered; an
instruction fetch is delivered, as decision 50; otherwise the thread's
fault endpoint, then the domain's, then the domain ends.

ABI 4.0 changes the recovery convention. The first argument register
holds the fault address. The second (x1 on AArch64, rsi on x86-64)
holds the failure cause, or zero for an ordinary recovery. Every other
register is as the fault left it. Rebuild programs that check the ABI
major version and review any custom recovery code.

A fault delivered to a handler carries the cause in the message label.
Label 0 is today's fault. A nonzero label on a message that also has
`FAULT` is the cause. The four words are unchanged, so a handler that
only reads the words still sees a memory fault. A handler that wants
the reason reads the label. ABI 3.6 never delivers a fault with a
nonzero label, so this too waits for M1.

Causes named by 12.4.8, as numbers chosen at acceptance:

| Cause | Who may set it | When |
|---|---|---|
| `RANGE` | the pager | the access is in a page wholly past the end of the file, or past a truncate that has already unmapped |
| `IO` | the pager | the device failed the read |
| `CORRUPT` | the pager | the chunk failed its hash; nothing unverified was mapped |
| `NO_SPACE` | the pager | the first write could not reserve space; the page stays as it was |
| `NO_MEMORY` | the pager | the client's budget could not pay for a page table or a private page |
| `REVOKED` | the pager | the grant is gone |
| `LOCKED` | the pager | the volume is locked |
| `FAILED` | the pager | the pool has failed |
| `PAGER_TIMEOUT` | the kernel only | the deadline fell due |
| `PAGER_GONE` | the kernel only | no pager, a dead endpoint, a source that has gone, or a badly formed reply |

The implementation carries a cause in the 32-bit message label. The
pager may supply any nonzero value that fits that label except the
reserved labels `REGION`, `PAGER_TIMEOUT` and `PAGER_GONE`. An invalid
value fails the fault with `PAGER_GONE`. Checking the full word before
encoding the label prevents a wider cause from setting IPC flags.

## 6. The deadline

When the thread stops, if the deadline is not `NEVER`, the kernel arms
that thread's one timer entry for the region's deadline, measured from
this fault. Receiving the fault does not arm it again and does not
extend it.

The timer queue lock is below the reply lock in `docs/ipc.md` 4.13. The
deadline path drops the timer lock before it takes the endpoint or the
reply, which is the order those ranks already require. What it has to
do is noted and done after the timer lock is released, the same shape
as `docs/faults.md` section 8.

If the deadline falls due first:

- The thread is taken off the endpoint queue, or unbound from the reply
  object if the pager has already received the fault.
- The pager's later reply answers `GONE`.
- The kernel fails the fault itself, cause `PAGER_TIMEOUT`.

One of the deadline and the reply wins. A thread is not resumed twice
and is not left stopped with nobody able to answer. The loom model is
section 11.

`THREAD_STOP`, `EXIT` and `DOMAIN_END` end a thread stopped on a region
fault as they end any faulted thread. The pager's reply then answers
`GONE`.

## 7. What the kernel does not turn into a fault

A call that makes the kernel touch program memory — a queue completion,
the buffer-filling entropy call, the write-to-user primitive — at a
region address with no entry answers as it does for any unmapped
address. It does not queue a fault and it does not arm a deadline.
12.4.4's last row. The kernel never waits for a pager.

## 8. Teardown

Four ways in. Each unmaps in the steps `docs/realtime.md` section 7
already has for a mapping: at most 512 pages or 2 048 entries a hold,
one shootdown a hold, the caller or the domain's end-thread preemptible
between holds. No step waits for the pager.

| What goes | What the kernel does | A later fault |
|---|---|---|
| The last `CONTROL` capability of the region (`DELETE`, `REVOKE`, the domain's end) | The range is unmapped by those steps. The derived endpoint capability is deleted. The record leaves both source rings and the domain's ring, then the record is freed. A domain's end does this for every region on its ring before it frees the frame | There is no region. The access takes today's fault path |
| A source object (the pager drops its last capability, or the pager's budget is destroyed) | Every region on that object's ring is unmapped by the same steps and detached from **both** sources. A region is not left attached to one of them. This is inside the `DESTROY` or the capability deletion that already unmaps mappings of that object | `PAGER_GONE` |
| The endpoint (closed, revoked, or the derived capability removed) | The region stays. Its endpoint capability is gone. Pages already mapped stay until something unmaps them | `PAGER_GONE` |
| A thread of the domain, while it is stopped on a fault in the region | Ended like any waiting thread. If it was the last started thread, the domain ends, which is the first row | — |

A fault already queued or already received when teardown starts has one
of these outcomes, and no other: the pager's reply wins and the thread
is resumed, and a later access faults again if the entries have gone;
or the fault is failed with `PAGER_GONE`; or the thread is ended
because it or its domain was ended. It is not left waiting past the
deadline, and it is not resumed onto a frame the source's end has
already freed. The unmap finishes, and the shootdown finishes, before
those frames are reusable. That is the mapping rule, applied to the
region's entries.

## 9. Lock order

No new lock and no new rank. `core/src/sync.rs` is not given a region
lock.

| Path | Order, outermost first | Bound of one hold |
|---|---|---|
| `REGION_CREATE`, `REGION_ATTACH`, `REGION_MAP`, `REGION_UNMAP`, `REGION_PROTECT` | The world lock, then every capability table in ascending order, as `MAP` and `MAP_INTO`. No endpoint lock | Section 3. A shootdown waits only for cores in that domain, as `core/src/shootdown.rs` does now, and the wait sits inside the world lock, as it does for `MAP` |
| Raising the fault | The fault path's locks (`docs/faults.md` section 8): world lock, every table, then the region's endpoint, the reply, the thread's link, the thread. The region is found in the domain's index before the endpoint lock. The timer entry is armed after the thread lock and before those locks are dropped, or the arm is noted and done once they are dropped: the timer lock stays inside its rank | Finding the region reads at most three index frames. No allocation. The queue and the reply are the existing fault hold |
| The deadline | Timer lock released first. Then the same object locks as a reply that unbinds a fault. Never the timer lock while holding them, and never them while a later take of the timer lock is still held | One thread |
| Teardown | The locks of the path that caused it (`DELETE`, `REVOKE`, `DESTROY`, domain end). The region adds a ring walk those paths already do for mappings | Section 8 |

`REGION_MAP` from a pager that is inside `RECEIVE` does not hold the
endpoint lock. The pager's call takes the world lock on its own. The
faulting thread holds none. A pager that called `REGION_MAP` while
holding an endpoint lock would invert the order; the kernel call does
not do that, and the file service's one thread receives, then maps,
then replies, as a separate call each.

## 10. Who pays

`docs/limits.md` 3 is unchanged. One payer a page.

| Memory | Payer |
|---|---|
| Region object, mapping records, index and attachment state | The target domain |
| Page tables under the region | The domain, counted as 4.3 counts them now. A leaf table that a region's unmap empties is freed and refunded; other empty tables remain charged until address-space teardown |
| Frames of a source object | Whoever already paid for that object. A `VERSION` or `SHARED` cache page is the file service's. A private page is the client's, allocated by the service from the budget the client moved |
| The thread, its queue link, its timer entry | The thread's domain, inside the thread object, as every fault is now |

No page is paid for by nobody. The kernel does not grow a cache.

## 11. Validation

`loom_pager_reply_deadline_and_teardown` models the first race.
`loom_pager_bad_reply_deadline_and_teardown` exercises the malformed
replies in scenario 3 under the same race. It checks the reply slot
and recovery outcome. Domain liveness is outside this model. Host
tests in `core/src/tests/regions.rs`, `faults.rs` and `mapping.rs` cover
the scheduler paths. The other scenarios below still need dedicated
Loom models.

1. **One winner.** A fault is queued, the deadline is due, and a reply
   is in flight. Exactly one of resume, `PAGER_TIMEOUT`, and `GONE` on
   the late reply. Never two resumes.
2. **Four teardowns against a fault in flight.** Delete the region
   capability, destroy a source, close the endpoint, end the domain.
   Outcomes are only those in section 8. A source's frames are not
   reused while an entry or an in-flight resume can still name them.
3. **A bad reply.** Labels 2 and 3, a capability, and a cause of 0 or
   `PAGER_TIMEOUT` fail the fault with `PAGER_GONE` and leave the
   domain running.
4. **`RECOVER` is second.** A fault in a region whose instruction is
   inside the recovery range is delivered to the pager. It is recovered
   only after a fail reply or a deadline. An instruction fetch that the
   pager fails is delivered, not recovered.
5. **A hole is not a fault when the kernel is the one touching it.** A
   copy-out at an empty region address returns the unmapped answer and
   queues nothing.
6. **Replace then reply.** An entry replaced by `REGION_MAP` is not
   visible to another core half-written, and a shootdown happens before
   the call answers. Filling a hole has no shootdown. An access above
   the ceiling is refused and leaves the old entry.
7. **Both rings.** Destroying source 0 detaches the region from source
   1 as well. A fault afterwards is `PAGER_GONE` and does not map from
   the survivor.

## 12. What this note leaves in user space

The file service owns cache policy and write-back. Its session-level
`MAP`, `MAP_PAGE`, `MAP_STORE`, `WRITE_BACK`, `MAP_STAT` and `UNMAP`
are documented in `docs/filesystem-service.md`. Shared writable mappings,
`MSYNC` and `ADVISE` remain outside this implementation.

`BIND` is still stage QB. Its lock protocol is `docs/queue.md` 18.1 and
is not settled. Without it a file service that waits for calls and for
faults needs a second thread, which 12.4.4 already says. This note does
not design `BIND`.

## 13. Open questions

1. Section 3.1's alignment rule for the emptiness check. 12.4.5 wants
   one region of 64 GiB a ceiling. This note allows that span when the
   check reads at most 2 048 table entries, and refuses a span that
   would read more. A reader should check, on both architectures, that
   a 64 GiB range aligned above the leaves really is at most 2 048
   entries, and that one region a ceiling is still enough for the three
   12.4.5 describes.
2. Section 5's use of the reply label as the cause on the second
   fault, and of the second argument register on `RECOVER`. Both change
   ABI 3.6 the moment M1 is built. A reader should look for a handler
   or a recovery stub that already treats a nonzero label, or a
   nonzero second register, as its own.
3. Section 8 against `mapping.rs` and `docs/limits.md` 4.2 as built.
   The four directions were required by 12.4.4 and reasoned from the
   notes. They have not been read off the mapping code line by line.
4. Section 9 against `core/src/sync.rs`. In particular that arming a
   timer from the fault path, and unbinding a reply from the deadline
   path, never take a lock above one they hold.
5. Whether a region linked on two object rings fits the mapping-record
   rings as built, or whether a record today assumes one memory object.
6. Section 6 of `docs/filesystem.md` 12.4.12: this note adds no hold
   longer than the rows in `docs/realtime.md` section 7, and it adds
   nothing that makes those holds rarer. The admission question stays
   open.
