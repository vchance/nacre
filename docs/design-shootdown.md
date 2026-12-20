# Design: cheaper TLB shootdown and program entry

Status: design, 2026-12-19, against the working tree on `virtio-local`. Nothing
here is built or measured. Follows `docs/review-2026-12-19.md` phase 3
("Shootdown cost"). Hardware statements not checked against a manual are marked
**(unverified)**.

## 1. What is there

`core/src/shootdown.rs`, called from `kernel/src/process.rs`:

- **Every entry to a program** (`Running::run`, before `arch::run`) calls
  `Shootdown::enter`: an SC store of the core's `in_user`; `fetch_or` of the
  core's bit into the domain's running set; a load of the global `count`; a
  store of `entered`; `fetch_and` of the core's bit out of the domain's flush
  set. Off loom, `seq_cst_fence` is empty and the ordering comes from the SC
  accesses. On x86-64 that is three locked instructions, two of them on shared
  lines, on every system-call return.
- **Every unmap** (`H::unmapped`: `Global::shootdown` in `mapping.rs`, once a
  mapping, up to `UNMAP_BATCH` = 16 a hold; `regions.rs` through
  `Binding::unmap_within`, once a step of up to 512 pages; x86 `set_ports`)
  fills the flush set, bumps `count`, IPIs every core in the running set and
  spins until each has left the program or entered after the bump. This runs
  inside the exclusive world lock.
- **The flush is always the whole tag**: a core that finds its flush bit
  reloads with flush (`activate(.., true)`: CR3 without `NO_FLUSH` on x86-64,
  `tlbi aside1` local on AArch64). That includes the unmapping core itself and
  every core that ran the domain earlier and runs it again later. No per-page
  invalidation of user mappings exists.

Two costs not named in the review, found reading the code:

1. **Independent domains share lines.** `sets` is one contiguous array; with
   up to 64 cores a set is one word, so the running words of domains 0 to 7
   share a 64-byte line, and likewise the flush words. Every entry RMWs two of
   them. Threads of *different* domains on different cores therefore bounce
   lines on every system call. This works against the 0.9-of-linear target for
   independent domains (ARCHITECTURE.md section 15) more directly than the
   same-domain case does.
2. **`count` is global.** A shootdown in any domain writes the line every core
   reads on every entry.

A note on x86-64, not a defect: `in_user` is documented as cleared "after the
core has switched back to the kernel's tables", but on x86-64 the core stays on
the program's CR3 in the kernel (the kernel half is in every root). Correctness
rests instead on the kernel never dereferencing program addresses (SMAP, and no
user-copy path exists) and on the flush before the next entry. The comment
should say so when this code is next touched.

## 2. Assumptions about locks

The fault-locking design (`docs/design-fault-locking.md`, separate) is not
redesigned here. This note assumes only:

- **A1.** Shootdowns of one domain are serialised: today by the exclusive world
  lock; later by whatever lock guards that domain's address space, held from
  clearing the entries until the shootdown returns (as `docs/locking.md` 3.6
  says).
