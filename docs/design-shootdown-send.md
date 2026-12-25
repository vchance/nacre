# Design: one interrupt-controller write a group of cores (review R6, stage 5)

Status: built and merged (PR #26); met its threshold on the laptop on
2026-12-25 (section 7). Written 2026-12-20, before code. Follows `docs/design-shootdown.md`
(the threshold table of its section 5) and the laptop results of PR #7
(`docs/laptop-results.md` on `docs-laptop-results`, report
`BENCH-646108a.TXT`).

## 1. Where an unmap's time goes

**The cases are not scaling cases.** `unmap-N` and `delete-16`
(`user/src/bin/scale/bench.rs`, `unmapper` and `deleter`) have **one** worker,
on core 0; the other `cores - 1` cores run spinning threads of the domain being
unmapped from, which is what makes each unmap a shootdown to them. The `ops/s`
column is that one core's rate, and the `x1` column divides it by
`cores` × the one-core rate, so "0.08 at 8 cores" says nothing about scaling.
What the case measures is how much an unmap costs when the domain runs on
other cores.

**That cost is the shootdown wait, all of it.** Laptop, i9-11950H, 8 cores:

| case | cores | p50 ns | shootdown wait ns each | p50 − p50 at 1 core |
|---|---|---|---|---|
| unmap-1 | 1 | 2792 | 39 | — |
| unmap-1 | 2 | 3747 | 932 | 955 |
| unmap-1 | 4 | 4264 | 1471 | 1472 |
| unmap-1 | 8 | 5284 | 2482 | 2492 |
| delete-16 | 8 | 8996 | 2557 | 2651 |

One shootdown is sent per operation in every case (`shoots` equals the
operations counted: unmap-512 at 8 cores, 15246 shoots for 76204/s × 0.2 s),
so they are already gathered: nothing is left to coalesce in these cases.

The wait grows by about 260 ns (650 cycles) for each core interrupted: a
serial cost, not the parallel delivery of the interrupts. A shootdown sends one
interrupt a target (`Shootdown::shootdown` calls `interrupt` per core), each
with its own barrier (`mfence` on x86-64, `dsb ish` on AArch64) and register
write; in xAPIC mode (the report now says which) each send also polls the
delivery status before the next.

Split of the wait into sending and the rest (this branch's first commit times
the send loop; "send" is from the start of the shootdown to the last interrupt
sent):

| machine | cores | wait ns each | of it sending | after the last send |
|---|---|---|---|---|
| Mac M4, hvf, GICv3 (`bench-kernel.py`) | 2 | 1976 | 1323 (67%) | 653 |
| Mac M4, hvf | 4 | 4405 | 3713 (84%) | 692 |
| GitHub runner, AMD EPYC 9V74, KVM, xAPIC | 2 | 30880 | 26370 (85%) | 4510 |
| GitHub runner, KVM, xAPIC | 4 | 110348 | 103881 (94%) | 6467 |

Under both hypervisors sending is most of the wait and grows by one send a
target, while what follows the last send is about constant. Hypervisors make a
send expensive (a trap for each SGI register write or ICR write), so these
figures show the shape, not the laptop's sizes. **What the laptop must
measure:** the new `send ns` column for unmap-1 and delete-16 at 2, 4 and 8
cores, and the probe line `x2APIC mode`, before and after this change.

The exclusive hold is not where an unmap waits: since F1 to F5 a region unmap
holds the world lock shared and the target's memory lock. `excl us` in the
report is about 49 ms in every case (null calls included), which is not the
unmaps' own; `wait%` divides by it and is not meaningful for the unmap rows. At
8 cores the waits are 54 ms of the 86 ms shared hold (63%). `delete-16` holds
the world lock exclusively across its shootdown (about 31% of its own hold).

## 2. The design's own thresholds (`design-shootdown.md` section 5)

- **M3** ("waits < 5% of hold time: nothing for problem 1 beyond gathering"):
  **met for building**: 63% of the unmap's hold, 31% of the delete's.
- **M4** (range invalidation): `invlpg` of 1 page plus refill (392 cycles at
  W = 16) beats a CR3 reload with refill (670), so range invalidation would be
  cheaper **for the interrupted cores**. It does not shorten the unmap, whose
  wait ends when the targets have left the program, before they flush. No case
  measures the targets' loss; not built here.
- **M5** (shootdowns a second per domain in a pager workload): not measured.
- **M6** (AArch64 broadcast TLBI against IPIs): on hvf at 4 cores, 0.3 µs
  against 4.4 µs, and the TLBI does not trap: met **on a hypervisor only**. The
  owner's condition, the completion rule confirmed in the Arm ARM, is **not
  met**: the manual's text could not be fetched from here (Arm's documentation
  pages serve no text to a fetch), so the rule below is **from memory of Arm ARM
  DDI 0487 (the "TLB maintenance requirements" and "Maintenance of TLB" text of
  the VMSA chapter, section numbering differs between revisions) and is
  unverified; quote it from the manual before relying on it**. As remembered:
  - A TLB maintenance instruction is guaranteed complete only by a `DSB`
    executed after it by the PE that issued it; with an Inner Shareable `TLBI`
    (`...is`), `DSB ISH` completes it on every PE of the Inner Shareable
    domain, after which no PE uses the old translation for a new access.
  - The translation table writes must be observable before the `TLBI`
    (`DSB ISHST`, or `DSB ISH`, between the stores and the `TLBI`), and an
    `ISB` is needed on the issuing PE before it relies on the result.
  - A `DSB` is also what waits: a `TLBI` alone says nothing about when other PEs
    stop using the entry.
  What this does not settle, and the manual must: whether the *other* PEs'
  in-flight accesses that started before the `TLBI` are finished when the
  issuer's `DSB ISH` completes (the rule gives "complete with respect to all
  accesses by PEs in the domain", which is the property a shootdown needs, but
  that wording is exactly what is unverified). Not built.

