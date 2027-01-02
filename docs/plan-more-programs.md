# More than 16 domains and 64 threads

Status: **plan, 2027-01-01. Nothing of it is built.** The owner asked for the plan; building it needs a yes of its
own. Written against `8e7fe472` (`master`). Builds on `docs/limits.md` (stages L1 to L7) and
`docs/design-limits-next.md` (LR, L4a, L4b, decisions O1 to O4).

**Marks.** *(code)*: read in the source, file and line given. *(doc)*: taken from the note named. *(count)*: arithmetic
on those. *(guess)*: an estimate that nothing checked. No code, test or boot was run for this plan.

Words: a **domain** is a running program with its own memory and rights. A **hold** is a stretch in which the kernel
cannot be interrupted on a core. A **share** is how many domains and threads a program may have (`LIMITS`). **D** and **T**
are the kernel's numbers of domains and threads: 16 and 64 today.

## 1. One page for the owner

**What limits what today.** The kernel has room for 16 programs and 64 threads. `full` gives out all 16 and 63 of the 64.
That is why only one USB stick is served, why the shell runs two programs when USB is on, and why the desktop has
either network or USB and never eight programs with both.

**Why not just write a larger number.** Many steps in the kernel look at every program or every thread while nothing
else can run. With a number four times as large they take four times as long, and one of them about sixteen times. Real-time
promises would get worse. So this plan first removes the "look at all" steps, and raises a number only when nothing depends on it any more.

**What you get, step by step.**

| After | You get |
|---|---|
| Group A (K0 to K4) | Nothing new to see. Ending programs, deleting rights and handling faults hold the kernel for less time than today |
| Group B (K5, U1, U2) | Room for 64 programs. **Two sticks at once**, if the measured thread use allows it (4.3). More programs beside USB wait for threads (group C) |
| Group C (K6, K7, U3) | Room for 255 threads. **Up to four sticks. The whole desktop:** eight programs, USB, sticks and network together |
| Group D (K8) | No fixed number of programs or threads: memory and each program's share are the only limits |

Group C reaches both of your goals. Group D fulfils your rule that a real system has no fixed tables, and can wait.

