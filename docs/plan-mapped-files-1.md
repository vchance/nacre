# Mapped files, stage 1: a plan

Status: **proposal, 2026-12-31, for the owner to read. Nothing here is built
or approved.** Written against `origin/master` (0afbd930, ABI 5.2). Marks: a
`file:line` is read in the code for this plan. *Est.* is an estimate. *Doc* is
taken from an old note and not re-checked. No build or test was run.

Stage 1 is FM1 of `docs/filesystem.md` 12.4.13: on-demand read-only maps of a
fixed version (`VERSION`), private maps (`PRIVATE`), eviction by unmapping.
Not reopened: shared writing (FM2) only when a program needs it; no swap; the
kernel has no page cache and never reads a disk for a fault.

## 1. Short answer

1. The kernel part of FM1 is already built: the four region calls, fault
   routing, the deadline, fail causes, teardown (`abi/src/lib.rs:640-646`,
   `core/src/scheduler/mapping/regions.rs`, `core/src/scheduler/faults.rs`,
   `docs/pager.md`). `BIND` is not built, and stage 1 does not need it.
2. Make the **client's own library the pager** (a thread in the program, as
   `filetest` does), and keep the file service a plain call server. This
   needs no kernel change, no `BIND`, and no memory from the service's 32 MiB.
3. A file service restart then cannot take a program's mapped memory away,
   and one program cannot stop the service or another program.
4. The price: no page is shared between programs, so ten programs that map
   the same library hold ten copies. That is acceptable at 8 sessions and is
   the reason a service-side pager is a later stage, decided by measurement.
5. Gate everything on a measurement boot (step 0) that costs 150 lines.

## 2. What exists, what is missing (question 1)

| Piece | State | Evidence |
|---|---|---|
| Region objects, `REGION_CREATE/ATTACH/MAP/UNMAP`, ceilings read, read-write, read-execute | built, ABI 4.0, tested on host, in loom, and in two guest checks | `abi/src/lib.rs:640-646`; `core/src/tests/regions.rs` (821 lines); `core/src/loom_tests.rs:3428`; `docs/pager.md` header |
| Fail answer with a cause; `PAGER_TIMEOUT`, `PAGER_GONE`; `RECOVER` after a failed fault | built | `abi/src/lib.rs:1268-1275`; `docs/pager.md` 5-6 |
| `user::pager`: create, attach, map, unmap step, `Request::of`, `retry`, `fail` | built, 95 lines, no pager loop | `user/src/pager.rs` |
| File service: `MAP`, `MAP_PAGE`, `MAP_STORE`, `WRITE_BACK`, `MAP_STAT`, `UNMAP`; `VERSION` and private maps over the 64 KiB session buffer | built, tested | `files/src/proto.rs:307-310`, `files/src/service/demand.rs`, `docs/filesystem-service.md` "Demand mapping" |
| A client pager that serves one page of one version map | built as a test only (`demand_version`, `serve_read`) | `user/src/bin/files.rs:2549-2600`; boot line "faulted in an older version" in `scripts/test-matrix.py:14807` |
| `BIND`, `REGION_PROTECT`, `REGION_AGE`, shared cache, `MSYNC`, `ADVISE`, `LOCK` | **not built** | no such call in `abi/src/lib.rs`; `docs/pager.md` 12 |
| POSIX `mmap` | **not built.** Only text in `docs/design-posix.md:281`; no `mmap` in `posix/c` | grep |