- **A2.** The shootdown takes no lock, and a target core needs none to leave
  its program or to flush. A core in the kernel takes no interrupts, and the
  initiator waits only for cores that are in a program, so holding any lock
  across the wait cannot deadlock (3.6's argument). Every option below except
  E2 keeps this.
- **A3.** Frames and table pages unmapped are freed, and the addresses reused,
  only after the shootdown returns (today's rule; `Binding` retains sources).

## 3. Options

### 3.1 Program entry (problem 2)

**E0, pad only.** Give each domain's running and flush words their own line,
and `count` its own. Removes cost 1 above; same-domain threads still bounce.
Trivial; no ordering change.

**E1, per-core word and per-domain generations (recommended, if section 5
says so).**

- Per core, on its own line: `word: AtomicU64` = in-program bit, tag, and the
  generation it last caught up with (48 bits).
- Per domain, on its own line: `gen: AtomicU64`, bumped by each shootdown;
  `range: AtomicU64` (3.2); and `ever: CoreSet`, the cores that have run the
  domain since `reset`, written **once** per core per domain lifetime (a
  per-core local bitmap says whether this core has inserted itself already).
  Only the owning core ever sets its bit, and only `reset` clears the set.
- Per core, local, not shared: `seen[tag]`.

```
enter(c, p):
    if !noted[p] { ever[p].insert(c); noted[p] = true }   // once
    word[c].store(IN | p | seen[p], SeqCst)
    seq_cst_fence()                                       // loom only
    g = gen[p].load(SeqCst)
    if g == seen[p] { return None }                       // common path
    k = flush kind from range[p], seen[p], g (3.2)
    seen[p] = g
    word[c].store(IN | p | g, Release)
    return Some(k)      // caller flushes before any program instruction
leave(c):  word[c].store(OUT | ..., Release)
shootdown(p, me):
    range[p].store(..., Relaxed)          // serialised by A1
    m = gen[p].fetch_add(1, SeqCst) + 1
    seq_cst_fence()                       // loom only
    for c in ever[p] - me: if word[c] is IN, tag p, gen < m: interrupt(c)
    for c in ever[p] - me: while word[c] is IN, tag p, gen < m: spin
```

The common entry path is one SC store to the core's own line and one SC load
of a line that is written only when that domain unmaps. On x86-64 that is one
locked instruction (`xchg`) on an unshared line; on AArch64 `stlr` then `ldar`,
which are ordered without a `dmb` because both are RCsc **(unverified; check
the Arm ARM's ordering of release followed by acquire)**. Direct switches
between domains (IPC) cost the same: no shared write, since `ever` is not
cleared by `stopped`. The scan reads `ever[p]`, then one line per member; a
core that ran `p` long ago and now runs `q` is skipped by its tag without an
interrupt.

`set_ports` bumps `gen` with range `ALL | PORTS`, and `enter`'s caller reloads
ports on `PORTS`, as `stale` does now. `reset` (a new domain at a tag) bumps
`gen` with `ALL`, replacing the all-ones flush set.

**E2, no ordering on same-domain re-entry (not recommended now).** Keep the
core's word naming `p` while it is in the kernel, and have the initiator wait
for every core whose word names `p`, in a program or not. Entry then needs only
a load of `gen[p]`, no store. But a core in the kernel must acknowledge at safe
points (lock spins, idle, each step) or the initiator can spin on a core that
spins on the initiator's lock: it breaks A2, and it adds up to one kernel hold
of another core to every unmap's latency. Only worth it if E1's single store is
shown to matter against the 150 ns null-call target.

### 3.2 Range invalidation (problem 1)

`range[p]` is one word, so it is read whole: low 20 bits of the generation it
belongs to, a page count (0 means "all"), a flag for "tables were freed" or
"ports changed", and the first page number (36 bits). The initiator writes it
before bumping `gen` (A1 serialises writers). A core in `enter` uses it only if
`g == seen[p] + 1` and the word's generation bits match `g`; any other case
(behind by two or more, overwritten by the next shootdown, `ALL`, tables freed)
is a full flush. The checks only ever turn a range flush into a full one.

Which cores do what, with threshold `T` pages:

| Core | x86-64 | AArch64 with IPIs |
|---|---|---|
| Unmapping core, if it has `p` loaded | `invlpg` each page now, before the shootdown | `tlbi vale1` each page, `dsb nsh` |
| Interrupted core (has `p` loaded) | `invlpg` each page in `enter`, no CR3 flush | same |
| Lazy core (`p` not loaded) | full flush on next `activate`, as now | same |
| More than `T` pages, or tables freed | full flush of the tag | same |

`invlpg` acts on the current PCID only **(unverified as stated; Intel SDM vol.
3 4.10.4.1)**, so it is used only where `p` is loaded; using INVPCID type 0 for
lazy cores is possible but they have likely lost the entries anyway. Freeing a
leaf table (the review's D2 change) needs paging-structure caches invalidated:
`invlpg` does that for the address on x86-64 **(unverified)**; on AArch64
`vale1` does not touch non-leaf walk caches, so freed tables force a full flush
or `vae1` **(unverified)**.

Threshold: Linux uses 33 pages on x86-64 (`tlb_single_page_flush_ceiling`)
**(unverified, from memory)**. Start at 32; set it from measurement M4.

The same change gathers flushes: one shootdown per domain per hold, after all
its unmapping, before any frame is freed (`docs/locking.md` 3.6, not built:
`mapping.rs` still shoots once a mapping). A hold that unmaps two disjoint
ranges records `ALL`.

### 3.3 AArch64: broadcast invalidation instead of IPIs

On AArch64, after clearing entries: `dsb ishst`; per page `tlbi vale1is,
asid|va` (or `vae1is` if tables were freed; `aside1is` above `T`); `dsb ish`.
Completion of the `dsb ish` means every PE in the inner-shareable domain has
completed the invalidation, and walks and accesses that used the old entry
**(unverified; must be confirmed in the Arm ARM's TLB maintenance completion
rules before this is built)**. Then no IPI, no wait, and nothing in `enter` for
TLB reasons on AArch64: `enter` collapses to the `reset` case. The world lock
hold keeps only the TLBI cost.

Conditions and risks:

- Requires tags to mean the same domain on every core. Today they do (`domain
  + 1`). `docs/limits.md` section 6 plans recycled tags; they must stay
  **global** (generation-based, as Linux on arm64 does, **unverified, from
  memory**), not per core. This is a constraint on that later stage.
- Broadcast TLBI cost grows with cores and with other traffic, and some cores
  have errata needing repeated TLBIs (Linux carries workarounds for some
  Cortex and Falkor parts **(unverified, from memory)**). No real Arm hardware
  is available here; QEMU HVF on the M4 is the only Arm data point.
- Range TLBI (FEAT_TLBIRANGE, Armv8.4) is not on the Pi 4's Cortex-A72
  **(unverified)**; per-page loops only.
- I-cache maintenance for code (review D1) is already broadcast and separate.

x86-64 has no general broadcast invalidation; AMD's INVLPGB/TLBSYNC exists on
recent parts **(unverified)** and is out of scope.

### 3.4 Not recommended: finishing the shootdown outside the lock

Clearing entries, sending IPIs, dropping the lock and waiting afterwards would
take the IPI round trip out of the hold, but a `MAP` or fault at the same
addresses could then install a new frame while another core still writes the
old one through a stale entry, so writes are lost. Closing that needs an
"unmap in flight" state that `MAP` and faults check (Linux has
`tlb_flush_pending` for a similar race, **unverified, from memory**). Once
A1's lock is per domain, the wait stalls only that domain. Reconsider only if
M3 shows shootdown waits dominate per-domain holds.

## 4. Memory-ordering argument for E1

Write `W(c)` for the core's SC store of `IN | p | s`, `L(c)` its SC load of
`gen[p]`, `B(S)` shootdown `S`'s SC `fetch_add` to `m`, `R(S, c)` its SC loads
of `ever[p]` and `word[c]`. All are in one total order (C++20 [atomics.order]:
SC operations; off loom no fence is needed, under loom the fences make loom
check it, exactly as for today's `count`/`entered` pair).

- If `ever[p]` read by `S` lacks `c`, then `c`'s one-time insert is after
  `R(S, c)` in the total order, so `L(c)` is after `B(S)` and reads `>= m`.
- If `R(S, c)` precedes `W(c)`, then `B(S)` precedes `L(c)`: `c` reads `>= m`
  and flushes before its first program instruction.
- Otherwise `S` reads `W(c)` or later. It waits while the word says `IN`, tag
  `p`, gen `< m`. That ends only when `c` stores `OUT` (it has left, and
  flushes at its next entry because `seen[p] < m <= gen[p]`), stores another
  tag, or stores gen `>= m`, which it does only after reading `gen >= m` and
  before running any program instruction, having been told to flush.
- `B(S)` is a release and `L(c)` an acquire, so a core that reads `>= m` sees
  the cleared entries and the `range` word for `m` (or a later one, which the
  generation bits reject). Hardware walks are not C++ accesses: on AArch64 the
  initiator needs `dsb ishst` between clearing entries and the bump, and on
  x86-64 stores are visible to walks in order **(unverified beyond the SDM's
  general statements)**. Today's `interrupt_core` already issues `mfence` /
  `dsb ish` before the IPI.
- Between a core reading `gen >= m` and flushing, it is in the kernel with
  stale entries for `p` that nothing dereferences (section 1 note); this is
  today's position too.

E1 reuses today's argument; what changes is who stores where. The risk to
check is the claim that loom's fence model covers the store-then-load pattern
for a plain load of `gen` (today's `count` load is checked the same way), plus
`range` being read after `gen` with a stale writer.

## 5. Measure first

On release kernels. x86-64 on the test laptop (real hardware, PCIDs); AArch64 on
`arm-hvf-8-scale` (noisy, and not real Arm hardware, so Arm results are
provisional). Alternate builds, medians of 5, as `docs/locking.md` section 10
does.

Instrumentation (no behaviour change; stage S0):

- Per core: shootdowns sent; log2 histograms of cores interrupted, pages per
  shootdown, wait time (the "shootdown wait" `docs/metrics.md` lists);
  world-lock hold time spent waiting in shootdowns, by call.
- Build switches, bench only: `pad-shootdown` (E0), and `enter-off` (enter
  returns `false` and touches nothing; unsafe with unmaps, used only in cases
  that never unmap) to bound what any entry change can save.

| Id | Case | Answers | Not worth doing if |
|---|---|---|---|
| M1 | Null system call loop, 1/2/4/8 cores: (a) each core its own domain, (b) one domain | the entry cost and the bouncing | `enter-off` saves < 5% of the round trip (and < 10 ns on the laptop), and (a) and (b) at 8 cores are each ≥ 0.95 of 1 core: build nothing for entry |
| M1′ | M1(a) with `pad-shootdown` | cost 1 alone | no gain in (a): skip E0 |
| M2 | M1(b) with E0 against `enter-off` | what E1 can add beyond E0 | gap < 5%: stop at E0 |
| M3 | `REGION_MAP`/`REGION_UNMAP` churn of 1, 16, 512 pages in one domain while 1 to 7 sibling threads loop in user mode on other cores | wait time, share of the world-lock hold in waits, unmap latency p50/p99 | waits < 5% of hold time: nothing for problem 1 beyond gathering |
| M4 | Kernel boot microbench: n × `invlpg` (n = 1..64) against a CR3 reload with flush, then a user loop over W pages (W = 16, 256, 1024) timed in the pass after each | the threshold `T`; refill cost of a full flush | refill after a full flush, at realistic W, costs less than n invalidations at the median n from M3's histogram: skip range |
| M5 | Pager/file-cache workload of `docs/pager.md` with eviction | real shootdown rates and sizes | < 1000 shootdowns a second per domain: range and broadcast both deferred |
| M6 | AArch64: n × `tlbi vale1is` + `dsb ish` against the IPI round trip, 2/4/8 cores | broadcast versus IPI | broadcast not ≥ 2× faster at 8 cores, or it traps to the hypervisor: keep IPIs plus range |

## 6. Loom models

Today's three (`loom_a_shootdown_leaves_no_stale_translation`,
`loom_a_core_that_comes_back_flushes`,
`loom_a_shootdown_reaches_every_core_running_a_process`) are kept and ported to
E1. New ones:

1. **Range, two shootdowns.** Two pages; two shootdowns of one domain, each
   clearing one page; a core entering between and after. It never uses a
   translation of a cleared page, and a range flush is used only when it
   covers the page.
2. **Lazy core, behind by two.** The core misses two shootdowns; it must flush
   all, not apply the later range.
3. **Domain switch.** A core runs `p`, `q`, `p` while `p` is shot down; first
   entry inserts into `ever`, later ones do not.
4. **Reset and tag reuse.** A domain ends and a new one takes the tag; a core
   that cached the old one flushes before running the new.
5. **Ports** (x86-64). The port map's reload is ordered as the page's is.
6. **E2 only**: a core spinning on a lock held by the initiator acknowledges;
   no deadlock.

AArch64 broadcast is a hardware property that loom cannot model; its
evidence is the Arm ARM text (3.3) and M6, plus a boot test that unmaps under a
sibling thread looping on the page and checks it faults.

## 7. Stages

| Stage | What | Depends on | Size |
|---|---|---|---|
| S0 | Instrumentation, switches, M1–M6 | — | small |
| S1 | Gather: one shootdown a hold a domain | none; independent of the rest | small |
| S2 | E0 padding | M1′ | trivial |
| S3 | E1 entry, with models 1 (single range only) to 5 | M1, M2; lands before or with the fault-locking stage that moves shootdowns under domain locks, so A1's lock changes once | medium |
| S4 | Range invalidation on both architectures | S3, M4, M5 | small |
| S5 | AArch64 broadcast TLBI; IPIs for TLB on x86-64 only | Arm ARM check, M6; global tags kept in `docs/limits.md` | small |
| S6 | E2 | only if S3's measured entry cost still misses the null-call target | medium |

## 8. Decisions for the owner

1. **Do E1, or stop at E0?** Recommend: build S0 and S1, then decide on M1/M2;
   E1 only if E0 leaves more than 5% on the same-domain null call.
2. **Range threshold `T`.** Recommend 32 pages to start, set from M4 on the
   test laptop, with full flushes for lazy cores and whenever tables are freed.
3. **AArch64 broadcast TLBI in place of IPIs.** Recommend yes, if M6 favours
   it and the Arm ARM completion rule is confirmed. It commits tag recycling
   (`docs/limits.md` section 6) to global, generation-based tags.
4. **Evidence for E1's ordering.** Recommend loom (as today) plus a written
   herd7 litmus test of the entry/shootdown pair for x86-TSO and AArch64,
   because loom checks the C++ model, not the instructions.
5. **E2 (waiting for cores in the kernel).** Recommend no, unless S3 misses the
   target.
6. **Finishing shootdowns outside the lock.** Recommend no; rely on per-domain
   locks (3.4).
