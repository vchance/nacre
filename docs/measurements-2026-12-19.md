# Measurements for the fault-locking and shootdown designs (2026-12-19)

## Method

`scripts/bench-kernel.py --runs 5 before.img after.img`: a release kernel with
the `bench` feature, under Apple's hypervisor on an M4 with 4 performance and 6
efficiency cores, one guest core per performance core (never more), the two
kernels booted alternately, host load about 4 (1-minute average). `before` has
the instrumentation only; `after` adds per-domain padding of the shootdown words
and one shootdown per domain per hold. Figures are medians of 5.

## Results

| Case | Cores | Before | After |
|---|---|---|---|
| Null call, own domain (calls/s) | 1 | 3.14 M | 3.15 M |
| | 2 | 5.66 M | 6.21 M |
| | 4 | 8.42 M | 10.45 M |
| Null call, shared domain | 4 | 8.27 M | 10.17 M |
| Same, entry tracking off | 4 | 10.52 M | 11.00 M |
| User code only, control | 4 | 5.45 M | 6.11 M |
| Page-in (ops/s) | 1 | 399 k | 402 k |
| | 2 | 464 k | 458 k |
| | 4 | 309 k | 355 k |
| Delete 16 mappings under siblings (ops/s) | 2 | 22 k | 68 k |
| | 4 | 9.2 k | 49 k |

The ranges of the 4-core null-call rows overlap. The control moved by 12%
between kernels although neither change touches user code, so differences of
that size at 4 cores are not significant.

## Verdicts

- **Fault locking: build past F2.** With one pager a core on 2 cores, page-ins
  scale at 0.57 of linear and fault, region and reply holds are 99% of exclusive
  hold time. Both thresholds (below 0.9, at least 10%) are met. On 4 cores the
  total rate is below that of 1 core.
- **Batching: kept.** Deleting 16 mappings went from about 16 shootdowns to 1.
- **Entry tracking (E1): not decided.** The gap between padded and tracking-off
  on 4 cores is 4% (own domain) and 8% (shared), inside the noise; the
  threshold is 5%. Needs hardware without a hypervisor.
- **Broadcast TLB invalidation: promising, not decided.** A shootdown waited 2
  to 6 µs on 2 and 4 cores; `tlbi` with `dsb ish` took 0.15 to 0.35 µs. The
  design asks for 2x at 8 cores, which this Mac cannot run, and for the Arm
  manual rule to be confirmed. Interrupts cost more under a hypervisor.
- **Range invalidation: not judged.** Its threshold is an x86 measurement (M4),
  not built.

Not measured: anything on x86, a paging load with eviction (M5), more than 4
cores, or bare metal.

## Fault locking, after F1 to F5 (2026-12-19)

Same method, 4 cores; before is `f31c69e`, after is `9b6ba75`. Medians of 5.

| Case | Cores | Before | After |
|---|---|---|---|
| Page-in (ops/s) | 1 | 396 k | 424 k |
| | 2 | 439 k | 518 k |
| | 4 | 397 k | 861 k |
| Page-in p99, fault to resume (µs) | 4 | 21.4 | 4.8 |
| Exclusive hold time in the 4-core page-in run (ms) | 4 | 162 | 4 |

Fault and region holds no longer take the world lock exclusively in these
cases. Page-ins still scale well short of linear (0.61 of it on 2 cores, 0.51
on 4), and what limits them now has not been measured. Unmap rates did not
move, so the exclusive lock was not their limit. Null calls show no clear
change: the 4-core own-domain median fell from 12.3 M to 11.1 M, inside a
range of 10.0 M to 12.5 M after.
