# Metrics

Status: decided by the owner, 2026-12-13. Step 1 built (section 6); the rest not. Metrics are part of the
kernel's design, not an add-on: every kernel object and every core keeps
them from the start, and each new feature names the metrics it adds.

## 1. Decisions

1. **Counters, histograms and events.** Counters for totals, latency
   histograms for distributions, and an event stream for tracing.
2. **Shared pages and an event ring.** Counters and histograms are kept in
   read-only pages the kernel maps into an authorised reader, so a program
   reads them without a system call. Events go into a per-core ring (the
   `ring` library) that the reader drains. The page layout is part of the
   ABI, versioned with it, and reported by `VERSION` as a feature bit.
3. **Access follows the budget tree.** Whoever holds a budget can read the
   metrics of everything paid for from it (domains, threads, objects), and
   can hand on a read-only metrics capability for a subtree. A sandbox sees
   only itself; whoever created it sees it too.
4. **Always on, bounded.** Counters and histograms are always on. Events are
   off by default and switched on per domain by its budget holder. CI checks
   the cost with a fixed budget: under 2% on the IPC round trip.

## 2. What is measured

| Level | Counters | Histograms | Events |
|---|---|---|---|
| Thread | CPU time (ns), system calls by number, IPC sent and received, faults, preemptions, migrations, budget overruns | wake-up to run, time blocked | start, stop, exit, fault |
| Domain | sums of its threads; memory mapped, frames held, objects by kind | — | created, ended (and why) |
| Core | idle time, interrupts, kicks, shootdowns sent and received, run-queue length (sampled) | interrupt to first instruction, shootdown wait | — |
| Kernel | fast and slow path calls, global-lock hold time and waits | global-lock hold, IPC round trip | admission refused |
| Budget | memory and objects charged, refunded | — | exhausted |

CPU time per thread is the basis of real-time budget enforcement
(docs/realtime.md), so it is exact (cycle counter at every switch), not
sampled.

## 3. How it is kept

- **Per core, no locks.** Each counter has one slot per core, written only
  by that core with plain atomic stores (no read-modify-write across cores,
  no shared cache lines). A reader sums the slots. A counter is monotonic, so
  a reader that sees slots at slightly different moments gets a value that
  was true at some moment in between.
- **Histograms** are fixed log-scale buckets (powers of two of
  nanoseconds), per core, the same way.
- **Events** are fixed-size records (time, core, thread, kind, two words)
  written to the core's ring; when the ring is full the oldest are
  overwritten and a lost-events counter is raised, so a slow reader never
  slows the kernel.
- **Memory** for a domain's and its threads' metrics is charged to the
  domain's budget, like any other kernel object, and freed with it.
- **Time** comes from the same clock as deadlines.

## 4. Reading

- `METRICS_MAP (metrics capability, address)`: maps the read-only metrics
  pages the capability covers at `address` in the caller's space.
- `EVENTS_ENABLE (metrics capability, mask)`: switches event kinds on or off
  for the covered domains; needs the capability's control right.
- `EVENTS_MAP (metrics capability, core, address)`: maps a core's event ring
  for draining, filtered to the covered domains.
- A metrics capability is derived from a budget capability; deriving it with
  fewer rights gives a read-only one to hand on.

Today's ad-hoc counters (`PREEMPTIONS`, `CORES`, the fast and slow call
counts and the exit summary) move into this scheme.

## 5. Order

1. Per-thread CPU time and the counter layout, with scheduling contexts
   (docs/realtime.md needs them).
2. Metrics pages, the capability and `METRICS_MAP`, after domain objects and
   budgets as capabilities (they are what access follows).
3. Histograms, then events.
4. The overhead benchmark in CI, with the first of these.

Each design note from now on has a "Metrics" section naming what the
feature adds.

## 6. As built (step 1)

The counter layer, exact per-thread CPU time, and the old ad-hoc counters
moved onto it. No pages, capability, `METRICS_MAP`, histograms or events yet.

**Where.** `core/src/metrics.rs`. `Metrics` (threads, domains, calls) is a
field of `Scheduler`, so each test scheduler counts alone; its per-core slots
are `CoreCounters`, one a core, taken from the kernel pool at boot
(`Metrics::install`). `CoreMetrics` (idle time, interrupts, kicks, shootdowns)
is made there too, in `kernel/src/process.rs`.

