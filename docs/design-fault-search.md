# Design: who can answer a fault, without reading every table (step K3)

Status: proposed 2027-01-02, second version, no code. Step K3 of
`docs/plan-more-programs.md`; its conditions are in section 6 there. The limits
go up (K5, K7) only if this holds. Section 11 says what the first version had
wrong.

## 1. What is wrong today

A fault that nobody can answer ends its domain (`docs/faults.md`, "Chains
end"). To find out, `Search` (`core/src/scheduler/faults.rs`) reads every slot
of every capability table and every thread. It is run again for every fault
that is lost and for every one that is delivered, all in one hold of the world
lock:

| | 16 domains, 64 threads |
|---|---|
| One search | 1 024 places |
| Every thread's own handler goes at once (counted) | 129 025 places |
| Worst found by reading the code, no bound proved | 261 searches, 267 264 places |

The cost is in two places, and neither is the search proper:

1. **Reading who receives where**, from all tables, each time.
2. **Starting again** after each fault.

## 2. The idea

Keep who receives where, as masks with a bit for each domain. Then a whole
search is a few hundred operations on words. Each hold makes **one**, from the
beginning. None is cut into steps, so none can be out of date or be made to
start over, and nothing that one hold found is relied on by the next.

The plan calls cutting the search into steps its hardest question. This design
does not answer that question; it makes it unnecessary.

## 3. What is kept

| | What | Changes where |
|---|---|---|
| `receive[e]` | The domains with a usable capability to receive at endpoint `e` | `note_received`, and where one is marked as being deleted, narrowed, moved or made dead |
| `receive_count[e][d]` | How many `d` has, a byte (a table has 64 places), so that a loss reads no table | The same |
| `holder[r]` | The domain with the usable capability to reply object `r`, if any. One is enough: a reply capability cannot be derived, only moved | Where one is made, moved, marked, made dead (a `DESTROY` of the object) or removed |

- One capability can be marked, later narrowed (`close_deleted`) and then
  removed. Only the first of these takes it off the count.
- `clear()` resets all three.
- What a shared section changes (`CREATE`) is atomic. A search runs in an
  exclusive hold, when no shared section is open.

**Nothing is kept about threads.** A search looks at each thread once in any
case, and there finds which domains have a thread that can answer: one that is
`alive`, not `dying` and has no fault. One that was made and never started
counts, as today. So does a domain with no thread that is not ending.

Memory, static: with 1 024 endpoints and 64 domains 64 KiB for the counts and
8 KiB for the masks, 1 KiB for the replies. With 16 domains 16 KiB and as
above.

## 4. One search

One pass over the threads gives:

- `able`: the domains that can answer now, as above;
- `rescue[d]`, for each domain: the union of the masks of what its faulted
  threads that are not ending wait at. That is `receive` of the endpoint,
  `holder` of the reply object, or both open handlers of one that is to be
  delivered again. A thread that a handler has told to end waits at nothing.

`good` starts as `able`. `rescue` is a square of bits, a row for each domain that
needs help. Turned round once, it has a row for each domain that gives it. Then
each domain in `good`, or that joins it, is taken once, and all it rescues join
by one AND and one OR. A fault is lost if the mask of what it waits at has
nothing in common with `good`.

This is the rule of `Search::hopeful` with domains in place of threads. They
agree because a thread that waits counts for others only through its domain.

Cost: **S = T + (D/2) log2 D + D**, and no place of a table.

| | 16 / 64 | 64 / 64 | 64 / 255 |
|---|---|---|---|
| S | 112 | 320 | 511 |

With no fault queued or marked there is no search, as today. The turn is a
function of its own that knows nothing of faults; a random test compares it with
turning bit by bit. It needs D to be a power of two, checked at compile time.

**The number still grows with the count**, if slowly. The plan's 64 a step is a
goal and not a condition (question 1).

## 5. One hold of `settle`

**Only `settle` searches.** A fault that is taken, and no receiver waits for, is
marked to be delivered. A region fault is queued at its pager if that endpoint is
open, and so is each waiter of a region that gets a new pager
(`redeliver_pager_waits`, which makes up to T searches today). Whether anybody
can answer there is found by the `settle` that ends the same hold.

1. Faults whose pager has failed are failed. Then threads and domains that a
   handler has told to end, or that lost their reply object, are ended, lowest
   thread first. **The first that ends a domain ends the hold**: go to 5.
2. One search.
3. Lost faults are moved (5.1).
4. If a fault is left that nobody can answer, its domain is ended: **one**, that
   of the fault just taken if it is among them, else that of the lowest thread.
   Nothing is delivered in this hold. Else every marked fault is delivered (5.2).
5. If a domain was ended and faults are left, somebody else does the next hold
   (section 6).

So a hold either ends one domain or delivers, and makes one search. A call that
itself ends a domain (`DOMAIN_END`, a step of `DESTROY`) may end that one and one
more.

Ending comes before delivering because what a lost domain had received ends with
it. A fault handed to one of its threads and then lost would end the faulting
thread; today that depends on the numbers of the threads.

### 5.1 Moving lost faults

Each move only *adds* to `good`: the fault waited where nobody good receives, and
now counts at other places, or its thread runs again. So the search goes on from
where it is.

- First the queued faults that only have to move. Each keeps its endpoint among
  its open handlers, so its row gets the new masks by an OR and stays exact.
- Then region faults fail, domain by domain, in each the lowest thread first. A
  fault that is answerable by now is left. One that its domain recovers makes the
  domain able.
- After a move only that fault's own domain can newly join. So that one is
  tested; if it joins, and for each that joins after it, the rows of the domains
  not yet in `good` are tested.

A region fault that failed no longer counts at its pager, so its row must lose
that mask, or its domain could join falsely later. While one domain's faults fail,
no other domain joins unless this one does, and then its own row is of no more
use. If it does not join, its row is built again from its threads, once, before
the next domain is taken. So no stale row is ever tested.

Today the lowest thread of all fails first. Which region fault fails first is not
promised (`docs/faults.md`, "Chains end").

Cost: **3T + D(D - 1)/2**: a test for each fault moved, one for each failed, the
rows built again, and the domains that join.

### 5.2 Delivering

Every marked fault can be answered here. *Which* of its two handlers is safe is
another question: one whose receivers can answer only because of this very fault
would close a ring that nobody finds. Today `deliver` avoids it by searching with
the fault counted nowhere. The same result without a search for each fault:

- A fault helps only its own domain `d`. If `d` is `able`, or the fault has one
  open handler that `good` receives from, there is nothing to choose: its own
  handler if `good` receives there, else the domain's.
- Otherwise let `A` be what joins `good` if `d` is left out altogether. Nothing in
  `A` depends on any fault of `d`. Without thread `t`, `d` is still good exactly
  if another faulted thread of `d` waits at a place that `A` receives from. Then
  what is good without `t` is `good`; if not, it is `A`. The own handler is taken
  if that receives there, else the domain's. One of the two does, as the fault
  can be answered.
- `A` stays right while the faults of `d` are dealt with, as it uses none of
  them. So it is one search **for each domain** and not for each thread. It uses
  the turned square, from which a fault that is settled takes its bits away.
- A fault delivered where somebody receives who is good without it leaves `good`
  as it was. So what was found for the others holds, and nothing is lost after.

The choice is thus what it is today: as if the faults were delivered one by one,
each to its own handler if that can answer without it. The order is domain by
domain, that of the fault just taken first, and not by thread. Only that the one
taken comes first is promised.

Cost: **3T + (D/2) log2 D + 2D²**: the rows built and turned again, two tests for
each fault, and for each domain one search and at most D bits taken away. The last
part is for a state where every domain is stuck and its threads have two handlers.

## 6. Who does the next hold

The faulted thread cannot. A domain that was ended gets a thread from the kernel
that frees it in steps (`undertake`). It carries on:

- `Global::unsettled` is set by `settle` **before** it ends a domain, if a thread
  of another domain has a fault. It covers what is marked and what is queued and
  lost but not marked.
- While it is set, `free_domain_step` frees what it can but answers `More` where
  it would be done. So a domain that held little is not gone in the hold that
  ended it, and `free_or_undertake` makes the thread. Its slot is that of the
  faulted thread, free in this hold, or once its core lets go of it.
- Each step of that thread ends with `settle`, as it does now. That is the next
  hold of section 5, and there is no second one in the same hold. The same is true
  of whoever else takes the step: a `DESTROY` of the budget, an adopted orphan.
- Every other call that runs `settle` also does a hold, as today.
- `settle` clears it when a hold ends no domain.
- `free_domain_now` does not look at it: it frees in one go where nothing runs
  (the end of the run) or a domain that never ran.

So there is always somebody, and it can run: `end_if_stuck` finds a thread queued
and does not take the system for stuck.

**It ends.** Each hold ends a domain or settles the rest: at most D holds for the
faults that are there. New ones can be made meanwhile, and the first domain keeps
its slot and its budget until then. That is the second condition below.

**Between two holds** marked faults wait for nothing, and a domain that will be
ended still stands. Its faulted threads do not run. Its other threads do. A call
to it waits as it would have a moment before. They can save it by giving somebody
the right to receive, which is fair, as nothing was declared yet. `THREAD_STOP`,
`DESTROY` and the domain's own end already clear what is pending for a thread.

**What a program sees:**

- When two or more domains are lost at the same moment, the second is ended a
  little after the first and not in the same call. The plan lists this for the
  changelog.
- If a domain is ended for a lost fault while another has a faulted thread, the
  first is gone, and the other's fault delivered again, a step later.
- With no other fault about, nothing changes.

**Real time.** That thread runs at the best-effort priority today. A caller of
high priority that waits at the second domain would get its `GONE` only when
best-effort work gets the core. So it settles at the priority of the most urgent
thread whose fault is left, and goes back to best effort once none is
(question 2). Before the code of the last pull request this section is to show:

- that it never runs above what that thread has itself;
- that a program cannot hold a core with it, nor the slot and budget of the first
  domain, by making lost faults again and again;
- that each hold lets others in between.

## 7. Holds, before and after

Steps of `settle` alone, at most:

| Hold | Steps | 16 / 64 | 64 / 64 | 64 / 255 |
|---|---|---|---|---|
| A call while a fault waits at a handler that does not receive | S | 112 | 320 | 511 |
| One that ends a domain | S + 3T + D(D - 1)/2 | 424 | 2 528 | 3 292 |
| One that delivers, at worst | 7T + D log2 D + D + D(D - 1)/2 + 2D² | 1 160 | 11 104 | 12 441 |

| | Now, 16 / 64 | After |
|---|---|---|
| Places of tables read for a search | 267 264, no bound proved | 0 |
| Full searches in a hold | 261 | 1 |
| Domains that lost faults end in one hold | 16 | 1 |

**The third row is four times what the first version of this design said for
64 / 255 (3 102).** The difference is the 2D² of 5.2, the price of choosing the
handler exactly as today (question 3).

These are worked out, not counted. Each gets a row in `tests/holds.rs` at both
sizes before the merge. Before K5 raises a number, the worst hold is counted at
64 / 255 and its time measured in the emulator.

**Not solved here:** the deliveries themselves, and threads that are ended. If an
endpoint with a fault of every thread in its queue goes, up to T of them are taken
back and delivered in one hold, as today. Each is constant work. K6 and K7 cut
what is done for each waiter into steps, and take this with them.

The cost elsewhere: a count and a mask for each capability to receive that is
made or lost. A message without a capability touches none of it.

## 8. Tests

- The old search stays in the tests as the reference (`tests/fault_search.rs`)
  and is compared with the new one at every search, as it is now. After 5.1 `good`
  is compared with a fresh search too. In 5.2 every choice is compared with the old
  search with that fault counted nowhere.
- `check()` recomputes what section 3 keeps from the tables, after every call of
  every host test and in the fuzzer. This is a condition of the first two pull
  requests.
- `check()` allows marked faults, and faulted threads that wait for nothing, only
  while `unsettled` is set, and then asserts that an ending domain is there with a
  thread to carry on, or is noted as an orphan.
- The model (`tests/fault_model.rs`) compares who is left once everything is
  settled. It knows neither search nor steps.
- New host tests:
  - a fault marked again whose new own handler only its own dependant receives
    from, and whose domain's handler is good: it goes to the domain's;
  - the same where the own handler is good by another way, and where it is good by
    another thread of the domain: it goes to the own;
  - a server that has received the faults of several domains, one thread each,
    ends: one domain a hold;
  - a ring whose first domain is small enough to be freed at once, and nobody
    makes a call after it: the second is ended;
  - a thread made and never started keeps its domain;
  - a domain that is lost while one of its threads waits to receive: a fault that
    could go there goes to the other handler, and its thread lives;
  - two rings lost at once, settled over holds, with a change between two
    (somebody gets the right to receive; the next to be ended is stopped; the
    budget of the first is destroyed).
- Loom: the last receiver goes while a fault is queued; a `CREATE` in a shared
  section against a search; a pager's fault in one against a domain's end.
- Counts at 16 and at 64 domains; the fuzzer; the boots of faults and pagers.
- `bench-compare` for a message, as `note_received` is on the path of one that
  moves a capability.

## 9. In which order

1. The masks and counts, kept and checked, used by nobody.
2. The search reads them; the order of `settle` and its results stay as they
   are. The places go to 0 here.
3. Section 5 with a loop round it: one search for each domain that is ended, and
   still all of them in one hold.
4. One domain a hold, and who carries on (section 6).

Each is a pull request that is safe to stop after. The second alone takes the
worst hold of the kernel away.

## 10. Questions

The first two were answered in review on 2027-01-02, by the session that
coordinates the plan.

1. **Is a search in one hold accepted, though it grows with the count?** Yes, at
   today's sizes. The numbers at 64 / 255 go to the owner with K5, counted and
   timed. The other way is a search in steps against a count of changes: each
   hold would be short, but a program that keeps changing things would have to
   be held off, and that is the harder kernel to be sure of.
2. **At which priority does the thread of section 6 settle?** At that of the most
   urgent thread whose fault is left, under the three conditions there.
3. **Open: is the exact choice of handler worth 2D²?** Recommended: yes, keep it,
   and look again when the time is measured before K5. Without it, a handler would
   be taken only if a receiver of it joined `good` before the fault's own domain
   did. That is always safe and costs no search, and the third row would be about
   4 200 at 64 / 255. But in rare rings a fault would go to the domain's handler
   although the thread's own could have answered, which `docs/faults.md` says it
   does not.

## 11. What the first version had wrong

Found in review, by reading:

- It delivered to any handler that `good` receives from. That could close a ring
  that nobody finds (5.2).
- A server that ends with the received faults of many domains could still end
  them all in one hold (5, step 1).
- The ended domain could be gone in the same hold, and nobody left to carry on
  (section 6).
- It counted a thread from its start and not from when it is made, which would
  have ended domains that stay today. No count of threads is kept now.
