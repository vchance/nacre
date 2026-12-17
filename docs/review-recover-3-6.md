# A hostile read of ABI 3.6: unmap notices and `RECOVER`

2026-12-16. Subject: branch `recover-1` at `c4c9320` (five commits on
`d3a315c`): the unmap notice of `MAP`, `RECOVER` (call 56), the feature bit
`RECOVERY`, `user::guarded`. The reader did not write the branch. Every
file and line below is as of `c4c9320`. This document is committed on
`master`, not on the branch, so that it merges with or without it.

What was done: the diff was read whole; `docs/ipc.md` (4.15, step 9,
decisions 46 to 52, open question 4), `abi/CHANGELOG.md`, `CONTRIBUTING.md`,
`docs/review-filesystem-f3.md` F-1; the fault path, both architectures'
decoders and return paths, `user/src/guarded.rs`, the tests. Run locally:
`cargo test -p nacre-core --lib recover` (14 pass), two throwaway tests
written to confirm R-1 (both failed as predicted; not kept), debug kernel
builds for both targets, and a disassembly of the guarded routines in the
built `threads` program. **Not run: QEMU, the matrix, loom, Miri.**

Count: 0 blockers, 1 high, 5 medium, 8 low.

## What held up

These were attacked and found sound; they are listed so nobody does it twice.

- **`RECOVER` gives no new reach.** `start`, `end` and `resume` must be in
  program memory (`core/src/scheduler.rs:4091`); the thread goes on in user
  mode in its own domain; the range is read from the faulting thread's own
  domain under the global lock (`:4112`). A domain can already jump anywhere
  in its own memory. A `resume` that is not mapped, not executable or (on
  AArch64) misaligned is an instruction fault, which does not recover, so
  there is no kernel loop. On x86-64 the resumed frame keeps vector 14 and
  leaves by `iretq` (`kernel/src/arch/x86_64/user.s:18`), and program memory
  is below 2^47, so the SYSRET hazard does not arise.
- **Registers.** The fault exit of each loop needs only what the fault left:
  x2 on AArch64, rcx on x86-64. Neither loop uses the stack, so the red zone
  and the return address are untouched. The disassembly shows the range is
  exactly the four instructions (AArch64) or the one `rep movsb` (x86-64).
  The two-word answer is returned in x0/x1 and rax/rdx, as the C convention
  has it for a 16-byte struct.
- **The changed `MAP`.** The only caller of `call::MAP` outside tests is
  `user::map` (`user/src/lib.rs:615`), which passed and passes zero in both
  new words. With `bits` zero the third word is not read
  (`core/src/scheduler.rs:4067`), so slot 0 being a real slot is harmless.
  The stable interface is the `user` library, and a minor version may give
  a meaning to a word that was zero; no existing program changes.
- **Reuse of the notification's id.** The record's name is checked by
  generation (`core/src/object.rs:748`) under the global lock held
  exclusively, so the notification cannot go between the lookup and the
  signal. Its signalling is the same three lines as `SIGNAL`, the interrupt
  and the overrun paths.
- **A new domain in an old slot** starts with no range
  (`core/src/scheduler.rs:3123`), and a stepped `MAP` that is overtaken
  clears its notice (`mapping.rs:451`), so no double notice was found.
- **The page of records.** The header is 24 bytes, (4096 - 24) / 96 = 42,
  and the size is asserted (`core/src/records.rs:135`).

## Findings

### R-1. A removal somebody else began, finished by the mapper's `DELETE`, gives no notice (Medium; confirmed)

*Evidence.* `mapping.rs:510`: the notice is given unless the hold that
removes the *last* page is the mapper's own (`allowance.quiet == Some(d)`).
But a `REVOKE` (`revoke.rs:138`), a `DESTROY` (`teardown.rs:511`) or a
domain's end unmaps a mapping in part and leaves it for the next hold, and
does not mark the mapper's capability as being deleted. The mapper's
`DELETE` (`mapping.rs:630`, `:661`) may take that next hold. `abi/src/lib.rs`
(`MAP`) and the CHANGELOG promise the notice for "anything but the mapper's
own `DELETE`", and decision 47 covers only the opposite order.