**Layout, version 14 (`LAYOUT_VERSION`).** Version 14 adds a system-call
bucket for `CONSOLE_WRITE` (47 buckets). Version 13 adds a system-call
bucket for `DOMAIN_NOTIFY` (46 buckets). Version 12 adds at the end of each
core's `CoreCounters` five counts, `region_fallbacks`: region faults that took
the exclusive path, by reason (`RegionFallback`; `docs/design-fault-locking.md`).
Version 11 adds system-call
buckets for `RECOVER` and the four region calls (45 buckets, a `ThreadSlot` of
448 bytes); a lock kind for a reply that answers a region fault; and to each
core's `CoreSlot` (now 448 bytes) the time its shootdowns took and histograms
of that time, of the cores each interrupted and of the pages each was for.
Version 10 adds to each domain's
header, in what was padding, `faults_recovered`: data faults the domain's
recovery range took (`RECOVER`, `docs/ipc.md` decision 51), which reach no
handler and are none of the four fault counts of version 4. The domain's
exit line prints it when it is not zero (`, N faults recovered`).
Version 9 adds two more counts
to each core's `KernelSlot`, in what was padding: `refused` (budgets and
shares admission refused, `docs/realtime.md` 7b) and `console_on_reserved`
(console writes and kernel log lines on the core while it held an admitted
context: each may have broken a promise). The end-of-run report prints
their sums when either is not zero. Version 8 adds three counts to
each core's `KernelSlot`, in what was padding: `overruns` (threads set aside
out of CPU budget), `misses` (periods that ended with budget left though the
thread was ready throughout) and `replenishments` (threads put back at their
next period), `docs/realtime.md` 7a; and system-call buckets for
`CONTEXT_NOTIFY` and `CONTEXT_INFO`. The end-of-run report prints their sums
when any is not zero. What one context used is not in the pages: it is
`CONTEXT_INFO`'s answer. Version 7 adds to each core's
counters a `LockSlot` for each of the 49 kinds of shared entry to the world
lock and one for budget locks (docs/locking.md 3.9; about 20 KiB more a core).
Version 6 put everything a core
counts in one `CoreCounters`, so there is no fixed number of cores, and added
the global lock. Version 4 added to each domain's
header the faults delivered, resumed, ended and unhandled (`docs/faults.md`
section 8). Plain `#[repr(C)]`, every slot
aligned to 64 bytes, sizes checked at compile time. Shared: per thread slot
and domain slot a header (the generation, and the domain's counts that are not
per core), and the kernel's (`slow_calls` and so on). Per core, a
`CoreCounters`: a `ThreadSlot` (448 bytes: epoch, `cpu_ns`, `runs`,
`ipc_sent`, `ipc_received`, `faults`, `preemptions`, `migrations`, then 45
system-call buckets) a thread slot, a 64-byte `DomainSlot` (epoch, `cpu_ns`,
`runs`, `syscalls`, `ipc_sent`, `ipc_received`, `faults`, `preemptions`) a
domain slot, a 64-byte `KernelSlot` (`fast_calls`, `fast_replies`,
`overruns`, `misses`, `replenishments`, `refused`, `console_on_reserved`),
and a
448-byte `LockSlot` for each of 49 kinds of hold of the global lock: the call
buckets, a fault, a step of teardown or revocation, and the rest. Also a
448-byte `CoreSlot` a core (`idle_ns`, `interrupts`, `kicks`,
`shootdowns_sent`, `shootdowns_received`). About 75 KiB a core. Not charged to
any budget (budget charging comes with the metrics pages and budgets as
capabilities) and not mapped anywhere.

