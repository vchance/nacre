# Metrics

Status: decided by the owner, 2026-12-13. Not built. Metrics are part of the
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
