# Limits for each program, with the fixed tables left as they are

Status: built on `program-limits` (ABI 6.0, after `write-capability`): counts, `LIMITS` (69), root's shares in
`root.rs` (`SHARES`, with compile-time checks that they fit the tables and leave a reserve). The thread numbers
in section 4 are estimates until the boot's `slots:` lines are in. The owner approved "each program gets its own
limits" and "build the limits into 6.0": the interface change is one added call (section 3).

## 1. What a program with a budget can use up

Read from the code. "Charged" means: a budget's pages or counts go down and come back.

| Table or pool | Size | How a program takes one | Charged now? | When empty |
|---|---|---|---|---|
| Domain slots (`MAX_DOMAINS`, `scheduler.rs:100`) | 16 | `DOMAIN_CREATE` (`:4398`) with a budget it can spend | One page (root table), nothing for the slot | No program starts, no driver restarts. `full` uses 13 |
| Thread slots (`MAX_THREADS`, `:109`) | 64 | `THREAD_CREATE` (`:4546`); `create_charged(budget, 0, ..)`: no pages. The capability may be deleted at once and the thread lives on, so **one capability place is enough for 64 threads** | No | As above; also no new thread for anyone |
| DMA spaces (`abi::dma::SPACES`) | 8 | `DMA_CREATE` (`dma.rs:273`) takes **only a budget**: no device authority. Not named in the briefing | Pages (`Space::cost`), no count | Every driver that needs a space (xhci, nvme, network) fails to start. **A worse hole than the threads: 8, not 64, and no capability places needed** |
| Endpoint, notification, reply slots | 1,024 each (`:831`) | `CREATE` (`shared.rs:302`). Only a capability keeps one alive, so a domain holds at most 64 | Share of a chunk (1 page per 48 objects) | `NO_MEMORY` for all. Reachable only with 16 domains' tables, so the domain limit below bounds it |
| Object chunks; capability tree places (`PLACES`) | 1 page per 48 objects; 2,128 places in fixed shares a domain | any object | **Yes**, pages (`new_chunk`); places not shared | that budget only |
| Pager places, regions | 1,024; 128 attached and 64 regions a domain | `REGION_*` | Per domain | Bounded by domains: 2 domains, 256 of 1,024 |
| Device objects, interrupt lines, ports, PCI functions | 32 (`DEVICE_SLOTS`) | need `DeviceControl` (`devices.rs:217`, `pci_claim` `dma.rs:151`); the object sits in a kernel chunk | No, and **not reachable by a `run` program**, which is given the console and a budget | Authority-bound, not budget-bound |
| Timers, wait links, run-queue entries, `u64` thread masks | by thread slot | by thread | via threads | Bounded by threads |
| TLB tags (domain + 1), shootdown sets, `kept` records | by domain slot | by domain | via domains | Bounded by domains |
| Mapping records, page tables, page lists, regions' records | kernel memory | `MAP`, `ALLOCATE` | **Yes**, pages (L1, L2) | that budget only |
| Admission (CPU share) | per core ledger | `CONTEXT_SET` | **Yes, already per domain**: a new domain's share is 0, a share is cut from the giver's own and comes back when the domain ends (`DOMAIN_CEILING`) | the domain's share only. This is the precedent for what follows |
| The log (`klog` ring); "transactions" (user space only) | fixed bytes | any `WRITE`; each domain end prints | No | Wraps: a flood hides earlier lines. Evidence, not function. Left alone |

So three pools need a count of their own: **domains, threads, DMA spaces**. The rest is bounded through them
or by authority. Endpoints, notifications and replies are bounded by 64 places a domain times the domains a
program may hold; that stops being true when capability spaces grow (L6), and L4 removes the pools then.

## 2. The mechanism

**Counts in the budget, charged at creation, given back at the end, a child's share cut from its parent's as
pages are.** `Object::Budget` gets `slots_left` and `slots_total`: one `u32` each, three 8-bit lanes (domains,
threads, DMA) and a flag in `slots_total` that its counts were cut from the parent's (built, step 1). They change under the budget's lock, as `left` and `total` do.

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