**The global lock** (docs/locking.md section 10): since its stage 2, the world
lock held exclusively. Per core and kind: acquisitions; contended ones (the
ticket was not being served when taken, or a core was in a shared section); the
total wait and hold, and log2 histograms of both (24 buckets of nanoseconds).
The clock is read twice for an acquisition that does not wait, and twice more
for one that does. The kernel prints a line a kind when the last program has
ended. Since its stage 3, shared entries (their wait is for an exclusive
holder, their hold the section's) and budget locks are counted the same way,
in their own slots; other locks are not counted.

**Writing.** One writer per slot: a relaxed load and store, not `fetch_add`.
A core's slots are written only by that core, in the kernel with interrupts
masked, so nothing can come between the load and the store; a read-modify-write
would only add a locked instruction. `slow_calls` has no core and is written
with the global lock held. The `no-metrics` feature compiles every increment
out; it exists only for the benchmark.

**Reuse of a thread or domain slot.** Each per-core slot has an `epoch`, the
generation it counts for. The first write for a newer generation by that core
clears its own slot and sets the epoch; a reader sums only slots whose epoch is
the generation `thread_started` / `domain_started` published, and reads the
epoch before and after the values (a slot being cleared is marked and skipped).
So nobody writes another core's slot, and a new thread starts at zero at once.
Races, all at a slot's reuse: a late charge for the old thread is dropped; a
reader racing the reuse may see the old thread's total or zero, never a
mixture (loom model), and a sum may go down once, at the reuse.

**What is counted, and how.** CPU time: the run loop reads `arch::now_ns` (the
clock deadlines use) once per trap, charging the time since the last trap or
since the thread was taken up, and once more when a call lets the thread go;
time a call takes in the kernel is charged to the caller. `now_ns` is the
cycle counter (`cntvct_el0`, the TSC) scaled to nanoseconds, so there is one
clock for deadlines, budgets and counters and no conversion later; the scaling
costs a multiply and a shift. Idle time is the time in `arch::idle`. System
calls by number in `finish` (numbers above `THREAD_STOP` share the last
bucket); IPC sent is `CALL`, `SEND`, `REPLY` and `REPLY_RECEIVE`, received is
`RECEIVE` and `REPLY_RECEIVE`, counted when made, whether or not they
succeeded. A migration is a thread taken up (`admit`, `finish`) on a core
other than the one it last ran on; a thread's first run on a core other than
the one it was placed on counts. `runs` counts the times a core takes a thread
up; a domain's "ran on cores" is the cores with `runs` nonzero. Kicks are
counted by the sender. `shootdowns_received` counts a flush ordered by the
shootdown state, which includes the first run of a new domain.

The old counters moved: `PREEMPTIONS`, `CORES`, the scheduler's `slow_calls`,
`fast_calls` and `fast_replies` (their accessors stay) and the exit line,
which no longer comes from `Host::exit_detail` (removed). The exit line is
now `preempted N times, used X.XXX ms CPU, ran on cores 0, 2, M direct
switches`; `scripts/test-matrix.py` checks the CPU field.

**Overhead.** `core/benches/ipc_round_trip.rs` (the same-core fast path, two
calls and two switches per round trip, on the fake machine) with and without
the counters, driven by `scripts/bench-metrics.py`: about 206 ns against 204 ns,
+0.5% to +1.3% over three repeats of 15 interleaved runs. The CI job is report
only: the repeats' medians differ by up to 0.5 points, not well under 2%. The
benchmark does not include the kernel's clock reads, which are in the run
loop, not the scheduler.

**Not built, as the note must say.** Thread budget overruns (needs scheduling
contexts); domain memory mapped, frames held and objects by kind (they go up
and down, better read from the domain's accounting under the global lock than
counted per core); run-queue length (sampled); wait and hold times of locks
other than the global one; budget counters; other histograms and every event; budget charging of the tables.

## 7. Entropy and time (ABI 3.1)

`docs/entropy-and-time.md` section 9. Per core: random reads answered, weak
ones among them, reads refused, keys made from the base key. For the kernel:
reseeds, inputs mixed, bits credited, CPU source failures; wall-clock reads and
sets. They are kept beside what they count (`core/src/entropy.rs`,
`core/src/wallclock.rs`), one writer a slot under that slot's own lock, not in
`CoreCounters`: layout version 7 is unchanged. They move into the layout with
the metrics pages. Printed when the last program has ended.

## 8. DMA (ABI 3.3)

`docs/iommu.md` section 12. For the kernel: functions handed out confined,
confined but `WEAKER`, and `TRUSTED`; spaces attached and detached; windows
mapped and unmapped and their pages (`core/src/dma.rs`, `Counts`, changed
only under the global lock). Per PCI function: requests the IOMMU refused,
and whether their recording was stopped (`kernel/src/arch/x86_64/iommu.rs`,
under the IOMMU's own lock); a function's holder reads its count with
`DMA_INFO`, a holder of the device control any function's with `PCI_INFO`.
Not in `KernelCounters`, as section 7: layout version 7 is unchanged.
Printed when the last program has ended, if anything was handed out or
refused.
