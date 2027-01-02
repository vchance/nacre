# Design: who can answer a fault, without reading every table (step K3)

Status: reviewed 2027-01-02, third version. The first two of the pull requests of
section 9 are built (`core/src/scheduler/answerers.rs`, and `Search` in `faults.rs`).
The priority rules of section 6 are still open. Step K3 of
`docs/plan-more-programs.md`; its conditions are in section 6 there. The limits
go up (K5, K7) only if this holds. Section 11 says what the first version had
wrong.

## 1. What was wrong

As it was before the second pull request of section 9. A fault that nobody can answer ends its domain (`docs/faults.md`, "Chains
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
| `receive[e]` | The domains with a usable capability to receive at endpoint `e` | Where one is put in a table (`count_capability`), can no longer be used, as it is marked as being deleted or made dead (`uncount_capability`), or is moved (`pass_capability`) |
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
counts, as today. A domain that is not ending and has no thread that is alive and
not dying can answer too, also as today.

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

**Only `settle` searches.** A fault that is taken is handed over at once if a
receiver waits at the first of its handlers that is open. Else it is marked to be
delivered, also if somebody waits at the second. A region fault is queued at its pager if that endpoint is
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
   One that finds no usable handler there ends its domain, and with that the hold.
5. If a domain was ended and faults are left, somebody else does the next hold
   (section 6).

So a hold makes one search and ends at most one domain, and but for that last case
it does not deliver if it ends one. A call that
itself ends a domain (`DOMAIN_END`, a step of `DESTROY`) may end that one and one
more.

Ending comes before delivering because what a lost domain had received ends with
it. A fault handed to one of its threads and then lost would end the faulting
thread; today that depends on the numbers of the threads. One way to it is left: a
domain that is ended for want of a usable handler (5.2) may have been handed a fault
earlier in the same hold.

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
promised (`docs/faults.md`, "Chains end"). That text names one exception to "one at
a time", the waiters of a region that gets a new pager, which all fail together.
They too fail one at a time now, and the third pull request changes the text.

Cost: **3T + D(D - 1)/2**: a test for each fault moved, one for each failed, the
rows built again, and the domains that join.

### 5.2 Delivering

Every marked fault can be answered here. *Which* of its two handlers is safe is
another question: one that can answer only because of this very fault would close
a ring that nobody finds. Today `deliver` avoids it by searching with the fault
counted nowhere. The same result without a search for each fault:

- A fault helps only its own domain `d`. Let `A` be what joins `good` if `d` is
  left out altogether. Nothing in `A` depends on any fault of `d`. What is good
  **without thread `t`** is then: `good`, if `d` is `able` or another faulted
  thread of `d` waits at a place that `A` receives from; else `A`. "Waits" is as
  things stand after each delivery: a number kept for `d` says how many of its
  faulted threads reach `A`, and `t` is taken off it while it is asked about.
- A handler is **usable** if its endpoint is received by a domain that is good
  without `t`, and, if a receiver waits there now, the domain that holds the reply
  object it is armed with is good without `t` as well. The fault goes to the own
  handler if that is usable, else to the domain's.
- `A` stays right while the faults of `d` are dealt with, as it uses none of
  them. So it is one search **for each domain** and not for each thread. It uses
  the turned square. A fault that is settled takes its bits out of it, those that
  no other thread of `d` gives.
- So a delivered fault waits at a domain that is good without it. That leaves
  `good` as it was: what was found for the others holds, and nothing is lost
  after.

`A` is seldom needed. The search knows in which order the domains joined. If `d` is
`able`, or what receives at the own handler joined before `d`, and where a receiver
waits the holder of its reply object did too, the answer is there.
It is also there if only one handler is open and no waiting receiver there is of
the kind below.

**A waiting receiver whose reply object another domain holds.** Another thread of
its domain can have sent it away with `MOVE`. A fault handed to that receiver waits
at the new holder, who may be stuck itself. Today the fault is handed over, the
search that follows finds the ring, and a domain in it is ended. Here such a
handler is passed over, and the domain's taken if it is usable. If neither is, the
fault has no handler: its domain is ended, as the one of this hold, and what is
still marked stays so.

- It is better than today where the other handler is usable: nobody is ended.
- It is worse in one state: no other handler is usable, and the holder is stuck on
  a fault that could have moved to another handler. Today that saves both.
- Only a domain that may receive at that handler's endpoint can bring that about, by
  moving its own reply object away: `RECEIVE` takes both from the caller's table, and
  nothing but a `MOVE` from there takes the reply object out. Each such domain may
  take the fault and end the program in any case, by its answer. Region faults do
  not come this way, so a pager gains nothing by it.
- The other way is to search again after such a delivery. An unlucky chain of
  them has no bound below the number of receivers, and nobody to carry on, as no
  domain was ended.

Apart from that the choice is what it is today: as if the faults were delivered
one by one, each to its own handler if that can answer without it. The order is
domain by domain, that of the fault just taken first, and not by thread. Only that
the one taken comes first is promised.

Cost: **5T + (D/2) log2 D + 2D²**: the rows built and turned again, four tests for
each fault (who receives and who holds, for two handlers), and for each domain one search and at most D bits taken away. The last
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
- `settle` clears it when a hold ends no domain, and `clear()` resets it.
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

A marked thread has a state of its own. Today it is `State::Ready`, which did no
harm within one hold. Between two it would: binding a reservation to the thread
(`attach`, `priority.rs`) or giving one back (`restore`, `donation.rs`) takes `Ready`
for a thread that wants the CPU, and would count time that it cannot use.

**What a program sees:**

- When two or more domains are lost at the same moment, the second is ended a
  little after the first and not in the same call. The plan lists this for the
  changelog.
- If a domain is ended for a lost fault while another has a faulted thread, the
  first is gone, and the other's fault delivered again, a step later.
- Any other domain that ends while faults are left is also gone a step later, and
  its end signal and its budget come then.
- With no other fault about, nothing changes.

A fault just taken may now be delivered, or lost, only in a later hold. A mark on the
thread says that it has not been delivered yet, so that `fault_delivered` counts it
once when it is, and so that the line for one that is lost does not say its handler
is gone if it never had one.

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
| One that delivers, at worst | 9T + D log2 D + D + D(D - 1)/2 + 2D² | 1 288 | 11 232 | 12 951 |

| | Now, 16 / 64 | After |
|---|---|---|
| Places of tables read for a search | 267 264, no bound proved | 0 |
| Full searches in a hold | 261 | 1 |
| Domains that lost faults end in one hold | 16 | 1 |

**The third row is four times what the first version of this design said for
64 / 255 (3 102).** The difference is the 2D² of 5.2, the price of choosing the
handler exactly as today (question 3).

These are worked out, not counted, but for the first: with the second pull request the
turn and the domains taken are counted, 48 and 256 (`a_call_while_a_chain_of_faults_waits`),
and one look at each thread comes to that. The other two get a row in `tests/holds.rs` at both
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
  is compared with a fresh search too, and again after all deliveries, where nothing
  may be lost. In 5.2 every choice is compared with the old search with that fault
  counted nowhere, but for receivers whose reply object another domain holds.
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
  - a receiver whose reply object was moved to a domain that is stuck on the fault's
    own domain: the fault goes to the other handler and nobody is ended; with no
    other handler its domain is ended, and the holder after it if nothing saves it;
  - a reservation bound to a marked thread between two holds counts no time;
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
- `bench-compare` for a message, as `pass_capability` is on the path of one that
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

Answered in review on 2027-01-02, by the session that coordinates the plan.

1. **Is a search in one hold accepted, though it grows with the count?** Yes, at
   today's sizes. The numbers at 64 / 255 go to the owner with K5, counted and
   timed. The other way is a search in steps against a count of changes: each
   hold would be short, but a program that keeps changing things would have to
   be held off, and that is the harder kernel to be sure of.
2. **At which priority does the thread of section 6 settle?** At that of the most
   urgent thread whose fault is left, under the three conditions there.
3. **Is the exact choice of handler worth 2D²?** Yes: what a program sees goes
   before the steps. The time measured before K5 decides whether this is looked at
   again. Without it, a handler would
   be taken only if a receiver of it joined `good` before the fault's own domain
   did. That is always safe and costs no search, and the third row would be about
   4 800 at 64 / 255. But in rare rings a fault would go to the domain's handler
   although the thread's own could have answered, which `docs/faults.md` says it
   does not. The usual case costs nothing either way (5.2).
4. **A receiver whose reply object another domain holds** (5.2): does such a handler
   count only if that holder is good without the fault? Yes, as only a domain that may
   receive the fault can make that state, which review confirmed. The third pull
   request brings a test of it, and a line in `docs/faults.md` and the changelog.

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

The second version took it that a fault handed to a receiver waits at the
receiver's own domain (5.2).