## 3. Candidates, against the numbers

| Candidate | What the numbers say | Decision |
|---|---|---|
| Batch and coalesce shootdowns across the calls of one region operation | one shootdown an operation already, in every case | nothing to do |
| Do not interrupt cores that cannot hold the translation | `running_set` already holds only cores running the domain; in the cases every target runs it | nothing to do |
| Release the hold before waiting for acknowledgement | the caller still waits before it returns (frames and tables are freed after), so unmap latency is unchanged; only others contending for the lock would gain, which no case measures; needs an "unmap in flight" state (`design-shootdown.md` 3.4) | not built |
| Per-domain ASID/PCID generations to skip flushes | changes what entry and the targets' flush cost, not the wait | not built |
| AArch64 broadcast TLBI | M6 met on hvf only; Arm ARM rule recalled, not verified against the text | not built |
| **One interrupt-controller write for each group of targets** | sending is linear in targets and is most of the wait where it is measured | **built** |

## 4. The change

`Shootdown::shootdown` gains a second callback, `sent`, called once after every
target has been passed to `interrupt` and before the first wait. The kernel's
`interrupt` only gathers; `sent` (or a change of group) writes.

- **x86-64, x2APIC:** logical destination, cluster model. The logical ID of a
  core is fixed by its x2APIC ID (cluster `id >> 4`, bit `1 << (id & 15)`;
  Intel SDM vol. 3, "Deriving Logical x2APIC ID from the Local
  x2APIC ID", section number not checked; the kernel reads the LDR rather than
  computing it, so a different derivation cannot mis-address); each core reads its own LDR at start and keeps it. Targets of
  one cluster go in one ICR write with destination mode logical.
- **x86-64, xAPIC:** flat logical model, for cores 0 to 7: each sets DFR to
  flat and LDR to `1 << core` at start, so up to 8 targets take one ICR write.
  A core numbered 8 or more keeps LDR 0, which no logical destination matches,
  and is sent to by physical ID as now.
- **AArch64, GICv3:** `ICC_SGI1R_EL1` takes a target list of up to 16 cores
  sharing Aff3.Aff2.Aff1; targets with the same three go in one write.
  **GICv2:** `GICD_SGIR`'s target list is a CPU-interface mask; all in one.
- One barrier (`mfence` / `dsb ish`) before the first write of a shootdown,
  not one each; the writes follow it in program order. A plain kick
  (`interrupt_core`) keeps its own.

### Correctness: what stale translation could another core use, and when

The shootdown's guarantee does not rest on the interrupt at all. It rests on
memory: the flush bits are set and `count` raised (SeqCst) before the running
set is read, and the wait ends for core `c` only when `c` has left the program
(`in_user` false; it flushes before entering again, because its flush bit is
set) or has entered after the raise, in which case it read the flush bit and
flushed before its first program instruction (`shootdown.rs` module comment,
and the three loom models). The interrupt only makes a core leave sooner.

So a change to how interrupts are sent can do two things wrong:

1. **Interrupt a core too few.** Not a stale-translation bug: the shooter keeps
   waiting for that core, and a core spinning in a program with no timer armed
   would never leave, so the shooter would hang (liveness). Prevented by the
   grouping sending every target it is given before the first wait (`sent` is
   called before the wait loop; a host test checks every target is in exactly
   one write; the loom model with deferred interrupts checks the wait still
   ends and no stale use is possible when all the interrupts land only at
   `sent`), and by each core's logical destination being its alone (x2APIC:
   derived from the unique x2APIC ID; xAPIC: a distinct bit for each of cores
   0 to 7, set by that core, and LDR 0 elsewhere).
2. **Interrupt a core too many.** Harmless: a kick makes a core look at its
   queue (`Cpu::interrupted`), which the existing kicks already do spuriously.

The barrier: the interrupt must not reach a target before the flush bits and
`count` are visible, or the target may leave and re-enter without seeing them,
and the shooter then waits for its next trap (again liveness only, as the wait
is on memory). Between the raise of `count` (a locked RMW on x86-64, a
sequentially consistent RMW on AArch64) and the first write there is still a
full barrier, as before; later writes of the same shootdown come after it in
program order. This is no weaker than today for the first target, and the same
for the rest.

What a target may use stale, and when, is unchanged: from the clearing of the
entry until it takes the interrupt it may run program code through the old
translation, as today, and the shooter does not return (and nothing is freed)
until it has left. The window is shorter by the sends saved.