*Scenario.* A session's memory is more than 512 pages (or follows other
mappings in the same `REVOKE` batch). The client's budget is destroyed; the
first hold takes the upper 512 pages out. A worker thread of the service,
on another core, takes `Lost` from a guarded copy and cleans up: it deletes
the session's memory capability. Its `DELETE` removes the rest, quietly.
The thread of the service that waits on the notification to reap sessions
is never woken; the session's slot and bit are never given back. Two
throwaway host tests (a `REVOKE` and a `DESTROY`, each paused after its
first hold, then a second thread's `DELETE`) ended with no bits pending.

*Fix.* Remember in the record that a hold which was not the mapper's own
took pages out of it (one bit, set in `unmap_some` when `take != 0` and the
allowance is not quiet for the domain), and signal at removal if it is set.
Simpler, and the owner may prefer it: always signal, the mapper's own
`DELETE` included, and drop `Allowance::quiet`. Either way add the two tests
and a loom model of `REVOKE` against `DELETE` with a waiter.

### R-2. Nothing shows the matrix ran, and only the matrix tests the machine-dependent half (High, as a condition of merging)

*Evidence.* `CONTRIBUTING.md`: the matrix is run by hand on a Mac "before
merging kernel changes". No commit message of the branch says it was. The
host tests use `Fake::recover_at` (`core/src/fake.rs:643`); the real
`set_argument` on both architectures, both assembly loops, the resumed
exception return, and the three new matrix lines plus
`consumer: access revoked, told` exist only in programs that boot under
QEMU. The record also shrank a page from 50 mappings to 42, and whether any
program's fixed budget was sized to the old number shows only there.

*Scenario.* A register convention that is wrong on one architecture, or a
program that now needs one more page of records, passes every check this
branch is known to have passed.

*Fix.* Run `python3 scripts/test-matrix.py --jobs 3 --timeout 240` on the
branch after R-1 is fixed, and say so in the merge commit. This reader
could not (no QEMU by instruction); both kernels build and the loops
disassemble as written.

### R-3. The two example programs wait for a notice that need not come (Medium)

*Evidence.* `user/src/bin/consumer.rs:88-89`: any `Err` from the guarded
copy is taken for revocation, and `wait(gone)` has no deadline.
`user/src/recover.rs:71` does the same with a deadline. But every data fault
in the range recovers (decision 49), a permission fault included.

*Scenario.* A hostile client hands a service a memory capability without
`WRITE`. `MAP` makes the mapping read-only (`core/src/scheduler.rs:4086`).
The service's guarded write answers `Lost` at an address inside a mapping
that is still there. A service written after the consumer waits for the
notice for ever; if it has one thread, it serves nobody again. R-1 gives
the same hang by another road.

*Fix.* State the rule in `user/src/guarded.rs` and in decision 49, and make
the examples follow it: on `Lost`, check that the address is inside the
session's mapping (if not, it is the program's own bug: end), then close
the session by deleting the capability; never block on the notice. After
the `DELETE` returns, take the session's bit without waiting before the bit
is used for another session. Give `Lost` a helper that checks the address
against a range.

### R-4. `RECOVER` comes before the fault handler, and the file system note has it after the pager (Medium)

*Evidence.* `core/src/scheduler/faults.rs:114`: `recovered` is asked before
`raise`. `docs/filesystem.md` 12.4, row "The answer": a region fault goes
to the pager first, and a `RECOVER` range applies when the pager *fails*
it. Decision 51 says "before any handler" and does not mention the
conflict.

