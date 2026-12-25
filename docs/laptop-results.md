# Laptop results, 2026-12-20

The first valid figures from real x86-64 hardware: an i9-11950H (8 cores, 16
threads, one thread of each core used, the clock fixed at 2.5 GHz by the
firmware, HWP off), booted from the stick of `docs/laptop-measurements.md`.
Both reports are in `docs/measurements/`.

- **After:** `BENCH-646108a.TXT`, the kernel with fault locking (F1 to F5), the
  system call vector fix and the SYSRET fix.
- **Before:** `BENCH-5721fb8f.TXT`, the kernel from before the fault locking
  (5721fb8), with the same two fixes and the same probe, so that the only
  difference is the locking work.

Figures are operations a second, the median of 5 rounds. `Scaling` is the
per-core rate against one core's (1.00 is perfect). One run of each image.

| Case | Cores | Before | After | Change | Scaling after (x1) | p50 after |
|---|---|---|---|---|---|---|
| null-own | 1 | 779k | 1.04M | +34% | 1.00 | 0 ns |
| null-own | 4 | 3.95M | 3.41M | -14% | 0.81 | 0 ns |
| null-own | 8 | 7.90M | 6.92M | -13% | 0.82 | 0 ns |
| pagein | 1 | 84k | 92k | +9% | 1.00 | 7475 ns |
| pagein | 2 | 106k | 123k | +16% | 0.67 | 11189 ns |
| pagein | 4 | 112k | 145k | +30% | 0.39 | 13451 ns |
| pagein | 6 | 106k | 179k | +69% | 0.32 | 14704 ns |
| unmap-1 | 1 | 138k | 153k | +11% | 1.00 | 2792 ns |
| unmap-1 | 2 | 121k | 133k | +9% | 0.43 | 3747 ns |
| unmap-1 | 4 | 113k | 123k | +9% | 0.20 | 4264 ns |
| unmap-1 | 8 | 101k | 109k | +8% | 0.08 | 5284 ns |
| unmap-512 | 1 | 91k | 95k | +5% | 1.00 | 3320 ns |
| unmap-512 | 4 | 79k | 83k | +5% | 0.21 | 4852 ns |
| unmap-512 | 8 | 73k | 76k | +4% | 0.10 | 5824 ns |
| delete-16 | 1 | 25k | 26k | +3% | 1.00 | 6345 ns |
| delete-16 | 4 | 24k | 25k | +3% | 0.23 | 8024 ns |
| delete-16 | 8 | 23k | 24k | +3% | 0.11 | 8996 ns |

## What it shows

- **Page-ins on several cores gained the most**: +30% at 4 cores and +69% at 6
  (106k to 179k a second). The shared fault path is what F1 to F5 were for.
- **Unmapping and deleting did not change** beyond a few per cent. These
  cases are not scaling tests: `unmap-N` and `delete-16` run one worker on core
  0 while the other cores spin in threads of the target domain, so the
  `Scaling` column (one core's rate divided by the core count) says nothing
  about them. An earlier version of this note read it as "does not scale" and
  called stage 5 justified on that ground; that reading was wrong. What the
  rows do show is that each unmap waits for the other cores to acknowledge its
  shootdown: the median rises by 0.96, 1.47 and 2.49 µs at 2, 4 and 8 cores,
  and the wait measured in the same report grows by the same amount (about 260
  ns for each core interrupted). The cost is the send and the wait, which stage
  5 has since reduced (`design-shootdown-send.md` section 7: 2578 to 1073 ns at 8
  cores).
- **Null system calls are unexplained.** On one core they went from 779k to
  1.04M a second (+34%), on 4 and 8 cores down 13 to 14% (7.9M to 6.9M).
  A null call takes no lock the fault work changed, and the pure spin case, which
  never enters the kernel, was the same in both runs within 5% (5.45M and 5.28M
  on 8 cores), so the machine was not in a different state. It may be a change
  in what a call touches that is shared between cores; this has not been looked
  for. One run each cannot say whether it is noise. Repeating the runs and
  comparing the commits between the two kernels is the next step.
  **2026-12-25:** the drop is not in the kernel of `BENCH-ce5b2a5.TXT`: 993k on
  one core and 8.05M on 8 (1.01 of eight times one core), the same with either
  way of sending a shootdown. Why `646108a` showed it is still not known.

## Earlier figures

The reports of 2026-12-19 (`5721fb8`, `9b6ba75`, `ec019e9`) are not results:
every system call also raised device line 80 (the SYSCALL marker vector was
128, in the device range; it is 256 now), which made the calls about 15 times
slower and flattened everything else. Earlier statements that finer locking made
no difference, and about the cost of a TLB flush, were drawn from them and are
withdrawn.