The cache the service has is small and per session: 512 KiB of chunk data and
dirty bits together, 4 version chunks or 3 private ones, no sharing
(`files/src/service/demand.rs:11`; `docs/filesystem-service.md` "The private
cache limit"). `FULL` is the answer when private chunks fill it. That limit is
intended and stays (a clean private chunk cannot be re-read and promise the
same bytes).

**Is `BIND` needed?** No, for either pager.

- Client pager: the pager thread waits on one endpoint for faults only. It
  makes ordinary `CALL`s to the service. No second waiter.
- Service pager (later): 12.4.4 says one thread needs `BIND` or a second
  thread. A third way is likely enough: attach each region with a `SEND`
  capability to the service's own request endpoint and a badge, so faults and
  requests arrive at the same `RECEIVE`; the kernel marks a fault `FAULT |
  CALLED` and `Request::of` accepts only that (`user/src/pager.rs:77`,
  `abi/src/lib.rs:1275`). *Not verified in the service loop; est. 1 day to
  check.* One thread also means a fault waits behind a device read (section 3).

**Kernel and ABI changes. Stage 1 as recommended needs none.** Each one the
owner may still want to decide:

| Change | Why someone would want it | Without it | Rec. |
|---|---|---|---|
| `REGION_CREATE` accepts `NO_SLOT` for the caller's own domain (a domain has no capability to itself; `core/src/scheduler.rs:4350` needs a domain capability with `CONTROL`) | A program could make its own regions | The parent makes them before the program starts and hands over the region capability; the start block says where. `filetest` does this today | **No change.** Needs a parent that knows. Fine for the shell and the root task |
| `BIND` (QB, 250 + 350 lines *doc*) | One-thread service pager | Client pager; or the shared endpoint above | No, not for stage 1 |
| `REGION_PROTECT` (M2) | Cheap copy-on-write: map the shared cache page read-only, copy on first write | Copy the chunk into a private page on **first touch**, read or write, and map it writable at once. This is what the service already promises (a private chunk is the mapper's own from first touch) | No |
| `REGION_AGE` (M3) | Pick victims by accessed bit | First in, first out; or a second chance by re-faulting | No, only if step 0 shows thrashing |
| ABI 6.0 (`origin/program-limits`): `WRITE` retired, `PRINT` is 68, a budget-limits call follows | none | none: region calls 61-64 are untouched. Any new number is 70 or higher after it merges | Check the thread share, see section 9 |

Text in `origin/program-limits` says "64 regions a domain"
(`docs/design-program-limits.md:19`) where `docs/pager.md` 2 says as many as
the budget pays and `abi::region::MAX_ATTACHED` is 128 attached. One of them is out of date; fix in that branch.

## 3. Who is the pager (question 2)

| | Client library (recommended) | File service |
|---|---|---|
| A service for all must not be stopped by one | A flood stops only the flooder's pager thread. Its calls are ordinary requests, bounded as `READ` is | One thread serves every fault and every request, and a fault can wait for a device read. A flood of faults is a flood of requests with no per-client share |
| Who pays for pages | The program: a source pool of its own budget (default 256 pages, *est.*). Clean pages are re-fetchable, so it unmaps to make room | The service's 8192-page budget (`docs/filesystem-service.md` 9). Heap is 12 MiB reserved (`user/src/bin/files.rs:131`), 29.5 MiB peak in the checkpoint measurement (`origin/checkpoint-memory`, `docs/design-checkpoint-memory.md`). No room for a cache without raising the budget |
| Restart of the service | Pages already mapped stay and are correct (fixed version, verified on the way in). The next fault finds the session gone: the library fails it with a cause, or reopens by identity and commit | The budget's `DESTROY` unmaps its pages from every client (`docs/design-restart.md` 6.1). Every mapped program faults. Risk 9 of 12.4.12 |
| Deadline of a fault | Region deadline set by the program. The pager's call to the service has its own, shorter, deadline | Same, but a slow device delays every client up to each one's deadline |
| 128 attached regions a domain, 1,024 in all | Two regions a program (read-execute, read-write): attach count is small. Maps are ranges the library hands out inside them (12.4.5), so many `mmap`s cost none | Two regions a session, 16 for 8 sessions. Also fine |
| Sharing | None. N programs, N copies | One copy of a library or file for all |
| Capability slots | A region capability and a source object, in the program | The service holds two region capabilities and a private source for each session: about 24 more slots in a table of 63 that already holds about 22 (*est.*; `docs/filesystem-service.md` 9) |
| Cost of a fault (*est., unmeasured*) | Fault to pager thread, `CALL` to the service, copy, `REGION_MAP`, `REPLY`: about 6 kernel entries and 2 copies | 3 kernel entries, 1 copy, shared hit with none |

**Recommendation.** Client library for stage 1. The same regions and the
same protocol serve a service pager later (step 7), so this closes no door.

The pager thread must never touch its own region (a fault there waits on
itself; `docs/pager.md` 4 says only that a pager's own domain is not
redirected for *another's* region). It works in its own frames and uses
`user::guarded` copies. Test it.

## 4. When things go wrong (question 3)

The rule is the existing one: nothing unverified is ever mapped; every
failure is an error, never other bytes. The service verifies a chunk's hash
before it answers `MAP_PAGE`, and checks a cached version chunk again
(`docs/filesystem-service.md` "Demand mapping"). The library copies out of
the session buffer with `guarded::copy_in`, once, into its own frame.

| Event | What the library does | What the program sees |
|---|---|---|
| Damaged block, no good copy | The service answers `CORRUPT` or `IO`. Library replies `fail(CORRUPT)` and maps nothing | An error from `map.read` and its guarded accessors; a plain pointer access ends the program through the shell's fault handler, with the cause |
| Stick pulled out | The call to the service times out or answers an error. Library fails with `IO`; the region deadline is the backstop (`PAGER_TIMEOUT`) | Same. No hang past the deadline |
| Service gone, or restarted | `GONE` on the call. Fail with `PAGER_GONE`-class cause. Already mapped pages still read | Pages already read keep reading. New faults error |
| No memory: the source pool is full | Unmap the oldest clean version page and reuse it. Private pages cannot be evicted: fail `NO_MEMORY` | `NO_MEMORY` at a private write or first touch, past the size the program asked for |
| No memory: the program's page tables | `REGION_MAP` answers `NO_MEMORY`; fail with it | Same |
| Handle revoked, volume locked, file purged | Service answers `REVOKED`, `LOCKED`, `NO_HISTORY`; library fails the fault and unmaps the map | Error; later accesses fail at once |
| Past the end of a file | Wholly past: fail `RANGE`. Tail of the last page: zeros (as built) | `RANGE`, or zeros |

The commit of a fixed version can be dropped by a full pool (`docs/filesystem-
service.md` "The private cache limit", 12p and 12q). A later fault on a dropped
version fails `NO_HISTORY`; it never returns other bytes. A map of a program
file should hold the file `NEVER_PURGE` or the program takes the risk (section 6).

## 5. How it is used (question 4)

**Native library.** One new module, `user::mapped`: `VersionMap::open(session,
file, commit)` and `PrivateMap::open(...)`, `slice` and `read` under a guard,
`write_back`, `unmap`. It owns the region (made by the parent), the pager
thread, the source pool and the table of maps. Built on the existing
`demand_mapping` and `serve_read`, generalized from "page zero" to any range.

**POSIX `mmap`.** Not built at all, so this is new work, not a change.

| Call | Stage 1 |
|---|---|
| `mmap` of a file, `MAP_PRIVATE`, `PROT_READ` | yes: a `VERSION` map of the file's head at that moment (the library pins the commit) |
| `MAP_PRIVATE`, `PROT_WRITE` | yes: a `PRIVATE` map; changes never reach the file; `msync` and the file stay as they are. A program that wants them back calls a Nacre function, not POSIX (`WRITE_BACK`) |
| `MAP_SHARED` of a file, either protection | `ENODEV` for `PROT_WRITE`; `PROT_READ` as a private read-only map is wrong because later writes would not show; refuse it too. `EINVAL` text names FM2 |
| `PROT_EXEC` | still refused |
| `munmap` of a part | now possible for file maps (a range inside a region). Still `ENOTSUP` for the anonymous heap objects |
| `mprotect` | still `ENOTSUP` |
| Anonymous `mmap` | unchanged |

Needs the POSIX start (`posix/c/process.c`, the starter) to hand every
program a region and a thread share. *Est.* 300 lines.

**Programs and libraries from files.** Today the shell reads the whole file
(up to `PROGRAM_MOST`, 4 MiB, `user/src/bin/shell/storage.rs:685`), hashes
it, and the loader copies segments into the child's memory (`loader/src/lib.rs`).
Two things are true:

- The child cannot be its own pager before it runs. Its first instructions
  come from a region it cannot yet serve. Its parent (or a tiny resident
  first page plus a pager thread) must serve them for its life. That ties
  the shell to every running program, and a flood from one program stops
  the shell's other pagers.
- A position-independent image has relocations that the parent writes into
  *its own copy* (`Image::slid` in `loader/src/lib.rs`); those pages are not
  file bytes. Only text and read-only data without relocations map straight
  from a file. *I have not checked which of today's programs have any.*

What keeps executable pages verified and unchanged, if it is built: (1) a
streaming hash of the whole fixed version before the start, without holding
it, as the shell hashes it now; (2) the map is of that same commit, which
cannot change; (3) every chunk read is checked against the store's hashes,
so a fault returns the bytes of that commit or an error; (4) the region's
ceiling is read-execute, so the kernel refuses a writable entry whatever the
pager does. This gains memory, not start time (the whole file is read once
to hash it). **Recommend leaving this out of stage 1**, and doing it after
the library has run in step 4 and a real program (Lua, `curl`) is measured.
Shared libraries (`origin/lib-needed`, `origin/lib-list`) are named by
SHA-256 and read whole the same way; they gain the same later step, and need
no relocations (`docs/design-posix.md` 608).

## 6. Real time and security (question 5)

- **Faults are frequent.** A fault takes the world lock three times, *doc*
  (`docs/filesystem.md` 12.4.5; not re-measured). One program scanning a file
  at one fault per 16 pages is at most thousands of holds a second, each
  within the table in `docs/realtime.md` 7. The shootdown on eviction hits
  only the cores running that domain (`core/src/shootdown.rs`, *doc*).
- **Rule for a reservation thread: it does not fault.** It uses `EAGER` maps
  (the eager `map_version` exists) or reads into memory first. A deadline
  thread in a domain with a pager region is not otherwise excluded. Document
  this in `docs/realtime.md` and test that an eager map never faults.
- **One program delaying another.** With a client pager the only shared thing
  is the file service, which already serves `READ` the same way. The new load
  is more requests, so the test is: a flood of faults from one session must
  not worsen another session's request latency more than the same flood of
  `READ` does (section 8). Cap the fill at one chunk or 64 KiB a call. A
  wrong cap here is the real risk.
- **Learning about another program.** No page is shared, so there is no
  cache hit or miss to time between programs. A program can time its own
  faults and learn how busy the service is, which a timed `READ` shows
  already. A service pager (later) makes the shared cache a timing channel
  (`docs/speculation.md`, 12.4 "timing") and needs a share per client.
- **Source pages are the program's own memory,** so a service cannot change
  them after the copy. A gain over the session-buffer design.

## 7. Steps (question 6)

Each is a PR. Sizes are *est.*, lines of Rust, tests included. Hardware
timing waits for the owner's go; QEMU gives counts and ratios, not
microseconds.

| # | Step | Kernel | Tests and boots | Size |
|---|---|---|---|---|
| 0 | **Measurement boot.** A `mapbench` program, one thread faulting through a 1 MiB file at 4, 16 pages a fault, against `READ` of the same bytes, with the existing `filetest` pager. Count kernel entries and calls too | none | one boot, x86 and Arm | 150 |
| 1 | **Service: fill many pages in one call** (`MAP_PAGES`, up to the 64 KiB buffer), the cause statuses spelled for every row of section 4; a private map whose pages the client keeps no longer makes the service hold a chunk (owner decision 1 of its "private cache limit"), so the 512 KiB `FULL` stops applying to it | none | host tests in `files/tests`; no boot | 250 |
| 2 | **`user::mapped` core**: pager loop, range table, source pool, eviction by unmap, causes; table and eviction as a pure module with host tests (clock, pool exhaustion, overlap) | none | host tests; one boot (`filetest` grows: a 1 MiB scan, an evict and refault, equality with `READ`) | 600 |
| 3 | **Failure matrix on a boot**: damaged block (a damaged pool on the stick, as the existing fault rounds do), service killed under a map (the restart boot), pool full, no memory, a pager that never answers (deadline) | none | x86 plus Arm for the restart one; the long boots are not run on a PR | 350 |
| 4 | **Parent makes the regions** at program start; start-block entry; the shell passes them; a thread share check against `origin/program-limits` | none | `x86-full` boots a program that maps a file | 250 |
| 5 | **POSIX `mmap`, `munmap` of a file part**, refusals of `MAP_SHARED`, `PROT_EXEC`, `mprotect` | none | host tests of `posix-logic`; one boot with a small C program | 300 |
| 6 | *Not stage 1:* program and library start without loading whole (section 5) | none | | open |
| 7 | *Only if step 0 shows the cost, or a program needs sharing:* service pager, shared cache, per-session share | none, via the shared endpoint | | 1,200-1,800 (*doc*) |

**Measure before and after.** (a) Time and kernel entries to read 1 MiB by
`READ` and by faults at 4 and 16 pages a fault. (b) Memory held by one
program with a 1 MiB map and by `READ` into a buffer. (c) Latency of a second
session's `READ` while the first floods faults, against while it floods
`READ`. (d) Programs: time to start Lua by reading whole and, later, by map.

**A step is not worth merging if:** a 1 MiB scan by faults at 16 pages costs
more than 3 times the same by `READ` (step 0 stops the stage); the flood in
(c) worsens the other session more than 2 times what `READ` does; a source
pool of 256 pages makes a program that reads a file twice thrash (more than 1
fault in 4 touches on a second pass of a file smaller than the pool); the
POSIX layer grows by more than the lines above for a call no program needs.
These cut-offs are my proposals; the owner sets them.

## 8. Left out

Shared writable maps, `MSYNC`, `ADVISE`, `LOCK`, `HOLD` (FM2, FM3); a cache
shared between programs; accessed bits; swap; programs and libraries started
from a map (step 6); growing a file through a map; huge pages.

## 9. What the old design gets wrong or has not met

- 12.4.13 says FM1 needs `BIND`. It does not (section 2).
- 12.4.4 and 12.4.5 assume the client's library makes the regions at open. A
  domain has no capability to itself, so only the parent can (section 2).
- 12.4.5 says the private source is "from the budget the client moved at
  open". In the code the service holds the private chunk in its own heap
  (512 KiB a session). Moving it to the client is the real gain of step 2
  and is listed in `docs/filesystem-service.md` as owner decision 1.
- 12.4.2 and 12.4.11 put the shared cache in the service's budget. That
  budget is 32 MiB, with a heap that peaks at 29.5 MiB under a checkpoint
  (`origin/checkpoint-memory` bounds it by writing changed nodes early, which
  is not yet merged). A service cache needs a larger `FILES_PAGES`
  (`user/src/bin/root.rs:1403`) first.
- The pager note has an open limit: faults stuck on each other's domains,
  where the order can decide who is ended (15 of 17,975 model worlds,
  `docs/faults.md`). A client pager puts pager and faulter in one domain,
  which is exactly this case. It needs the pager thread not to fault, and one
  test that shows it.

## 10. Owner's decisions

| # | Decision | Recommendation |
|---|---|---|
| D1 | Pager for stage 1: client library, or service | Client library |
| D2 | Allow no kernel or ABI change in stage 1 | Yes; `NO_SLOT` for own domain only if a real program cannot have a parent make its regions |
| D3 | Run step 0 first and stop the stage on a bad ratio | Yes; ratio 3 and 2 as above |
| D4 | POSIX: `MAP_PRIVATE` only; refuse `MAP_SHARED` of files | Yes |
| D5 | Programs and libraries from files on demand | Not in stage 1; after step 4 and a measured program |
| D6 | Default pool 256 pages and region deadline 10 s (*doc* default) | Yes, both open to the step 0 numbers |
| D7 | Ask for hardware timing on the test laptop after step 2 | Yes, one run |

## 11. Step 0 measured (2026-12-31)

Program `mapbench` (`user/src/bin/files.rs`, role `ROLE_MAPBENCH`; branch
`mapped-files-measure`, runs 52956822528 and 52961646226). A file of 1 MiB; a
worker thread reads it through a read-only region of 256 pages; the pager is
the program's main thread. Times are the middle of five repeats after a first
pass, KVM on a GitHub runner, **4 cores**. The ratio is to `READ` in requests
as large as the pager's run. The sum of every byte read was checked.

| Case | ms for 1 MiB | Ratio to READ |
|---|---|---|
| READ in 4 / 16 / 64 KiB requests | 47.2 / 12.8 / 4.2 (184 us a 4 KiB call) | 1 |
| Fault with nothing read: 1 page / 16 pages a fault | 39.7 / 2.6 (155 us / 160 us a fault) | 0.84 of a 4 KiB call |
| **Library pager, one READ for the run, 1 / 4 / 16 pages a fault** | 89.3 / 23.5 / 7.0 | **1.89 / 1.84 / 1.65** |
| One `MAP_PAGE` a page (as built), 1 / 4 / 16 pages | 90.0 / 57.8 / 39.1 | 1.91 / **4.5 / 9.3** |
| Whole file again, all mapped | 0.031 | no call |
| Jumping about, 64 single pages: READ / library pager, 1 page a fault | 19.6 / 32.5 | **1.66** |
| Jumping, `MAP_PAGE`, 1 page | 37.0 | 1.89 |

Against the limit (stop if faults cost more than 3 times `READ`): a library
pager that fills a run with one `READ` passes, for reading a file whole and for
jumping about. `MAP_PAGE`, one call a page, fails at 4 pages a fault and more,
so **step 1 (one request for a run) is needed**. A request for several pages is
not measured; expect about the `READ`-fill rows (a guess).

Limits of these numbers. (1) A call costs 184 us here: cross-core wake-up
latency on shared vCPUs, not instructions. The ratios are the evidence, not
the microseconds. (2) QEMU emulation gave the same order of ratios with
millisecond-sized, noisy times: it only shows the bench runs. (3) The jumping
case with 16 pages a fault (0.42) is a readahead artefact: 64 jumps in 256
pages touch every 16-page group. (4) No eviction, one program, one session.
(5) **One core is not measured**: every call to the file service took about
10 ms there (a timer tick), so the 1-core boot says nothing about cost; the
cause is being looked for.

## 12. One core: why a call cost 10 ms, and the one-core figures (2026-12-31)

### 12.1 The cause

On one core the first bench saw 10.0 ms for every call to the file service. The
cause is neither the kernel's wake-up, nor KVM, nor the service's disk work. The
root task busy-waited on `domain_info` while the bench ran. A call that is not on
the IPC fast path wakes the client by the general path and queues it behind
root, which runs for its whole 10 ms slice (`TIME_SLICE_US`).

The path, from the code:
- `handoff` (`core/src/scheduler.rs` about 2414) takes the direct switch for a CALL
  only with no deadline, and for a REPLY_RECEIVE only if its receive has none.
- The file service replies with `reply` and then calls `receive` with a deadline
  from `group::step`, which is never NEVER (`Service::next_deadline` is at least
  now + 10 ms). Its replies are therefore always the general path.
- A CALL with a deadline is the general path too, on the way in.

### 12.2 The proof (callbench, 68 calls each, one core)

| Call | KVM, root spins | KVM, root waits | TCG x86, spins / waits |
|---|---|---|---|
| echo thread, no deadlines (fast path both ways) | 0.16 ms (1 outlier of 9.9 ms) | 18 us | 1.0 ms / 0.5 ms |
| echo, caller has a deadline | **10.0 ms** | 23 us | 10.6 ms / 0.7 ms |
| echo, receiver has a deadline | **10.2 ms** | not run | 10.8 ms / not run |
| file service INFO | **10.0 ms** | 82 us | 10.5 ms / not run |
| READ 4 KiB after a write, not durable | **10.0 ms** | 85 us | not run |
| READ 4 KiB after a durable write | **10.0 ms** | 86 us | not run |

Runs 52966938820 (TCG x86 and Arm, KVM 4 cores), 52972465456 (KVM 1 and 4
cores). Arm TCG shows the same split (10.4 ms against 0.3 to 0.7 ms). On 4 cores
no call waits a slice (70 to 250 us); spinning or waiting makes no real
difference there. The file tests of master did not show it because their calls
have no deadline, or the service had nothing parked: filetest on `x86-usb-q35-1`
used 444 ms CPU with 119 direct switches.

### 12.3 The one-core figures of the mapped files bench

Run 52977194662, KVM, one core, root waiting. A call to READ 4 KiB is 118 us here
(4 cores: 184 us). Totals for the 1 MiB file, median of 6 repeats, against the
plan's limit of 3 times READ of the same bytes in the same size of request:

| Case | Time | READ of the same bytes | Ratio |
|---|---|---|---|
| bare fault, nothing read, 1 page | 17.0 ms (66 us each) | | |
| fault filled by one READ, 1 page, whole file | 45.5 ms | 30.1 ms (4 KiB) | 1.5 |
| same, 4 pages a fault | 14.1 ms | 9.65 ms (16 KiB) | 1.5 |
| same, 16 pages a fault | 5.9 ms | 4.55 ms (64 KiB) | 1.3 |
| fault filled by one READ, 1 page, 64 jumps | 32.9 ms | 27.5 ms | 1.2 |
| fault filled by MAP_PAGE, 1 page, whole file | 45.7 ms | 30.1 ms | 1.5 |
| same, 4 pages a fault (4 calls) | 32.4 ms | 9.65 ms | 3.4 |
| same, 16 pages a fault (16 calls) | 30.3 ms | 4.55 ms | 6.7 |
| fault filled by MAP_PAGE, 1 page, 64 jumps | 34.0 ms | 27.5 ms | 1.2 |
| the whole file again, all mapped | 0.12 ms | 4.5 to 30 ms | 0.004 to 0.03 |

What it is worth: one run, one machine type (GitHub's KVM; a 2-vCPU VM), one
core, with root waiting. The pager in the client's library, with one READ for each
run, stays inside the limit of 3 for both the whole file and jumping about, and
on one core it is better than on 4 (1.3 to 1.5 against 1.65 to 1.9). A kernel
call for one page (MAP_PAGE) per fault stays inside it only for 1 page a fault.
With several pages it is a loop of calls and breaks the limit; it would need one
call for a run, which is not measured.