*Scenario.* Today: a program whose handler maps pages lazily (the `lazy`
test's pattern) and which also uses guarded copies gets `Lost` for a page
that its handler would have mapped. Later: a guarded copy from a
memory-mapped file that is merely not paged in fails instead of paging in,
which makes guarded copies useless on exactly the memory 12.4 wants them
for.

*Fix.* Not needed to merge. Record the order as open in decision 51 and in
12.4, and decide it before regions are built: recommended, a region fault
goes to its pager first and `RECOVER` applies to what the pager fails;
a domain's ordinary fault handler stays after `RECOVER`.

### R-5. One range with one resume address is tight for the ring library (Medium, design)

*Evidence.* `docs/limits.md` 4.2 (new paragraph): "a second routine can
live beside the first inside the one range". The range has one `resume`
(`Recovery`, `core/src/scheduler.rs:396`). The `ring` crate needs guarded
atomic loads and stores as well as copies (`ring/src/mem.rs:59-126`), it is
another crate, and it builds on the host.

*Scenario.* Every guarded routine of a program must sit in one contiguous
section and share one error exit, so all must be leaf routines with one
return convention, and the kernel's "address in the first argument
register" must suit all of them. `user::recover` is public
(`user/src/lib.rs:637`), and a second library that calls it silently takes
the range from `guarded`.

*Fix.* Not needed to merge. Before the ring crate moves: put all guarded
routines (copies and atomics) in `user::guarded`, one section, one exit,
and have `ring` reach them through a trait whose host implementation is
the plain access. Make `recover` private to the library or have `arm`
refuse to replace a range it did not set.

### R-6. The bounds note does not have the new wake-ups (Medium, a claim the code changed)

*Evidence.* `docs/realtime.md:236` and `:241` bound a `DELETE` hold and a
`DESTROY` step by pages and shootdowns. Since 3.6 a hold that removes a
mapping also signals a notification and wakes its waiters
(`mapping.rs:524-533`): up to 16 mappings a `REVOKE` batch, each up to 64
wake-ups, each wake-up found by a scan of the waiters. The note was not
changed; `grep RECOVER docs/realtime.md docs/faults.md` finds nothing.

*Fix.* Add the wake-ups to the rows of `DELETE`, `REVOKE`, `DESTROY` and a
domain's end in `docs/realtime.md`. Say in `docs/faults.md` that a
recovered fault never reaches a handler.

### R-7. On AArch64 every data abort recovers, whatever its cause (Low)

*Evidence.* `kernel/src/arch/aarch64/exception.rs:78`: class 0x24 becomes
`Fault::Memory` without a look at the fault status. An alignment fault and
a synchronous external abort recover too, and for the second the fault
address register may not be valid, so the thread is handed a stale address
(possibly another program's last fault). x86-64 differs in the other
direction: a non-canonical address is a general-protection fault and does
not recover (decision 50 says so).

*Fix.* Recover only translation, access-flag and permission faults; report
the rest as before. Note the difference between the machines in the `user`
documentation of `guarded`.

### R-8. A supervised program can hide all its data faults (Low)

*Evidence.* `RECOVER` needs no capability and takes any range, the whole of
program memory included (`tests/recover.rs`, `recover_checks_its_range`
sets `base..end`). Recovered faults are not delivered and not counted
(decision 51); there is no metric for them.

*Scenario.* A parent that set a fault handler to see a child's crashes, or
to map lazily, is not asked. No authority is gained: the child harms only
itself. But a program spinning on recovered faults is invisible, and each
one takes the global lock.

*Fix.* Count recovered faults per domain in the metrics. Consider letting
whoever makes a domain forbid `RECOVER` in it.

### R-9. The notification must not be paid for by the client (Low, guidance)

*Evidence.* The name is weak (decision 48). If the notification's budget
is the one destroyed, it may go before the mapping does, and then nothing
is signalled (`mapping.rs:525`).

*Fix.* Say in the documentation of `map_with_notice`: the notification is
made from the mapper's own budget.

### R-10. A notice outlives the right to signal, and weak names wrap (Low)

*Evidence.* The right is checked when the mapping is made
(`core/src/scheduler.rs:4070-4076`). A holder whose `SIGNAL` capability is
later revoked still has one signal per mapping it made, which it can fire
by revoking its own memory. The interrupt and overrun bindings behave the
same way, so this is the house rule, but it is not written for `MAP`.
Separately, generations come from one 32-bit counter (`object.rs:692`);
a record may now hold a stale id for as long as its mapper likes, so after
2^32 objects have been made a notice could reach a stranger's
notification. Hours of work for one forged bit.

*Fix.* Write the first into the `MAP` documentation. For the second,
nothing now; note it where the counter is.

### R-11. `map_with_notice` and `arm` do not look at the feature bit (Low)

*Evidence.* `user/src/lib.rs:625`. A kernel before 3.6 ignores the two new
words, maps, and never gives a notice.

*Fix.* Check `feature::RECOVERY` once in `arm`, and refuse
`map_with_notice` without it.

### R-12. Test coverage leaves the races to hand reading (Low)

*Evidence.* One loom model (a notice against a wait). The fuzz target has
no oracle for notices: it does not check that a removed mapping with bits
signalled, so R-1 could not be found by it. The on-target `fuzzer` program
passes random words to `MAP`, whose fourth word is now mostly non-zero, so
most of its `MAP` calls stop at the notification check.

*Fix.* The loom model of R-1. In the fuzz target, count mappings made with
a notice and compare with the bits seen where no `DELETE` was the mapper's.

### R-13. The acceptance rule's day has not passed (Low, process)

*Evidence.* `CONTRIBUTING.md`: a note that fixes an ABI is accepted only a
calendar day after it was committed and after a hostile read. Decisions 46
to 52 were committed on 2026-12-16, and this is the hostile read.
`docs/ipc.md` keeps the status "proposal, partly built", as the earlier
steps did, so the code merges as built and the note is not thereby
accepted.

*Fix.* None, if the note's status stays "proposal". It may be marked
accepted from 2026-12-17, with R-1 answered.

### R-14. Small things in `guarded` (Low)

- The loops copy a byte at a time (`user/src/guarded.rs:37-40`, `:68`).
  Fine for descriptors; a word read through them can be torn by a hostile
  peer, so what is copied is validated after the copy, never before.
- `consumer.rs:88` spins on a guarded copy without a pause, as the plain
  read did before it; that is the test, not a pattern.

## Deviation 6: the ring crate is not on guarded access

**Acceptable to merge with**, on two conditions: finding F-1 of
`docs/review-filesystem-f3.md` stays open (the branch already says so
there and in `docs/filesystem.md` 12.3), and nothing claims that a service
"outlives its client" without the words "outside the ring library". The
kernel's half is useful alone and is the larger risk to leave unmerged; the
ring change touches the crate's one unsafe module and wants its own review
(and R-5 decided first).

**What the file service must do until the ring crate moves:**

1. Allocate every session's rings and pools from **its own budget**, a
   fixed number of sessions of a fixed size, and derive the client a
   capability to them (F-1, fix (a)). Not from a budget the client split
   and moved: that goes when the client's does.
2. Never hand `ring::Region` memory that anyone but the service pays for.
3. If it maps client-paid memory at all (bulk data), touch it only through
   `user::guarded::copy`, `copy_in` and `copy_out`: no slices, no
   references, no atomics. Call `guarded::arm()` once at start, before any
   other thread, and let nothing else call `recover`.
4. On `Lost`: if the address is outside that session's mapping, end (its
   own bug); otherwise close the session by deleting the capability. Do
   not wait for the notice. After the delete, take the session's bit
   without blocking before using the bit again (R-1, R-3).
5. Make the notification for notices from its own budget (R-9).

## Verdict

**May be merged after these fixes**, not as is:

1. R-1: fix the lost notice (or make it always signal), with its tests.
2. R-2: run the matrix on both architectures and record it.
3. R-3: the rule for `Lost` written down, and the examples following it.
4. R-6: `docs/realtime.md` and `docs/faults.md` brought up to the code.

R-4, R-5 and R-7 to R-14 may follow the merge; R-4 and R-5 must be settled
before memory-mapped regions and before the ring crate moves, respectively.

## Decisions for the owner

1. **When a service deletes its own mapping while the kernel is already
   taking it away, should it still be told?** Recommended: yes. Simplest is
   to tell it every time a mapping with a notice goes, its own delete
   included; the service ignores a notice for a session it has closed.
2. **May 3.6 merge while the ring library can still be killed by a client
   going away?** Recommended: yes, with the file service paying for session
   memory itself in F3, as F-1 already recommends.
3. **A program reads a memory-mapped file page that is not loaded yet,
   inside a guarded copy: load the page, or fail the copy?** Recommended:
   load it (the pager first, `RECOVER` only when the pager fails). The code
   today would fail the copy; nothing uses regions yet.
4. **May a parent forbid `RECOVER` in a program it starts, and should
   recovered faults be counted?** Recommended: count them now; add the
   switch only when a supervisor needs it.
