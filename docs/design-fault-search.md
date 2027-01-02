# Design: who can answer a fault, without reading every table (step K3)

Status: proposed 2027-01-02, no code. Step K3 of `docs/plan-more-programs.md`;
its conditions are in section 6 there. The limits go up (K5, K7) only if this
holds.

## 1. What is wrong today

A fault that nobody can answer ends its domain (`docs/faults.md`, "Chains
end"). To find out, `Search` (`core/src/scheduler/faults.rs`) reads every slot
of every capability table and every thread. It is run again for every fault
that is lost, all in one hold of the world lock:

| | 16 domains, 64 threads |
|---|---|
| One search | 1 024 places |
| Every thread's own handler goes at once (counted) | 129 025 places |
| Worst found by reading the code, no bound proved | 261 searches, 267 264 places |

The cost is in two places, and neither is the search proper:

1. **Reading who receives where**, from all tables, each time.
2. **Starting again** after each lost fault.

## 2. The idea

Keep what the search reads, as masks with a bit for each domain. Then the whole
search is a few hundred to a few thousand operations on words, and can be done
in one hold, from the beginning, each time it matters. No search is cut into
steps, so none can be out of date or be made to start over.

The plan calls cutting the search into steps its hardest question. This design
does not answer that question; it makes it unnecessary.

## 3. What is kept

| | What | Changes where |
|---|---|---|
| `receive[e]` | The domains with a usable capability to receive at endpoint `e` | `note_received`, and where one is marked as being deleted, narrowed, moved or made dead |
| `receive_count[e][d]` | How many `d` has, a byte (a table has 64 places), so that a loss reads no table | The same |
| `holder[r]` | The domain with the usable capability to reply object `r`, if any. One is enough: a reply capability cannot be derived, only moved | Where one is made, moved, marked or removed |
| `live[d]`, `stuck[d]` | The threads of `d` that are not ending, and those of them with a fault | Where a thread starts, ends, is marked as dying, takes a fault or is resumed |
| `able` | The domains that can answer now: not ending, and with no thread yet or `live > stuck` | With the two counts |

The counts that a shared section changes (`CREATE`, a pager's fault and its
answer) are atomics. A search runs in an exclusive hold, when no shared section
is open, so what it reads belongs together.

Memory, static: with 1 024 endpoints and 64 domains 64 KiB for the counts and
8 KiB for the masks, 1 KiB for the replies. With 16 domains 16 KiB and as
above.

## 4. One search

`good` starts as `able`. For each domain that is not in it, `rescue[d]` is the
union of the masks of what its faulted threads wait at: `receive` of the
endpoint, `holder` of the reply object, or both open handlers of one that is to
be delivered again. That is a square of bits, a row for each domain that needs
help. Turned round once, it has a row for each domain that gives it. Then each
domain that is in `good`, or joins it, is taken once, and all it rescues join by
one AND and one OR. A fault is lost if the mask of what it waits at has nothing
in common with `good`.

This is the rule of `Search::hopeful` with domains in place of threads. They
agree because a thread that waits counts for others only through its domain.

- *Usual case.* No fault is queued: nothing is done. A fault is being
  delivered: `receive[e] & able != 0` says yes, at once, whatever the sizes.
- *Worst case.* Each thread is looked at once for `rescue`, the turn takes
  log2(D) rounds of D/2 swaps, and each domain is taken once.

| Steps of one search, at most | 16 / 64 | 64 / 64 | 64 / 255 |
|---|---|---|---|
| T + D/2 x log2(D) + D | 112 | 320 | 511 |
| Places of tables read | 0 | 0 | 0 |

The turn is a function of its own that knows nothing of faults. A random test
compares it with turning bit by bit, and the search is compared with the old one
as before. It needs D to be a power of two, which is checked at compile time.

**The number still grows with the count**, if slowly. The plan's 64 a step is a
goal and not a condition (question 1).

## 5. One hold of `settle`

In this order, which is today's:

1. Faults whose pager has failed are failed. Threads that an answer or a lost
   reply object ends are ended.
2. One search.
3. Lost faults that only have to move are taken back, and then lost region
   faults fail, lowest thread first. Each only *adds* to `good`: the fault
   waited where nobody good receives, and now counts at other places, or its
   thread runs again. So the search goes on from where it is and does not start
   again. Here it goes by passes over the domains that are not in `good`, by
   `rescue` as it stands: a fault that now counts elsewhere changes its row after
   the turn, and to keep the turned square right could take a step for each bit,
   D x D in all. The passes take at most D(D + 1)/2 tests in the whole hold, as
   each but the last adds a domain.
4. The faults taken back are delivered, where somebody in `good` receives.
5. If a fault is left that nobody can answer, **one** domain is ended.
6. That takes something away, so one more search. Those still answerable are
   delivered; the rest stays, marked, for the next hold.

So a hold makes at most two searches and the passes of step 3, and ends at most
one domain. Today it can end all of them.

The last word that a fault is lost is given in step 5, from a search in the
same hold. Nothing that an earlier hold found is relied on.

## 6. Who does the next hold

The faulted thread cannot. A domain that was ended already gets a thread from
the kernel that frees it in steps (`undertake`). It carries on:

- While faults are left to settle (`Global::unsettled`), a step of freeing an
  ended domain does one hold of section 5 first, and the domain is not done.
  This holds for whoever takes the step: that thread, a `DESTROY` of the
  budget, or an adopted orphan.
- Every other call that runs `settle` also does one hold, as it does today.

There is always somebody: faults are left only after a domain was ended in that
same hold, and that domain is not freed before they are settled.

**It ends.** Each hold ends a domain or settles the rest: at most D holds. A
program that keeps changing things cannot make it longer, as no hold continues
a search of an earlier one. At most it saves a fault that was not yet declared
lost, by giving somebody the right to receive, and then the fault is answered.

**Between two holds** a domain that will be ended still stands. Its faulted
threads do not run, as none has been resumed. Its other threads do. A call to it
waits as it would have a moment before. `THREAD_STOP`, `DESTROY` and the
domain's own end already clear what is pending for a thread.

**What a program sees:** when two or more domains are lost at the same moment (a
ring of handlers), the second is ended a little after the first and not in the
same call. The plan lists this for the changelog. With one domain nothing
changes.

**Real time.** That thread runs at the best-effort priority today. A caller of
high priority that waits at the second domain would get its `GONE` only when
best-effort work gets the core. So it settles at the priority of the most urgent
thread whose fault is left, and goes back to best effort once none is
(question 2). Before the code of the third pull request this section is to show:

- that it never runs above what that thread has itself;
- that a program cannot hold a core with it by making lost faults again and
  again;
- that each hold lets others in between.

## 7. Holds, before and after

| Hold, at most | Now, 16 / 64 | After, 16 / 64 | After, 64 / 255 |
|---|---|---|---|
| A call while a fault waits at a handler that does not receive | 1 025 places | 1 search, 112 steps | 511 |
| Every thread's own handler goes at once | 129 025 places | 2 searches and the passes, 360 steps | 3 102 |
| Worst state found by reading | 267 264 places | the same 360 | 3 102 |
| Domains ended in one hold by lost faults | 16 | 1 | 1 |

These are worked out, not counted. Each gets a row in `tests/holds.rs` at both
sizes before the merge. Before K5 raises a number, the worst hold is counted at
64 / 255 and its time measured in the emulator.

**Not solved here:** the deliveries themselves. If an endpoint with a fault of
every thread in its queue goes, up to T of them are taken back and delivered in
one hold, as today. Each is constant work. K6 and K7 cut what is done for each
waiter into steps, and take this with them.

The costs elsewhere: a count and a mask for each capability to receive that is
made or lost, and a count for each fault. A message without a capability
touches none of it.

## 8. Tests

- The old search stays in the tests as the reference (`tests/fault_search.rs`)
  and is compared with the new one at every search, as it is now.
- `check()` recomputes every mask and count of section 3 from the tables and
  the threads, after every call of every host test and in the fuzzer. This is a
  condition of the first two pull requests.
- The model (`tests/fault_model.rs`) compares who is left once everything is
  settled. It knows neither search nor steps.
- New host tests: two rings lost at once, settled over holds, with a change
  between two (somebody gets the right to receive; the next to be ended is
  stopped; the budget of the first is destroyed; no thread slot is free).
- Loom: the last receiver goes while a fault is queued; a `CREATE` in a shared
  section against a search; a pager's fault in one against a domain's end.
- Counts at 16 and at 64 domains; the fuzzer; the boots of faults and pagers.
- `bench-compare` for a message, as `note_received` is on the path of one that
  moves a capability.

## 9. In which order

1. The masks and counts, kept and checked, used by nobody.
2. The search reads them; the order of `settle` and its results stay as they
   are. The places go to 0 here.
3. One domain a hold, and who carries on.

Each is a pull request that is safe to stop after. The second alone takes the
worst hold of the kernel away.

## 10. Questions

Both were answered in review on 2027-01-02, by the session that coordinates the
plan.

1. **Is a search in one hold accepted, though it grows with the count?** Yes, at
   today's sizes. The numbers at 64 / 255 go to the owner with K5, counted and
   timed. The other way is a search in steps against a count of changes: each
   hold would be short, but a program that keeps changing things would have to
   be held off, and that is the harder kernel to be sure of.
2. **At which priority does the thread of section 6 settle?** At that of the most
   urgent thread whose fault is left, under the three conditions there.