## 5. Success threshold

- **Laptop (the one that counts), unmap-1 at 8 cores:** `send ns` at least
  halved, and shootdown wait (`ns each`) down by at least 30% (2482 to 1737 ns
  or less), p50 down accordingly; no case at 1 core worse by more than 3%. If
  `send ns` is already a small part of the wait on the laptop, the change has
  no case there, and this is recorded as not met.
- **Hypervisors (shape only):** send time at 4 cores no more than 1.5 times
  that at 2 cores (one write instead of three), under hvf and under KVM.

## 6. Tests

- Host: the grouping of targets into writes (pure function) for x2APIC
  clusters, flat xAPIC with cores past 8, and GICv3 affinities: every target in
  exactly one write, no other core in any.
- Loom: shootdown with interrupts delivered only at `sent`; plus the existing
  three models unchanged.
- Guest: the region and remap-code tests of `scripts/test-matrix.py`, which
  shoot down across cores and hang if a target is missed.

## 7. Results (2026-12-20)

Built as section 4 says; host tests, the loom models (113, the new
`loom_a_gathered_shootdown_reaches_every_core_running_a_process` among them)
and the QEMU matrix pass (66 of 67 machines up to 10 cores; the one failure,
`x86-usb-q35-1`, one core, a same-core fast-path count, passes alone and fails
the same way on master on a loaded host: no shootdown has a target on one core).

The first build hung under KVM: the xAPIC flat destination was shifted into the
top byte twice, so no core took the kick and the shooter waited for the targets'
next trap. That is the failure section 4 names as the one to guard against (a
target not interrupted: liveness, not a stale translation), and it was caught
by the measuring stick hanging, not by a host test, because the register
encoding is the kernel's, not `Gather`'s. Fixed in its own commit.

**KVM** (GitHub runners, xAPIC mode as OVMF leaves it, `diag/shootdown`, one
boot a job; before is this branch's first commit, after its fix). Same host
model, AMD EPYC 9V74, ns each shootdown:

| case | cores | before: wait / send / p50 | after: wait / send / p50 |
|---|---|---|---|
| unmap-1 | 2 | 31713 / 27033 / 32399 | 32162 / 27527 / 32913 |
| unmap-1 | 4 | 114554 / 107572 / 114236 | 48624 / 42256 / 49494 |
| delete-16 | 4 | 115904 / 108432 / 117524 | 49171 / 42531 / 53944 |

With one target nothing changes; with three, the send falls from 3.9 to 1.5
times one target's, and the unmap's p50 by 57%. Under KVM a logical send is
still one exit a target delivered inside the host, so it is not one third. The
after runner was slower in general (null calls 24% slower on one core), so the
1-core rows are not comparable across these jobs. Hypervisor threshold
(section 5: at most 1.5× the 2-core send): 1.54×, just missed under KVM.

**hvf (Mac M4, GICv3):** one alternated set of 3 boots each was taken, but
with other work loading the host (load average 9 to 14), so it is not a
result: unmap-1 at 4 cores, p50 10.0 µs before and 7.4 µs after, send time
down from 73 to 28 ms a run, with one-core rates themselves half of a quiet
host's. To be repeated on a quiet host: `scripts/bench-kernel.py --build` of
`d3aa268` and of the head, then `--runs 5` of both.

**Laptop (2026-12-25): the threshold is met.** i9-11950H, 8 cores, xAPIC mode,
one boot. The image is a diagnostic build of 4bd5f3c (this change) that can also
send as `d3aa268` did, one interrupt a core. It switches between the two over 20
rounds in the order old, new, new, old, so that both had the same machine state.
Medians of 10 rounds each, in ns; report `docs/measurements/BENCH-ce5b2a5.TXT`:

| case | cores | old: wait / send / p50 | new: wait / send / p50 |
|---|---|---|---|
| unmap-1 | 1 | 59 / 0 / 2888 | 87 / 49 / 2917 |
| unmap-1 | 2 | 1037 / 434 / 3850 | 1013 / 409 / 3829 |
| unmap-1 | 4 | 1613 / 993 / 4430 | 1029 / 416 / 3844 |
| unmap-1 | 8 | 2578 / 1971 / 5377 | 1073 / 443 / 3884 |
| delete-16 | 1 | 61 / 0 / 6529 | 88 / 48 / 6547 |
| delete-16 | 8 | 2584 / 1993 / 9142 | 1076 / 438 / 7840 |

- **At 8 cores** (unmap-1): send down 78% (at least half was asked), wait down
  58% (30%), p50 down 28%. Sending was three quarters of the wait.
- **At 1 core** the worst case is 1.0% slower (3% allowed): about 29 ns, for
  gathering no target. With the old way "send" is 0 there, since no interrupt
  is sent.
- **The wait is now nearly flat**: 1013 ns at 2 cores, 1073 at 8.
- Least and most of the p50 of unmap-1 are within 0.2% of the median.

Not covered: more than 8 cores in xAPIC mode, where the cores past the eighth
are still sent one each, and x2APIC mode on real hardware.