**What it costs.** The kernel part of groups A to C is about the size of donation and the per-program limits together
(pull requests #185 and #205, some 8,000 lines with tests) *(guess)*. The sticks are about the size of the Pearl stick work
PS2a and PS4 (b) twice over *(guess)*. Group D is as large as group C's kernel part again *(guess)*. Memory: under 1 MiB more
in the kernel, and 12 MiB for each further stick.

**The risk.** This is the most central code there is: a mistake shows as a program that never wakes, or as a right
that outlives its owner. Two pieces carry most of it: deciding that a fault can be answered by nobody (K3), and
threads waking each other through lists (K6). Each goes in alone, with models of every interleaving (Loom), and can be taken back alone.
One piece (K4) touches the path of every message and may cost a little there; it is measured before it is merged.

**Recommended:** yes to groups A, B and C, in this order; decide on D when C is done.

## 2. Every place that depends on 16 or 64

### 2.1 What the earlier design says, checked

| Piece | Code today |
|---|---|
| L1, L2: memory | Built *(doc: limits.md 8)* |
| LR 3.1, 3.2, 3.4: rings of fault handlers and pagers, waiters of a region, counts of holders | Built *(code: `scheduler.rs:968-1014`, `:1121-1125`, `:1023-1033`)* |
| LR 3.3: faulted threads as lists with counts a domain | **Not built**: `faulted` is a `u64` (`scheduler.rs:1120`), `pending` an array (`:934`) |
| The fault search reads the tables once; a domain's end is in steps | Built *(code: `faults.rs:53-95`, `:661`; doc: design-cap-table.md 5)* |
| L3, L4, L5, L6 | **Not built** |
| Counts for each budget | Built since: `LIMITS`, ABI 6.0 *(code: `object.rs:140-187`)* |
| New since: donation and deadlines | Nine more tables by thread, some with thread numbers of 8 bits *(code: `donation.rs:143-172`)* |

Two lines of `docs/limits.md` section 6 are out of date. "A list a priority" no longer fits the run queue: it is ordered by deadline
too (`queue.rs:16-52`), so it needs a tree. And a timer entry cannot simply live in the thread's record: a thread may have
left entries on several cores (`timer.rs:6-11`).

### 2.2 The places

"Now" is what K5 or K7 needs; "later" is group D.

| What | Where *(code)* | Becomes now | Later |
|---|---|---|---|
| **By domain** | | | |
| The exclusive lock takes every table, one guard each | `scheduler.rs:1362`, `:3237` | The world lock alone (K4) | same |
| The rank checker's depth of 32 locks | `sync.rs:211` | As is: fewer are held | same |
| Table, memory lock, state, generation, ceiling | `scheduler.rs:874-891`, `:1048`, `:1115`; `donation.rs:172` | Arrays of 64 | Pages of the domain's budget |
| Places and tree nodes, `u16`: 2,128 | `scheduler.rs:585-593`, `tree.rs:29-45` | 5,439, still `u16`; the pool of pager places stays 1,024 | Links in the slots |
| Sweeps of every table: destroying an object, a domain's end with devices, a payer's end, the fault search | `teardown.rs:684`, `dma.rs:602`, `priority.rs:747`, `faults.rs:687` | The object's own ring of holders (K1, K3) | same |
| Domains doomed by a `DESTROY` | `dma.rs:659` | A mark on the budget being destroyed, by the thread that does it (K1) | same |
| Domain masks of 32 bits | `faults.rs:45` | Gone with K3 | |
| TLB tag = domain + 1 | `process.rs:795` | Unchanged to 254 domains: Arm has 255 tags, x86 4,095 (`aarch64/paging.rs:183-186`, `x86_64/paging.rs:230`) | Tags handed out by generation |
| A tag the benchmark believes unused (200) | `kernel/src/bench.rs:127` | Unchanged at 64 | Must move |
| Shootdown sets, two words of cores or more a domain | `shootdown.rs:72-82`, `process.rs:117` | Sized at boot for 64 | In the domain's page |
| Port ranges (x86), port masks | `x86_64/devices.rs:42`, `scheduler.rs:919` | Arrays of 64 | In the domain's page |
| Domain number in 8 bits | `records.rs:91`, `object.rs:259`, `:216` | Fits to 254 | Wider |
| Records of waiting CPU numbers, 4 a domain | `priority.rs:115-123` | Array | In the domain's page |
| **By thread** | | | |
| `u64` masks: `faulted`, `working`, `budgeted`, `throttled`, `overrun_pending`, `awaited_by`, `involved`, `retimed`, `took`, `homed` | `scheduler.rs:1088-1120`, `:656`; `donation.rs:155-170` | A flag in the record for "is this one"; a list where the kernel asks "which ones" (K6) | same |
| Thread numbers of 8 bits, 255 = nobody | `donation.rs:84`, `:143-162` | 16 bits | The record's place |
| Scans for "the threads of this domain" | `scheduler.rs:3286`, `:3917`, `priority.rs:1061` | The domain's list of threads | same |
| Scans for "who pays", "who allocates", "who waits for a stop" | `teardown.rs:400-440`, `:513-524` | A list a budget; a waiter list a thread | same |
| Run queue a core, a ring of 64 | `queue.rs:54-98`, `process.rs:66` | A tree ordered by rank (K6) | same |
| Timer queue a core, an array of 64 | `timer.rs:67-110`, `process.rs:68` | A tree ordered by time (K6) | same |
| Threads due back from their period: every throttled bit, interrupts off | `budget.rs:378` | A list a core, ordered by time | same |
| Chains of loans, arrays of 64 on the stack | `donation.rs:767`, `:791` | The array stays 64 and becomes **the longest chain**: a call past it is served without a loan | same |
| Waking waiters, each found by a pass from the front | `ipc.rs:694` | A pass that goes on where it was, 64 a hold (K6) | same |
| Counters, 448 bytes a thread **on every core** | `metrics.rs:397`, `:460` | In the thread's record, written by the core that runs it | same |
| Records, allocations, accounts, placements | `scheduler.rs:1050-1084` | Arrays of 255 | A page a thread, paid by its budget |
| Thread places for freeing a domain | `scheduler.rs:4188`, `:4211` | As now, one kept a dying domain | The dying domain's own page |
| **Both** | | | |
| A share's counts: 8 bits each, 255 most | `object.rs:140-187`, `abi/src/lib.rs:1313-1331` | 64 and 255 fit: **no new form** | A wider form (section 7) |
| 1,024 endpoints, notifications, replies for everybody | `scheduler.rs:841-864` | Counted by budget, and larger (K5; 2.4) | In the object |
| Tests under Loom and Miri | `scheduler.rs:100-115` | Stay small (4 and 8 or 16) | |

Boot checks: `object.rs:197-207` ties the numbers to `abi::limits`, and the root task compares them at its start
(`root.rs`, `tables_are_known`) and adds up its shares when it is built (`top_total`).

### 2.3 Worst case before and after

"Just raise it" is 64 and 255 with the code as it is. Counts, not times. No worst-case time of these holds has been measured
*(doc: realtime.md 7)*.

| Path | 16 and 64 today | Just raise it | This plan |
|---|---|---|---|
| Entering the exclusive lock | 16 locks, each may wait for a message in progress | 64 | 1 lock, then at most one wait a core |
| Destroying one object: places read | 1,024 | 4,096 | Its own holders, 64 a hold |
| `DELETE`: children handed up in one hold | 2,127 | 5,438 | 128 |
| Payer's end: places read | 1,024 | 4,096 | The contexts it pays for, 64 a hold |
| One fault search: matches | 65,536 | 1,044,480 | None in the usual case; else steps (K3) |
| Searches in one hold, bad case: places read | 267,264 *(doc)* | 4,198,400 | At most 64 a step |
| A domain's end: threads looked at | 64, four times | 255, four times | A flag; then its own threads, 16 a hold |
| Putting a thread in a run queue or timer queue | 64 | 255 | about 2 log2 of 255: 16 |
| Threads due back, interrupts off | 64 | 255 | 16, then interrupts are let in |
| One signal waking everybody: list steps | about 2,000 | about 32,000 | 64 a hold |

Every row of the last column is at or below today's. That is the rule for the whole plan:
**a number is raised only in a pull request after the one that made its row independent of it.**

| Memory | Today | This plan at 64 and 255 | Group D |
|---|---|---|---|
| Domain tables and tree, 68 bytes a place *(doc)* | 68 KiB | 272 KiB | 3 pages a domain, paid by it *(guess)* |
| Thread records, about 1.3 KiB *(guess)* | 83 KiB | 330 KiB | 1 page a thread, paid by it *(guess)* |
| Thread counters | 28 KiB **a core** | 112 KiB in all | in that page |
| IPC pools | 3 x 1,024 | 3 x 4,096, a few hundred KiB more *(guess)* | in the objects |

Until group D these are arrays of the kernel's own, as now, and no budget pays for them; what a program can take of them is its share.

### 2.4 Something that breaks if only the number is raised

1,024 endpoints is exactly 16 tables of 64 places. So today one can show that the pool mostly lasts *(doc: design-program-limits.md 1)*.
With 64 domains the tables could name 4,096, and one program with many domains could starve everybody. K5 therefore counts
each kind by budget: **at most 64 of each kind for each domain in the budget's share**, out of a pool of 4,096. The sum then always fits.
Past it the answer is `NO_MEMORY`, as from a full pool today. K0 checks that none of our programs needs more.

## 3. The two ways

**The clean way:** lists and trees in place of sweeps, then records in pages that the maker pays for, no number.
**The stopgap:** change two constants.

**Why the owner declined the stopgap (O3, and question 4 of limits.md).** It makes every sweep and hold longer, and the
sweeps stay. The order chosen was to remove scans first.

**What has changed since 2026-12-19:**

| For the stopgap | Against it |
|---|---|
| Shares exist: one program can no longer take every place | Tables have 64 places, not 32: each further domain costs twice what it did |
| The fault search reads the tables once | Donation and deadlines added tables by thread, with 8-bit numbers and more masks |
| A domain's end is in steps | Threads past 64 do not fit the `u64` masks, and one word read at once is part of why some of that code is right (`budget.rs:368-376`) |

So for threads the stopgap is no longer a change of a constant at all. For domains it still is: **32 domains with 64 threads** would
build with two small changes (the rank checker's depth, `abi::limits`) *(guess)*, and double the domain rows of 2.3.
It buys two sticks sooner, at the price the owner declined.

**Recommended: the clean way, cut so that it pays early.** Groups A to C keep arrays but remove what made them expensive,
so raising the number costs memory and no time. Group D then moves the arrays into pages. Nothing of A to C is thrown away by D except
the arrays themselves.

**What an attacker could use up, and who pays.**

| | Today | Groups B, C | Group D |
|---|---|---|---|
| Domains, threads | Its share (a `run` program: 1 and 4) | The same | Its share, **and** its own pages |
| Endpoints and the like | The common pool | 64 of each for each domain of its share | Its pages |
| The time of others | Sweeps it can set off, as long as the tables | Steps of fixed size, on its own time between holds | The same |
| Kernel memory nobody paid for | Fixed at boot | Fixed at boot | None |

Shares stay in group D. Without them a program with much memory could still fill the machine with threads.

## 4. What the system needs

### 4.1 Domains and threads

By the shares in `root.rs:240-290` *(code)*, which are what has to fit. Threads include the 4 kept for one restart. Real use is
probably lower. The test kernels already print it (`slots:` lines, feature `slots-report`, `object.rs:1735-1775`), but no note has the
numbers and the logs of the last six daily runs do not show them; K0 writes them down.

| Case | Domains | Threads | `xhci` sessions |
|---|---|---|---|
| `full` today: one stick, two programs | 16 | 63 | 3 (keyboard, adapter, stick) |
| Each further stick, FAT or Pearl (`usbdisk` and its reader or file service) | +2 | +8 | +1 |
| `full`, two sticks | 18 | 71 | 4 |
| `full`, four sticks | 22 | 87 | 6 |
| `full`, eight sticks | 30 | 119 | 10 |
| Desktop now, no USB, no network, eight programs | 15 | 58 | 0 |
| Desktop with USB and mouse, five programs (#363, open) | 16 | 61 | 2 |
| **Whole desktop:** eight programs and the TLS helper, keyboard, mouse, network, one stick | 25 | 96 | 4 |
| The same, two sticks | 27 | 104 | 5 |
| The same, four sticks | 31 | 120 | 7 |
| The same, eight sticks | 39 | 152 | 11 |

64 domains and 255 threads hold every row. The number 255 is the most that a share's 8 bits and the kernel's 8-bit
numbers reach without a change of form.

### 4.2 Memory

Budgets, MiB *(code: `root.rs:1142-1159`, `:1658`, `:1896`, `:2887`; a 1920x1080 screen)*.

| Part | MiB |
|---|---|
| File service (512 MiB free or more) | 64 |
| Disk driver 4, network 12, console 1 | 17 |
| USB with one stick | 28 |
| Each further stick (driver 4, reader or file service 8) | 12 |
| Desktop: `desk`, `term`, and three pictures of the screen | 30 |
| **Whole desktop, one stick** | **139** |
| **with four sticks / with eight** | **175 / 223** |

| Machine | Whole desktop, eight sticks |
|---|---|
| 1 GiB | About 950 MiB free at the start *(guess)*. The shell takes half for its programs, 475, which is eight windows at 1920x1080 (80) with room. System and shell together about 700: fits. At 3840x2400 the three pictures are 111 in place of 24: about 785, still fits, and the eight windows need about 300 *(doc)* |
| 32 GiB | Memory is no limit. The tables are, then sessions and places below |

### 4.3 Two sticks with 64 threads

After K5 there are domains enough, but the shares come to 71 threads. Keyboard, readers and drivers have shares of 4 and
probably use 1 to 3 *(guess)*. K0 measures it. If seven can be taken back, two sticks come with group B. If not, two sticks come with
group C. Two Pearl sticks are the tighter case, because a file service needs its 4.

### 4.4 Which limit comes next

| Limit | Today *(code)* | One to four sticks, whole desktop | Eight sticks |
|---|---|---|---|
| `xhci` sessions | 3 (`user/src/link.rs:560`); the library has 8 (`xhci/src/bus/mod.rs:56`) | 7: a constant | 11: **does not fit.** The signal bits of two sessions would fall on each other from the ninth on (`link.rs:566-572`), and the library's 8 |
| Places of `usbroot`, 64 | Fewest free with one stick: 29 or more, held by the boots (`test-matrix.py:5385`) | About 7 a further stick *(guess)*: 8 left | **Does not fit** |
| Places of `xhci`, 64 | 12, 4 a session, 4 in passing *(doc)* | 44 | 60: too close |
| USB devices: 16, of which 12 behind hubs (`bus/mod.rs:54`, `hub.rs:31`) | | Fits | 8 sticks, keyboard, mouse, adapter and hubs: 13 or more, beside a laptop's own |
| Boot images: 24 (`abi/src/lib.rs:1655`) | 20 in `full` | 23; 24 with the stick-saving program. **Then full** | same |
| DMA spaces: 8 | 3 | 3: all sticks share `xhci`'s | 3 |
| DMA windows of a space: 64 | about 18 | about 26 | about 34 |
| The shell's programs: 8, or 2 with USB (`shell.rs`, `RUNNING`) | | 8: a constant | 8. A ninth window does not fit `term`'s places (55 of 62 used, *doc*) |
| The sum of shares | full | A new case in `top_total` | same |

**So four sticks is the natural first maximum.** It needs constants only. Eight needs wider signal bits, a larger
library, and a supervisor that holds fewer rights a stick. This plan stops at four, and says so on the screen (5.5).

## 5. Several sticks: what changes outside the kernel

### 5.1 One set of programs for each stick

| | One set a stick | One shared set |
|---|---|---|
| Domains, memory | 2 and 12 MiB each | 2 in all, less memory |
| A hostile stick | Stops its own two programs | Stops the reading of every stick |
| A pull | Its programs end; nobody else notices | The program must survive losing one |
| Code | Exists; the supervisor must run several | The reader, the driver and the file service each learn "which stick" |

**Recommended: one set a stick.** It is why a Pearl stick got its own file service
(`design-pearl-sticks.md` 5), and a stick is the least trusted thing in the machine.

`usbroot` today has one place for a stick, one choice and one report (`usbsupervise.rs:137-195`, `usbreader.rs:187`).
It gets a table of up to four, each with its own failure count. It already asks a starting driver from time to time
and does not wait for it, so a slow stick need not hold up the next; that is kept.

### 5.2 The stick endpoint

There is one endpoint for the whole boot, and the reader of the day receives on it (`usbreader.rs:262`). Two readers on it would
take each other's calls. So `usbroot` keeps that endpoint for itself, and answers two questions: *which sticks are there* (number, port,
state) and *give me stick n*. Each stick's reader or file service has an endpoint of its own, which ends with the stick.
This is the protocol between our own programs (`nacre-stick`, its version goes up), not the kernel's.

### 5.3 Names and commands

- **Names.** As decided (`design-volumes.md` 4.4): the same four digits make both names refused and eight digits shown;
  two exact copies become `+1` and `+2`. Only the code for two sticks is missing.
- **`volumes`** lists every stick with its USB port. A stick that does not answer must not hold up the others: each is asked with a limit of its own.
- **`eject NAME`** ejects that one. There is no "eject the stick" when there are two.
- **`off`** asks all Pearl sticks to finish first and then waits for all. So it takes as long as the slowest, not the sum. Each that failed is named.
- **`copy A:x B:y`** goes through the shell, as from a stick to the pool now: read from one, write to the other. To a FAT
  stick nothing is written in `full`, as now. Between two Pearl sticks or FAT to Pearl it needs the build that may write Pearl sticks.
- **Two copies of one pool:** the rule of `design-pearl-sticks.md` 7.2 holds as it is.
- **Saving a file to a stick** (`full-save`): one save at a time, as now.

### 5.4 A stick pulled while another is written

The pulled stick's two programs end. The other stick has its own programs, ring, buffers and file service.
What both share is `xhci`. It must not wait for the gone device before it serves the other. Commands to the controller go one after another,
with limits of 1 second, and 5 for giving an address *(doc: design-usb.md 6.3)*, so a bad device can delay the *start* of another stick, not data
on its way *(guess; U2's test shows it)*. In a copy from stick to stick, a pulled source ends the copy and the half-written file
never appears under its name; a pulled target is a power cut for the target alone.

### 5.5 Fairness, and a hub full of sticks

**Fairness.** `xhci` serves sessions in turn, with at most 16 requests each in the air (`link.rs`, `OUTSTANDING`). The controller divides
the cable among devices *(guess: general knowledge, not checked)*. Nacre promises no speed for a stick. The keyboard has its own session and an endpoint the
controller serves by time. Programs of sticks are best effort and never run before a thread with a reservation.

**The attack:** a hub with many sticks, all hostile, plugged in at once.

| What it tries | Who bounds it |
|---|---|
| Many devices | `xhci`: 16, at most 12 behind hubs, so four are kept for the PC's own ports. Built |
| Devices that come and go | `xhci`: five failures a minute or 30 listings in ten minutes turn the port off. Built |
| Many programs started | **New in `usbroot`: four sticks served.** The rest are listed as `waiting: four sticks are in use` |
| Taking all four | **New: one of the four is kept for a stick that is not behind the same port of the PC.** So one hub gets three at most |
| Memory | `usbroot`'s budget, cut at the start for four. Nobody else's shrinks |
| The kernel's tables | `usbroot`'s share, the same |
| Log lines | 64 a minute (`usb.rs:76`). Built |
| CPU time | Three hostile readers are up to 12 best-effort threads. They slow other best-effort programs. Today one reader can do it with 4. U2 measures it; a cap by context is possible if it matters |

## 6. Real time and isolation: how each bound is kept

| Bound | Kept by | Shown by |
|---|---|---|
| Length of a hold | The fixed batches of 2.3 | K0's **work counters**: host tests count places read, links followed and threads looked at in each hold, and fail above a number written in `realtime.md` 7. They run at 16 and 64 and at 64 and 255, and the numbers must be **equal** |
| Time with interrupts off | The same batches, interrupts let in between | `rt-report` on the laptop (needs your word). QEMU shows nothing about time |
| A message's path | K4 adds one store, one fence and one load; K6 takes scans out | `bench-compare` by hand on each such pull request: at most 3% slower over K4, and no slower than today at the end of group C. The daily job under KVM for the cost of a call |
| Waiting for the exclusive lock | K4: one wait a core, where it is one a table today | The lock's own counters of waits and holds (`metrics.rs`, `LockSlot`), in the `scale` runs |
| A right ends when it is taken | K1 keeps the order: every capability is rewritten before the object goes | Host tests against the old sweep as the reference, as `tests/fault_search.rs` does now; Loom |
| No translation of another program survives | The tag rule is not touched until group D | Existing Loom models |
| Admission of reservations | Constant time at any count already *(doc: realtime.md 8)* | Existing tests |

One point in K1 rests on a rule to be kept: `ALLOCATE`, `CREATE`, `SPLIT` and the two range calls make capabilities with the world lock only
*shared*. Each makes the first capability to a *new* object, so no other core can reach that object's ring yet. `SPLIT` and both range calls were read and do
(`core/src/scheduler/shared.rs:351-378`, `:427-475`; `RANGE_DERIVE` makes a new object too) *(code)*; a Loom model holds it.

## 7. What programs and the disk see

**Disk format:** nothing changes.

**Kernel ABI, groups A to C:** no call, argument or status changes. Two constants do: `abi::limits::DOMAINS` and `THREADS`.
A program sees a larger number only if it asks for the root's share. By the rule used for 64 places (ABI 4.5) this is a **minor version** (6.2).
`design-pearl-sticks.md` called it an ABI change; it is one of this mild kind.

Three behaviours to write into the changelog: a program past 64 endpoints for each domain of its share gets `NO_MEMORY` where
it got one before (2.4); the 65th link of a chain of donating calls is served without the loan; and a fault that nobody can
answer is found a little later than now, not inside the same call (K3).

**Group D:** a share's three counts are 8 bits each in `LIMITS`. More than 255 needs a wider form: a new call, or a flag of this one. Old programs keep the old form and
see 255 where there is more. Domains and threads then cost their maker pages, so a very tight budget may be refused what it got before: a **major** version *(guess)*.

## 8. Steps

Sizes are in lines with tests, all *(guess)*; for comparison #127 (64 places) was 324, #205 (program limits) 3,221,
#185 (donation) 4,883, #301 (Pearl stick, read only) 1,082, #331 (`eject`) 676.

| Step | What | Useful by itself | Tests | Size |
|---|---|---|---|---|
| **Group A** | | | | |
| K0 | Work counters for each hold. The `slots:` lines of the test kernels collected into a table, with IPC objects added. D and T as build settings of the host tests | Real numbers in place of guesses; shares can be cut | Host; the line in existing boots | 500 |
| K1 | A ring of holders on each object; the sweeps of `make_dead`, `detach_ending`, the payer's end use it; a mark for doomed budgets | `DESTROY` of an object is short | Old sweep as reference after each call of each host test; random operations; Loom: a capability made in a shared section against a destroy; fuzzer | 1,500 |
| K2 | `DELETE` hands up 128 children a hold, as a domain's end does (`tree.rs:191`) | The longest hold of `DELETE` falls from 2,127 to 128 | Host; Loom against `REVOKE` and `DESTROY` | 300 |
| K3 | Who can answer a fault: counts of live and of waiting threads a domain, the endpoint's ring of receivers. Only a ring of faulted handlers needs the search, done in steps | The worst hold of the kernel goes | Old search as reference; the model in `tests/fault_model.rs`; Loom: last receiver goes while a fault is queued | 1,800 |
| K4 | Messages take the world mark; the exclusive lock takes no tables | Shorter entry to the lock | Loom: message against exclusive call; `bench-compare`; `scale` | 700 |
| **Group B** | | | | |
| K5 | D = 64; IPC pools counted by budget; ABI 6.2 | Domains are no longer what is full; what threads are left can be used | Work counters equal at 16 and 64; a boot where a hostile program takes all it may and a driver restarts | 600 |
| U1 | `usbroot` holds a table of sticks, with the table's size still 1; the stick endpoint of 5.2 | Nothing changes for the person; safer to review | Every existing stick boot | 1,500 |
| U2 | Two sticks: names, `volumes`, `eject`, `off`, `copy`, sessions 4; one place kept (5.5) | **Two sticks** | Daily boots: FAT and Pearl, two Pearl, two copies of one stick; one pulled while the other is written; a hub with six | 1,500 |
| **Group C** | | | | |
| K6 | In three pull requests: (a) lists in place of masks and scans, batches of wake-ups; (b) trees for run queue and timers; (c) donation with 16-bit numbers and the longest chain | Wake-ups, period changes and ends are short at any count | Trees against the present queues under random operations; `tests/queue.rs` and the deadline simulator unchanged; Loom for each list with its waker, its deadline and the thread's end; Miri nightly | 4,500 |
| K7 | T = 255; counters move into the record | Programs with more threads | Work counters equal at 64 and 255; a boot with 200 threads | 500 |
| U3 | Four sticks; sessions 7; the whole desktop as a kernel: shares, the shell's eight programs, 23 images | **Both goals** | Daily boots: desktop with eight programs, keyboard, mouse, adapter, two sticks; the same on 1 GiB | 1,200 |
| **Group D** | | | | |
| K8 | Domain and thread records in pages paid by the maker; IPC state in the objects; tags by generation; wide shares | No numbers; each program pays for what it takes | A few thousand domains and threads made and destroyed, free count back; Loom for freeing a record against a wake-up | 5,000 |

**Checks.** A pull request runs host tests, Loom and the boots it touches. The last ones that went through took six to seven minutes *(read from GitHub)*,
and the limit of 15 minutes a job stays. New Loom models that take longer, the boots with several sticks, and the runs at 255 go to the daily run; Miri stays
nightly. Nothing is run on the Mac.

**At the same time.** K0 first. Then K1, K2 and U1 can go beside each other: U1 touches no kernel file. K3 needs K1's ring. K4 is independent of K1 to K3,
but is best measured alone. K6 (b) is two files of its own (`queue.rs`, `timer.rs`) and can start with group A. K6 (a) and K1 to K3
change the same files, so they go one after another. U2 needs K5 and U1; U3 needs K7 and U2.

**Stopping early** is safe after every step: each leaves the system better or unchanged, and no step is half of a later one.

**The laptop.** Two runs would be worth asking you for: `rt-report` before K1 and after K7, and two real sticks after U2.

## 9. Decisions for the owner

| # | Decision | Recommended | Else |
|---|---|---|---|
| 1 | Which way | The clean way, groups A to C | Constants only: 32 domains soon, longer holds, no whole desktop |
| 2 | Numbers on the way | 64 domains, 255 threads | 32 and 128: less memory, and the whole desktop with eight sticks does not fit |
| 3 | The message path takes the world mark (K4). This is lock work, and **you paused lock work** on 2026-12-15 until measurements on a many-core machine | Lift the pause for this piece only, with the 3% limit | Keep 64 table locks at every exclusive entry: no cost for messages, and the wait to enter grows with the number of domains |
| 4 | A fault nobody can answer is found in steps | Yes | Keep the search in one hold: then K5 and K7 make the kernel's worst hold up to 16 times longer |
| 5 | Programs for sticks | One set for each stick | Shared: less memory, one bad stick stops all |
| 6 | How many sticks | Four, one place kept for another port | Two; or eight, with more work on `xhci` and `usbroot` |
| 7 | IPC objects counted by budget | 64 of each kind for each domain of the share | A count of its own in `LIMITS`: an ABI change |
| 8 | Group D | Decide after group C | Now, before the sticks: cleaner, and sticks come much later |
| 9 | Order | Group A, two sticks, then threads and the desktop | Threads first: the desktop sooner, sticks later. Domains are needed for both |

**Questions.**

1. May groups A to C be built, one pull request at a time, in this order? *Recommended: yes.*
2. May K4 touch the message path although lock work is paused, if it costs at most 3%? *Recommended: yes; if it costs more, it comes back to you with the numbers.*
3. Is four sticks enough for now? *Recommended: yes.*
4. Two sticks first, or the whole desktop first? *Recommended: two sticks; they need less.*
5. Does group D wait for a decision of its own? *Recommended: yes.*

## 10. Not checked

- No time was measured. The counts of 2.3 are read from the code and the notes, and the memory of a thread's record is a guess.
- How many threads each program really uses (K0). Whether two sticks fit in 64 threads hangs on it.
- Whether the search for a ring of faulted handlers can be cut into steps without ending a program that could still be helped. This is the hardest question of the plan; K3 starts with its own short design.
- How many places a stick really takes in `usbroot`, and the free memory of a 1 GiB machine.
- How a real hub and controller share the cable among several sticks, and how long a bad stick delays another's start.
- The places named in 2.2 come from a search for the two constants, for bit masks and for narrow numbers. A dependence written in another way would have been missed; K0's runs at larger numbers are there to find it.