# Limits for each program, with the fixed tables left as they are

Status: design, 2026-12-31, against `origin/master` at `64ac939e`. Nothing is built, run or measured; numbers
that are not constants in the code are estimates. The owner approved "each program gets its own limits" and
asked to be asked again if the interface changes: section 3 says it does, by one added call.

Background: `docs/limits.md` (L4 to L7), `docs/design-limits-next.md`, `docs/design-posix.md` 9 to 11.

## 1. What a program with a budget can use up

Read from the code. "Charged" means: a budget's pages or counts go down and come back.

| Table or pool | Size | How a program takes one | Charged now? | When empty |
|---|---|---|---|---|
| Domain slots (`MAX_DOMAINS`, `scheduler.rs:100`) | 16 | `DOMAIN_CREATE` (`:4398`) with a budget it can spend | One page (root table), nothing for the slot | No program starts, no driver restarts. `full` uses 13 |
| Thread slots (`MAX_THREADS`, `:109`) | 64 | `THREAD_CREATE` (`:4546`); `create_charged(budget, 0, ..)`: no pages. The capability may be deleted at once and the thread lives on, so **one capability place is enough for 64 threads** | No | As above; also no new thread for anyone |
| DMA spaces (`abi::dma::SPACES`) | 8 | `DMA_CREATE` (`dma.rs:273`) takes **only a budget**: no device authority. Not named in the briefing | Pages (`Space::cost`), no count | Every driver that needs a space (xhci, nvme, network) fails to start. **A worse hole than the threads: 8, not 64, and no capability places needed** |
| Endpoint, notification, reply slots | 1,024 each (`:831`) | `CREATE` (`shared.rs:302`). Only a capability keeps one alive, so a domain holds at most 64 | Share of a chunk (1 page per 48 objects) | `NO_MEMORY` for all. Reachable only with 16 domains' tables, so the domain limit below bounds it |
| Object chunks | 1 page per 48 objects | any object | **Yes**, pages of the budget (`object.rs` `new_chunk`) | that budget only |
| Capability tree places (`PLACES`, `:589`) | 2,128 | by domain: `MAX_DOMAINS * 64` table places and 64 pager places a domain | Fixed shares a domain, not shared | none shared |
| Pager places, regions | 1,024; 128 attached and 64 regions a domain | `REGION_*` | Per domain | Bounded by domains: 2 domains, 256 of 1,024 |
| Device objects, interrupt lines, ports, PCI functions | 32 (`DEVICE_SLOTS`) | need `DeviceControl` (`devices.rs:217`, `pci_claim` `dma.rs:151`); the object sits in a kernel chunk | No, and **not reachable by a `run` program**, which is given the console and a budget | Authority-bound, not budget-bound |
| Timers, wait links, run-queue entries, `u64` thread masks | by thread slot | by thread | via threads | Bounded by threads |
| TLB tags (domain + 1), shootdown sets, `kept` records | by domain slot | by domain | via domains | Bounded by domains |
| Mapping records, page tables, page lists, regions' records | kernel memory | `MAP`, `ALLOCATE` | **Yes**, pages (L1, L2) | that budget only |
| Admission (CPU share) | per core ledger | `CONTEXT_SET` | **Yes, already per domain**: a new domain's share is 0, a share is cut from the giver's own and comes back when the domain ends (`DOMAIN_CEILING`) | the domain's share only. This is the precedent for what follows |
| The log (`klog` ring) | fixed bytes | any `WRITE`; each domain end prints | No | Wraps: a flood hides earlier lines. Evidence, not function. Left alone |
| "Transactions" | none in the kernel (the file server's 2 MiB is user space) | | n/a | n/a |

So three pools need a count of their own: **domains, threads, DMA spaces**. The rest is bounded through them
or by authority. Endpoints, notifications and replies are bounded by 64 places a domain times the domains a
program may hold; that stops being true when capability spaces grow (L6), and L4 removes the pools then.

## 2. The mechanism

**Counts in the budget, charged at creation, given back at the end, a child's share cut from its parent's as
pages are.** `Object::Budget` gets `slots_left` and `slots_total`: one `u64` each, four 16-bit lanes
(domains, threads, DMA, spare). They change under the budget's lock, as `left` and `total` do.

- Charge: `create_charged_with` and `domain_create`'s charge take a count with the pages, under the same lock
  and with the same `doomed` check, undone on every failure path.
- Give back: a thread's at `retire_thread` (`:4164`; `thread.budget` is already kept: it holds a reference),
  a domain's where its slot becomes `None` (`free_domain_*`), a DMA space's at `free_dma`. Each *before* the
  reference to the budget is released, so `DESTROY`'s wait for `left == total` covers counts too.
  The count follows the slot, not the object: a thread's object may outlive its slot.
- Split: `Objects::split` moves counts from the parent in the same hold as the pages. A budget's own use is
  charged to it alone, so **one lock is taken, as now** (`object.rs` module comment: a budget's lock is a leaf).
- Destroy: the child's counts go to the parent with its pages (`release_noting`'s refund), and
  `destroy_object`'s assertion (`teardown.rs:632`) checks counts as well.
- Root: the boot budget has the table sizes, less the root task's own domain and thread (boot `spawn`).
  **What root does not hand out is its reserve**: nobody else can draw on it.

Forms compared, in privileged lines added (my estimate from reading the code):

| Form | Lines | What it needs from the interface | Carries over to L4 to L7 |
|---|---|---|---|
| **A. Counts in the budget** (above) | about 120 without the call, 170 with | one call to set shares (section 3) | **Yes**: becomes the quota (as Linux `pids.max`, a Zircon job policy). Only the rule "sum of shares is at most the table" goes, harmlessly |
| B. A table of counts by creating domain (`[u8; 16]`) | about 70 | a limit per domain: a new call or a change to `DOMAIN_CEILING` | No: a child domain escapes by being a new payer unless shares are cut by hand; and "budget paid, budget ends" (`DESTROY`) is then not the unit of teardown. To be undone |
| C. A price in pages (a thread costs `P` pages, a domain `Q`) | about 25 | **none** | Partly: records cost pages at L4 anyway. But see below |

Why C does not work. Every `run` program is cut from the shell's 4,096 pages (`SHELL_PAGES`). To keep them to
about 12 of the 64 threads a thread must cost 4,096 / 12 = about 340 pages; a `run` program has 512
(`shell.rs:55`), and its first thread is already one. A price low enough for honest programs lets the pool pay
for 64 threads: the hole. Pages and slots are not proportional. C is rejected.

## 3. The interface

**Without any change a program sees: not for the exact form.** What can be done with none: every split-off
budget gets a share by a rule from its pages. That cannot be right for a 512-page `run` program (1 domain, 4
threads, no DMA) and for `usbroot` (6,144 pages, 5 domains, perhaps 15 threads) at once; pages are not slots
(C above). A rule by depth ("budgets split from the boot budget are unlimited, deeper ones get 1/4/0")
protects against a hostile `run` program but not by construction: it fails the trusted depth-2 drivers
(`xhci` needs a DMA space), and the reserve for restarts then rests on the shell's own limit of 2 programs.
I did not pursue it.

**The smallest change: one new call, `call::LIMITS` (68), additive.**

```
LIMITS(budget, set, domains, threads, dma) -> [domains_left, domains_total, threads_left, threads_total, dma_left, dma_total]
```
- `set = 0` reads; needs `SPEND`. `set = 1` sets the totals of a budget split from the caller's: needs
  `DESTROY`, the right the splitter alone has. The difference moves between the budget and its parent in one
  hold of the parent's lock. `NO_MEMORY` if the parent lacks it or the budget has used more; `INVALID` for
  `set` above 1; the words beyond are 0, else `INVALID`.
- A program holding only `SPEND` on its budget (what the shell gives) **cannot raise its own limit**.
- Feature bit `LIMITS`. `SPLIT` is untouched: its fourth word is ignored today, and giving it a meaning
  could hit a caller that is not the `rt` wrapper and passes anything there.

**What a program built for the version before sees.** Its calls have the same shape and the same
statuses. A new budget it splits (without calling `LIMITS`) holds the default share (below) taken from its
own, so a program that starts a fifth thread under the default sees `NO_MEMORY`: **the status the full table
gives today**, so no new case in its code. That is a change of behaviour, not of form, and it is the reason
to ride in **ABI 6.0**: 6.0 is already a version programs are rebuilt against, and `LIMITS` as a feature
bit costs nothing there (a 5.2 would also work). Separate commits from `WRITE`'s change, one version number.

Default share of a split not set: **1 domain (its own), 4 threads, 0 DMA**, from the parent's, less if it has
less. It decides what `run` programs may do.

## 4. The numbers (full: 16 domains, 64 threads, 8 DMA spaces)

Domains are counted from the code (design-one-kernel 306: 13 of 16, of which `usbroot` has `xhci`,
`usbkbd`, `usbdisk`, `usbread`). **Threads are estimates** by reading `thread_create` calls (console 2,
files 3, shell 2, `usbdisk` 2); **measure first** (step 3). A thread's domain is charged to the budget the
program runs on, so a supervisor's budget covers itself and its children.

| Budget | Domains | Threads | DMA | Why |
|---|---|---|---|---|
| root, own use | 1 | 3 | 0 | boot domain and thread, a supervisor thread or two |
| console | 1 | 3 | 0 | |
| shell (itself + 2 programs) | 3 | 12 | 0 | itself 4; `run` programs 4 each; the shell's limit is 2 programs |
| block (disk driver) | 1 | 2 | 1 | |
| files | 1 | 5 | 0 | |
| netroot (itself, driver, net) | 3 | 8 | 1 | |
| usbroot (itself, xhci, usbkbd, usbdisk, usbread) | 5 | 16 | 1 | |
| **sum given** | **15** | **49** | **3** | |
| **root's reserve** | **1** | **15** | **5** | restarts that overlap, one more program, `run` raised |
| a `run` program, default | 1 | 4 | 0 | `Lua`, `check`, most things |

**They add up** because shares are cut from the parent: the sum cannot exceed the table, and root asserts it
at boot with the read form (a boot fails loudly if a number is wrong, in the report build too).

**Every driver can restart while a hostile program holds all it may.** The hostile program is inside the
shell's budget. It can hold 1 domain, 4 threads, 0 DMA, twice: 2 of the shell's 3 domains and 8 of its 12
threads. It cannot reach `usbroot`'s, `netroot`'s or the reserve: those are other parents' counts. A restart
destroys the old budget (its counts go back to its supervisor) and splits a new one, so it needs only what it
gave back. *Assumption to check in step 3:* restarts end first, then create; if a supervisor creates the new
program before the old one has ended it needs one domain more, which the reserve cannot give it (cut from
root's), so that supervisor's budget would need +1. (`design-restart.md` did not settle it for me.)

**Honest programs that hit it.**
- *Lua, a check:* one domain, one thread. No limit seen.
- *A pipeline of three:* needs 3 domains; the shell has 3 with itself. The **domain table** wall, as today (L5, L6).
- *A program with 50 threads:* default 4; `NO_MEMORY` (the POSIX layer's mapping not read). With `run --threads`
  up to the shell's 12. **50 cannot be had** next to an OS using about 49 of 64: only L4 gives it.

## 5. Teardown, races, who pays

- **Teardown.** `DESTROY` already ends domains, stops threads and destroys objects of the subtree, deepest
  first, and the budget goes when `left == total`. Counts follow the same order; the new assertion says a
  destroyed budget has all its counts. A slot is back when the thread or domain *ended*, not when its
  object is freed, so a stale thread capability costs nothing.
- **Cores.** Thread, domain and DMA creation and ends hold the world lock exclusively; `SPLIT`, `CREATE` and
  `LIMITS` hold it shared. A count changes only under the budget's lock, as `left` does. `take` refuses a
  `dying` budget under that lock, so a charge cannot slip past `DESTROY`. Two cores splitting the last count
  from one parent: one wins (a loom model, section 6).
- **A payer destroyed, its thread in another domain.** A thread made in domain E with A's budget is paid by A.
  `DESTROY` of A stops it (existing step), `retire_thread` gives A's count back (A's budget is held by the
  thread's reference until then). E is not harmed beyond losing a thread, as today.
- **A capability to another domain.** The payer stays the creator, as for pages (a chunk's owner never
  changes). A holder can keep a payer's *object* alive but not a slot: threads and domains end with their
  payer, and `DESTROY` ends DMA spaces.
- **Pushing cost onto another.** Only through a budget the other handed over with `SPEND`: the authority to
  spend its pages is the authority to spend its counts. `LIMITS(set)` moves only between a budget and its parent.

## 6. Tests

Host (existing fake machine): counts charged and returned on every failure path of `create_charged_with`,
`domain_create`, `thread_create` (refused at the count, then allowed after an exit) and `dma_create`; a
child's share cut from the parent and back on `DESTROY`; siblings untouched; `LIMITS` refusals; the
assertion; `Objects::split` property test that the sum of `left + children's total` is constant. **Miri:**
`object.rs` tests run under it with `cfg!(miri)` sizes. **Loom:** `loom_tests.rs` already models budgets
(`SPLIT`, `DESTROY` at `:2261`, `:2426`): add two, (1) two cores split the last count, one wins, (2) a split
or charge races `DESTROY`: the counts equal at the end.

Boots, **at most two**, on the GitHub runners: (1) `x86-full-*`: a hostile `run` program takes every thread,
domain and DMA space it can; meanwhile `usbdisk` (or the network driver) is killed with the existing fault
option and must come back and serve; `off`, `copy` and the files still work; what the program got equals its
share. This is the test `design-posix.md` 9 says is missing. (2) the same on `arm-full`, shorter.

## 7. Steps

| # | What | Lines | Risk | Proves |
|---|---|---|---|---|
| 1 | Counts in `Object::Budget`; charge and return for threads, domains, DMA; split moves; destroy returns; boot `spawn` charges root; **default share is "all of the parent's" behind one constant**, so nothing changes yet | about 120 kernel, 250 test | medium: every budget is touched; `Entry` size against the chunk's compile-time assert (`PER_CHUNK` may fall from 48 to 44, a few percent more chunk pages) | counts return to the table size after every path, on the host and Miri |
| 2 | `LIMITS` call, feature bit, `rt` wrapper, ABI docs, loom models | about 50 kernel, 100 test | low | the call; races |
| 3 | In `report`: peak use a budget; read the real thread counts at boot. Then root's numbers, `usbroot` and others, the boot assertion | about 60 user | medium: a number too small stops a driver | the table in section 4, measured, not estimated |
| 4 | Flip the default to 1/4/0; the shell's message when a `run` is refused (it says which limit); `run --threads` optional | about 40 user | low | what honest programs see |
| 5 | The two boots | test config | low | the hostile program and the restart |

Steps 1 to 4: one change, four commits; step 4 changes behaviour. Merge only with the boots.

## 8. Is it worth it, or should L4 start now?

**The cheap form is worth it.** About 170 privileged lines against thousands for L4 (thread records, queues
and timers by tree, masks gone, loom models rewritten); L5 and L6 wait on the locking pause. It closes the
hole the threat model's first sentence denies, for `run` and for DMA spaces. It undoes nothing at L4: the
counts become the quota; only root's sum rule goes.

**What it does not do:** it does not raise 16 domains or 64 threads. Pipelines of 3 and a 50-thread program
stay out until L4 and L5. If the owner wants those, L4's first stages (thread records in objects, removing
`assert!(MAX_THREADS <= 64)`) are the way, and per-budget counts would be needed *then* too, because a table
without a limit lets a program use all memory for threads. So the order is: this first, then L4.

## 9. Owner's questions, and what is not verified

1. `LIMITS` in ABI 6.0, with the new default for programs built before (4 threads, not 64)?
2. Default 1/4/0 for a `run` program? 3. Root's reserve (1, 15, 5): keep, or give `run` more?
Not verified: thread counts per program (estimates); whether restarts end before they create; `Entry` and
chunk size with 16 more bytes in `Budget`; how the POSIX layer reports `NO_MEMORY`; that only root and the
drivers hold `DeviceControl` in `full`; no code was built or run.