**Without any change a program sees: not for the exact form.** With none, a split-off budget can only
get a share by a rule from its pages. That cannot be right for a 512-page `run` program (1 domain, 4
threads, no DMA) and for `usbroot` (6,144 pages, 5 domains, perhaps 15 threads) at once; pages are not slots
(C above). A rule by depth (the boot budget's children unlimited, deeper ones 1/4/0) fails the trusted depth-2
drivers (`xhci` needs a DMA space).

**The smallest change: one new call, `call::LIMITS` (69), additive.**

```
LIMITS(budget, set, domains, threads, dma) -> [left, total]   (each a word of three counts, a byte each)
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
less. It decides what `run` programs may do. **Only kernels with the shell apply it** (`set_default_share` in
`kmain.rs`); the others copy the parent's counts, as the tests need. A share root cannot set stops its boot.

## 4. The numbers (full: 16 domains, 64 threads, 8 DMA spaces)

Domains are counted from the code (design-one-kernel 306: 13 of 16, of which `usbroot` has `xhci`,
`usbkbd`, `usbdisk`, `usbread`). **Threads are estimates**: each domain's first, plus the `thread_create`
calls in the code (console 1, shell 1 and a transient one in `waiting.rs`, `usbdisk` 1, `files` up to 2,
`rt` recovery 1 when used); **a boot that prints the real numbers is owed** (step 3). A program's domain
and threads are charged to the budget it runs on, so a supervisor's budget covers itself and its children.

| Budget | Domains | Threads | DMA | Why |
|---|---|---|---|---|
| root, own use | 1 | 3 | 0 | boot domain and thread, a supervisor thread or two |
| console | 1 | 3 | 0 | |
| shell, with USB (itself, 2 programs, the TLS helper) | 4 | 16 | 0 | itself 4; `run` programs 4 each (the limit is 2) |
| shell, without USB (itself, 8 programs) | 9 | 35 | 0 | the 8 programs the shell always allowed |
| block (disk driver) | 1 | 3 | 1 | |
| files | 1 | 4 | 0 | measured peak 1 |
| netroot (itself, driver, net) | 3 | 10 | 1 | measured peak 1 each |
| usbroot (itself, xhci, usbkbd, usbdisk, usbread) | 5 | 20 | 1 | |
| **sum given** | **16** | **59 / 58** | **3** | with USB / without (no `usbroot`: 16 / 62 domains, threads) |
| **root's reserve** | **0** | **4** | **1** | one restart of `files` or a disk driver; none for domains (the old budget goes first) |
| a `run` program, default | 1 | 4 | 0 | `Lua`, `check`, most things |

**They add up** because shares are cut from the parent; `root.rs` also checks the sums when it is built (both shells).

**Every driver can restart while a hostile program holds all it may.** The hostile program is inside the
shell's budget. It can hold 1 domain, 4 threads, 0 DMA, twice with USB: 2 of the shell's 4 domains and 8 of its 16
threads. It cannot reach `usbroot`'s, `netroot`'s or the reserve: those are other parents' counts. A restart
destroys the old budget (its counts go back to its supervisor) and splits a new one, so it needs only what it
gave back. **Checked in the code:** `supervise_storage` (`reap_driver`, `reap_files_instance`), `netsup`
(`reap_net`, `reap_vnet`) and `usbsupervise` (`reap`) all end and `destroy` the old budget first. Block and
`files` restart from root's own pool, the network from `netroot`'s, xhci and the stick from `usbroot`'s.
Without USB the shell's 8 programs leave no room for `fetch https://` (its helper is a ninth domain): refused cleanly.
**Honest programs that hit it.**
- *Lua, a check:* one domain, one thread. No limit seen.
- *A pipeline of three:* needs 3 domains; the shell has 4 with USB, 9 without. The **domain table** wall, as today (L5, L6).
- *A program with 50 threads:* default 4, then `NO_MEMORY`; `posix/` has no `pthread_create` yet (stage 6), so
  nothing maps it. No `run`-able program in `user/` uses more than 4 (`scale`, `donation`, `threads` are tests
  started by root). **50 cannot be had** next to an OS using about 49 of 64: only L4 gives it.
- *How `run` could give more, no kernel change:* `run --threads N` (and `--domains M`) makes the shell call
  `LIMITS(set)` on the new budget before `spawn`, from its own 12 and 3; refused with `NO_MEMORY` if the shell
  has less left, which it prints. Not built.

## 5. Teardown, races, who pays

- **Teardown.** `DESTROY` already ends domains, stops threads and destroys objects of the subtree, deepest
  first, and the budget goes when `left == total`. Counts follow the same order; the new assertion says a
  destroyed budget has all its counts. A slot is back when the thread or domain *ended*, not when its
  object is freed, so a stale thread capability costs nothing.
- **Cores.** Thread, domain and DMA creation and ends hold the world lock exclusively; `SPLIT` and `CREATE` hold it shared, `LIMITS`
  exclusive (`set_slots` takes no budget lock). A count changes only under the budget's lock, as `left` does. `take` refuses a
  `dying` budget under that lock, so a charge cannot slip past `DESTROY`. Two cores splitting the last count
  from one parent: one wins (a loom model, section 6). Root gives out at most 59 of the 64 threads; threads no budget pays
  for (a domain's helper that frees it, a thread that let its budget go) share the rest.
- **A budget split again and again.** Each split cuts from its own parent, so `left + children's total` is
  the same at every level: a chain of 16 cannot hold more than the first had. Tested (nested).
- **A thread outlives its owner.** A thread made in domain E with A's budget is paid by A. If A's program ends
  but its budget stays, the slot stays A's (A's holder can still `DESTROY`); `DESTROY` of A stops the thread,
  and the count goes back before A's budget does (`retire_thread`, `release_payer`).
- **A capability to a domain given away** (`DOMAIN_GIVE`). The payer stays the creator, as for pages. The
  receiver's threads in it are charged to the receiver's own budget, not the giver's.
- **Endpoints without a place.** Yes: a thread's fault handler (1) and a region's pager binding (128 a
  domain) hold one with no table place. A queued message holds none (`ipc::Transfer` is a slot and an id in
  the sender's table). A blocked caller's reply object is one per thread. All per domain and thread, so at most
  (64 + 128 + 1) a domain + 1 a thread: about 200 with the default share, 400 for both `run` programs, of
  1,024. **Not counted in step 1**; count them if the default domains exceed 1 or a boot shows the OS
  using over 500.
- **Pushing cost onto another.** Only through a budget the other handed over with `SPEND`: the authority to
  spend its pages is the authority to spend its counts. `LIMITS(set)` moves only between a budget and its parent.

## 6. Tests

Host (`core/src/tests/program_limits.rs`, built with step 1): charge and return for domains, threads and DMA;
copy and cut shares; a share given back on `DESTROY`; the refusal at the count; `LIMITS` refusals come with
step 2. **Miri** runs the host tests of `core`. **Loom** (`loom_tests.rs`), built: two cores take the last thread, one
wins; a split and a `LIMITS` race a `DESTROY` and one another (also on the parent); counts equal at the end.

Boots, **at most two**, on the GitHub runners: (1) `x86-full-*`: a hostile `run` program takes every thread,
domain and DMA space it can; meanwhile `usbdisk` (or the network driver) is killed with the existing fault
option and must come back and serve; `off`, `copy` and the files still work; what the program got equals its
share. This is the test `design-posix.md` 9 says is missing. (2) the same on `arm-full`, shorter.

## 7. Steps

| # | What | Lines | Risk | Proves |
|---|---|---|---|---|
| 1 | **Built on this branch.** Counts in `Object::Budget`; charge and return for threads, domains, DMA; split; destroy returns; boot `spawn` charges root; **a split budget gets a copy of its parent's counts and takes none** (`set_default_share(None)`), so nothing changes yet | about 190 kernel, 200 test | medium: every budget is touched. `Entry` grew 72 to 80 bytes with two `u32`; with two `u64` the chunk was 4,248 bytes and the compile-time assert failed. `PER_CHUNK` stays 48 | counts return to the table size after every path |
| 2 | `LIMITS` call, feature bit, `rt` wrapper, ABI docs, loom models | about 50 kernel, 100 test | low | the call; races |
| 3 | In `report`: peak use a budget; read the real thread counts at boot. Then root's numbers, `usbroot` and others, the boot assertion | about 60 user | medium: a number too small stops a driver | the table in section 4, measured, not estimated |
| 4 | Flip the default to 1/4/0; the shell's message when a `run` is refused (it says which limit); `run --threads` optional | about 40 user | low | what honest programs see |
| 5 | The two boots, printing each budget's counts | test config | low | the hostile program and the restart |

## 8. Is it worth it, or should L4 start now?

**The cheap form is worth it.** About 190 privileged lines (step 1, built) against thousands for L4; L5 and L6
wait on the locking pause. It closes the hole the threat model's first sentence denies, for `run` and DMA
spaces, and undoes nothing at L4: the counts become the quota; only root's sum rule goes.

**What it does not do:** raise 16 domains or 64 threads. Pipelines of 3 and 50 threads wait for L4 and L5,
which also need per-budget counts, since a table without a limit lets a program use all memory for threads.
So: this first, then L4.

## 9. Owner's questions, and what is not verified
1. `LIMITS` in ABI 6.0, with the new default for programs built before (4 threads, not 64)?
2. Default 1/4/0 for a `run` program? 3. Root's reserve (0, 4, 1): keep, or give `run` more?
Checked: chunk assert; `PRINT` is 68, so `LIMITS` is 69; only root holds `DeviceControl`, and gives it
to drivers (`root.rs` 485, 2275, 2288, `supervise_storage` 236, `usbsave` 346), never to `run`.
Not verified: the new code has been compiled only by CI. (Real thread counts: section 10.)

## 10. Measured use (K0 of docs/plan-more-programs.md, 2027-01-01)

The `slots:` lines of the test kernels (`slots-report`), the most any boot said. Threads, domains and DMA spaces are from 17 boots
of the daily run of 2027-01-01 (`full-crash`, `full-save-crash` and others); endpoints, notifications, reply objects and pager places,
which the lines say since K0, from `x86-full-pearl-crash`, `x86-full-limits-restart` and `x86-full-std-files-lost`. The matrix now
prints this table at the end of a run that has such a kernel. A use is said when a domain next starts or ends.

| Program | Threads, of its share | Endpoints | Notifications | Replies |
|---|---|---|---|---|
| root | 1 of 64 | 8 | 3 | 0 |
| console | 2 of 3 | 0 | 3 | 2 |
| shell | 4 of 16 (its programs have budgets of their own) | 2 | 5 | 1 |
| block, nvme | 1 of 3 | 0 | 1 | 1 |
| files (the disk's, and a Pearl stick's) | 1 of 4 | 1 | 1 | 2 |
| store | 1 of 4 | 0 | 0 | 1 |
| netroot | 1 of 10 | 0 | 1 | 1 |
| vnet, usbnet, net | 1 of 3 | 0 | 1 | 2 |
| usbroot | 1 of 20 | 5 | 5 | 2 |
| xhci | 1 of 4 | 0 | 2 | 1 |
| usbkbd | 1 of 4 | 0 | 1 | 0 |
| usbdisk | 1 of 4 | 0 | 2 | 1 |
| usbread | 1 of 4 | 0 | 1 | 1 |
| `run` programs (`demo`, `check`) | 1 of 4 | 0 | 1 | 0 |

- **No program comes near 64 of a kind**, so the allowance of docs/plan-more-programs.md 2.4 refuses none of them. None of these boots
  attached a pager; the code has one attachment at a time in `files`' test client and in root's check.
- **The thread kept for freeing a domain is charged to nobody**, so a share needs no room for it.
- **Two sticks fit in 64 threads.** Shares of 2 for `xhci`, `usbkbd`, `usbdisk` and `usbread` make the sum 55 in place of 63, and a second
  stick adds 4: 59. Two Pearl sticks, whose file services keep 4, come to 63. (The shares are U2's to change.)
- These boots end and restart services; none was made to have a file service, a reader and a copy busy at once. By the code
  the drivers, the reader and the file service make no thread in normal work (`files.rs` makes one only as a test's client).
- Not measured: `desk` and `term` (no desktop kernel has the report), `igb`, `usbput`, `tls`, wasm programs.
