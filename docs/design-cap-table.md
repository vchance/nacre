# The 32-place capability table and the 18 boot images

Status: **the recommended build order (section 5) was approved by the owner on 2026-12-27**, with 64 places,
24 images and ABI 4.5; written against master `41f80bc`. Of the build order in section 5, steps 1 to 5 are built (ABI 4.5; steps 3 to 5 on 2026-12-27, "As built" below). Question 5 of section 6 is open. It adds to `docs/limits.md`
section 5 and does not replace it.

Marks used: **code** was read in this tree; **doc** is what another document or the test script records;
**estimate** was derived here and not measured. Nothing here was built, booted or measured.

**As built (steps 3 to 5).** Sections 1 to 4 describe the tables of 32 that were. Where the code differed
from the text:

- The fuzzer program needed more than to follow `SLOTS`. Picking among 64 places named what it holds half as
  often, and what the library handed out filled its budget, so `REVOKE`, `MAP` and `DELETE` succeeded less often.
  It now reserves places 16 to 47 from the library and picks mostly among the lowest and highest 16 and the
  budget's. Over eight seeds each, the calls succeed about as often as before.
- More core tests took the budget to be the last place than 4.2 names: `dma.rs`, `large.rs`, `mapping.rs`,
  `faults.rs`, `slots.rs` and `revoke.rs`. The system-call fuzz target now reaches the highest places too.
- Kernel static data grew by 34 to 36 KiB (release builds, Arm and x86), as estimated.
- Root's first stack: 10 120 bytes at the deepest, of 16 384 (7 608 before).
- Fewest places free: root 1 to 33, `usbroot` 1 to 33, `netroot` 6 to 38, the shell 1 to 33. `crash` would fit in
  `full` again; the program lists are unchanged.

## 1. In short

A program's capability table has 32 places (`abi::SLOTS`). The root task is told of at most 18 boot images
(`abi::boot::MAX_IMAGES`). `full` uses all 18 (17 programs and the `options` text; **code**,
`kernel/src/kmain.rs`). Root and the USB supervisor each get down to **1** free place (**doc**). So the next
program does not fit the image list, and there is almost no room for a further capability in either supervisor.

**Why there is a limit.** Each domain's table is a fixed array in the kernel's own memory, and so is the tree that
records which capability came from which. Several kernel operations visit every place of every table while all
other calls wait. The size bounds that wait. The image limit follows: each image takes one of root's places.

**Is there a design for a growing table?** Yes: `docs/limits.md` section 5. It is a proposal, not built, and
`limits.md` puts it after a locking stage that is paused.

**Recommended:** raise the table to **64**, keeping the budget in place 31, and raise the image list to 24. No
locking stage is needed. Keep the growing table as the goal.

## 2. Today

### 2.1 Where 32 and 18 are built in (**code**)

| Where | What |
|---|---|
| `abi/src/lib.rs:31-33` | `SLOTS = 32`; `BUDGET_SLOT = SLOTS - 1` |
| `core/src/cap.rs:158-163` | A table is `[Option<Capability>; SLOTS]` and a `u64` of places being deleted; at most 64 |
| `core/src/ipc.rs:115` | A receive window must end at or below `SLOTS` |
| `core/src/scheduler.rs:119`, `:380` | The kernel's `BUDGET_SLOT` is the last place, and matches `abi` |
| `core/src/scheduler.rs:574-585` | `TABLE_PLACES = 16 × SLOTS`; a location is `domain × SLOTS + place`; `PLACES` adds 16 domain handlers, 64 thread handlers and 1 024 pager places: **1 616** |
| `core/src/tree.rs:29-48`, `scheduler.rs:941-942` | Tree nodes and handler rings name locations with `u16` |
| `core/src/scheduler.rs:3453` | A new program is given fewer than `BUDGET_SLOT` capabilities, in places 0 up |
| `core/src/scheduler/dma.rs:576` | An array of `SLOTS` entries on the kernel stack |
| `core/src/scheduler.rs:2146` | `free_slots` answers one `u64` |
| `user/src/slots.rs:29-38` | The library's free list is one `u64`; at most 64 |
| `user/src/boot.rs:15-18`, `:44` | Fixed arrays of `MAX_IMAGES`; "given up" is a `u32`, so at most 32 |
| `user/src/bin/shell.rs:53` | An array of `MAX_IMAGES` names |
| `user/src/bin/root.rs:173`, `:885` | Arrays of `SLOTS` and `SLOTS - 1` |
| `kernel/src/kmain.rs` (`start_root`) | Places 0 to 4 are fixed; images follow from 5 |
| `fuzz/fuzz_targets/syscall.rs:341-425`, `user/src/bin/heap.rs:125`, `netcheck.rs:338` | Tests sized by `SLOTS` |

No place number is taken with a mask such as `& 31`; none was found. The message format gives a place **16 bits**
(`Window::base`, the slots word, `NO_SLOT = 0xffff`).

With `SLOTS = 32`, images end at place `4 + N`. Because of `scheduler.rs:3453`, at most **25** entries fit before
place 31 without a kernel change, whatever `MAX_IMAGES` says.

### 2.2 Who is near the limit

| Program | Fewest free | Source |
|---|---|---|
| `root` | **1** | **doc**: `design-one-kernel.md` 10.4, "measured"; held by `scripts/test-matrix.py` (`FULL_PLACES`) |
| `usbroot` | **1** | **doc**: 10.4, with an empty card reader, a keyboard and the adapter; `USBREAD_PLACES = 1` |
| `netroot` | 6 | **doc**: 10.4 |
| `shell`, as root sees it: root's places beside the shell | 12 | **doc**: `SHELL_FREE` |

At its start root holds 5 boot places, 18 images and the budget: 24 of 32 (**code**). It forgets the images of the
drivers it will not use, and starts programs, each of which takes four places for a moment (**doc**, 4.1).

A claim in the request for this note needs one correction. "The next program does not fit" is certain for the
**image list**. For root's **places** it would take the last one (1 to 0), which fits only if nothing else is
added.

A `log` entry in the same list is planned. It is not on master.

## 3. `limits.md` section 5 against the code

| It says | Now (**code**) | Updated design |
|---|---|---|
| A slot is about 64 bytes with links (*estimate*) | A capability alone is 40 bytes (**estimate** from its fields). Since mapping records, each tree node also heads two rings of mappings (`Global::heads`), which the section does not have | About 88 bytes a slot (**estimate**): capability 40, four links 32, two ring heads 16. A 4 KiB page then holds about 46 slots, not 64 |
| Tree nodes move into slots | Locations are also domain and thread fault handlers and 1 024 **pager places**, and handlers sit on per-endpoint rings (`ring_links`) | Those locations get their links in the domain, thread and region records that hold them |
| 16 million slots, no call changes | A message and a receive window name a place in 16 bits | **65 535 places at most** without an ABI change |
| `DELETE` today costs the number of children | Still so: up to **1 615** children (`PLACES` is 1 616). Older figures of 591 children or 592 places, from before the pager places, remain at `realtime.md:236`, `:238` and `:496`, `revocation.md:82`, `:146` and `:149`, and `limits.md:40` | Constant time, as the section says |
| Waits for locking stage 5, because teardown sweeps every table and `MAP_INTO` and fault searches scan every domain | The holder checks on `DELETE` became counts (`held_elsewhere`, `mapping.rs:630`). Sweeps remain in `make_dead`, `detach_ending` and the fault search (4.2) | See option C: a list of holders under the **world lock** would remove the sweeps without stage 5 (**estimate**, not proven) |
| Ends become stepped | Built for mappings and memory (L2). The first hold still visits every place of the ended table (`scheduler.rs:3770`), and a later one can remove all that is left | Both that hold and the step that removes the rest (`:3867-3874`) must be batched (4.2) |

`BUDGET_SLOT` stays 31, as the section says.

## 4. Three options

### 4.1 Option A: one object for all embedded programs

`build.rs` joins the programs, page aligned, behind a directory of name, offset and length. The kernel makes **one**
read-only memory object of it.

- **Starting a program** needs no kernel change. The parent loads from bytes it has mapped (`user/src/spawn.rs`
  copies them into new objects), so it takes a slice of the bundle. `Boot::image(name)` returns the slice. The
  kernel loads root from its own copy, as now.
- **The shell's `run`** today lists a program if root gave the shell its image (`shell.rs:218-220`). Keep that: make
  a **second bundle** with only what the shell may run. The shell is not given the system bundle.
- **Exposure.** A capability to a bundle reads every program in it. So `netroot` and `usbroot`, given the system
  bundle, can read all drivers. The images are built from public sources and grant nothing by themselves. Still, it
  is less than least privilege.
- **Giving up unused images** stops freeing anything. `Boot::forget` keeps marking the name as gone, so that the
  wrong driver is not started. Their memory stays (how much is not measured).
- **`options` and `log`** stay entries of their own: `options` is made at boot and given to `usbroot` alone, and
  `log` is live kernel pages.

**The middle form: a bundle for each supervisor, holding only its own images.** The kernel would build one for
`usbroot` (`xhci`, `usbkbd`, `usbdisk`, `usbread`), one for each network driver with `net`, one for the shell, and
one for the rest of root's. Each holder reads what it reads today, which answers the exposure point. The cost:
root holds about four or five objects instead of one, `net` is held in memory once for each driver, and the
kernel's build must know which program goes where, which `root.rs` decides today. `usbroot` gains the same 3
places and `netroot` 1; root gains about 10 (**estimate**). It is the better form of A if A is wanted. It is still
not recommended first, for the same reason: it helps places for images only.

| | |
|---|---|
| ABI | The boot information gains an offset per entry and a new magic number. `MAX_IMAGES` then limits only the directory, which one page holds about 100 of |
| Places gained (**estimate**) | `root` about 12 at its fewest; `usbroot` 3; `netroot` 1. Other capabilities are not helped |
| Security | As above |
| Real time | None |
| Size | `kernel/build.rs`, `kmain.rs`, `abi`, `user/src/boot.rs`, `root.rs` and its supervisors, `shell.rs`. About 8 files; `core/` untouched |
| Tests | The directory's parser (host tests, moved to a crate that has them); every boot that starts a program; the shell's `run` list; the places lines |

### 4.2 Option B: a larger table with a fixed bound

**Can it be done without locking stages 4 and 5? Yes, as far as reading the code shows.** Every sweep below runs
with the world lock held exclusively, or on the caller's own table under its lock. No lock's correctness depends on
the number 32. In the kernel a larger table makes the holds longer; programs and tests also depend on the number
(below). It has not been built or tested.

Every operation that visits tables (**code**; counts are **estimates**; 16 domains, 64 threads). They are upper
bounds except where the row or the text below says otherwise:

| Operation | Lock | 32 | 64 | 128 | 256 |
|---|---|---|---|---|---|
| Look up, insert, check free | own table | 1 | 1 | 1 | 1 |
| `make_dead`: each object destroyed, places read (`teardown.rs:654`) | world | 512 | 1 024 | 2 048 | 4 096 |
| `DELETE` of one capability: children relinked (`tree.rs`); since K2 of docs/plan-more-programs.md 128 a hold at any size | world | 1 615 | 2 127 | 3 151 | 5 199 |
| A domain's end: relinks for all its places, in one of two holds (below) | world | 52 000 | 136 000 | 403 000 | 1 330 000 |
| `detach_ending`: places read for DMA holders (`dma.rs:576-600`) | world | 544 | 1 088 | 2 176 | 4 352 |
| Fault search: one search (`hopeful`), at worst | world | 0.56 M | 1.1 M | 2.2 M | 4.5 M |
| Fault search: one hold, a bad case, **not an upper bound** | world | 13 M | 26 M | 52 M | 104 M |
| `DELETE` of an endpoint or notification with waiting threads: places read, per waiting thread (`mapping.rs:805-825`) | world | 64 | 128 | 256 | 512 |
| Last thread of a domain faulting (`faults.rs:207`), **on the shared fault path** | memory, own table | 32 | 64 | 128 | 256 |
| `note_ports` (`devices.rs:473`) | world | 32 | 64 | 128 | 256 |
| `REVOKE`, finding a leaf: links followed | world | 1 616 | 2 128 | 3 152 | 5 200 |

Taking every table for the exclusive lock costs 16 lock takes at any size.

**A domain's end has two unbounded holds, not one.** The first hold marks every place and removes what nothing
blocks (`scheduler.rs:3770-3788`). The rest go in `free_domain_step`, whose loop goes on to the last place in one
hold (`:3867-3874`): `delete_within` asks the allowance only while something still blocks
(`mapping.rs:692-718`), and `delete_finish`, which relinks the children, spends none.

**The fault search repeats** (`faults.rs:590-720`). One search passes over the faulted threads until nothing
changes. A pass adds something only when another domain has gained a free thread, so there are at most about 17
passes of 64 threads over 16 tables. But `settle` searches again after each thread it finds lost, in the same hold,
and delivering that thread again can search once or twice more (`raise`, `deliver`). The bad case above assumes
about 49 lost threads behind a chain of 15 domains and **one** search for each. It was not constructed or run. With
three searches for each of 64 threads and no allowance for threads already dealt with, the loose ceiling is about
107 M at 32 and 214 M at 64. `realtime.md` section 7 counted one search, and now says so.

**It can be bounded first, and cheaply.** No table changes during one search. So the search can read the tables
once, noting for each of the at most 64 objects waited on which domains can answer it (a 16-bit mask), and then run
its passes on the masks. One search then reads 512 places at 32 and 1 024 at 64 instead of 0.56 M and 1.1 M, and
the ceiling of a hold falls to about 0.1 M and 0.2 M places plus mask checks (**estimate**). This is a change inside
`faults.rs`, about 50 lines and a test that counts (**estimate**). Cutting `settle` into several holds would be much
larger, since it runs before the lock is let go, and is not proposed.

**Memory.** Static, in the kernel image, charged to nobody: table 40, tree node and index 12, ring heads 16, about
68 bytes a place (**estimate**). For 16 domains: 34 KiB at 32, 68 at 64, 136 at 128, 272 at 256. The `u16` node
numbers allow about 4 000 places.

**Real time.** `realtime.md` section 7 bounds holds by counts and says no worst-case time has been measured on
hardware. Admission assumes a longest hold of 100 µs (`DEFAULT_HOLD_NS`, **code**), and section 8 says that does
**not** cover the holds marked "remains", the fault search and the relinking among them. A larger table makes those
two longer. So both are cut before the size is raised (section 5, steps 1 and 2).

**What changes besides the constant.** `BUDGET_SLOT` becomes 31 by itself, no longer `SLOTS - 1`, in `abi` and
`core`. Places above 31 are then ordinary. The library hands out places from the top, so it uses the new ones first.
At 64 the two `u64`s still fit; above 64 `cap::Table`, `free_slots` and `user/src/slots.rs` need several words, and
the library's one-word compare-and-swap for a run of places must be redesigned. **So 64 is the cheap step.**

Also depending on 32:

- **The fuzzer program** (`user/src/bin/fuzzer.rs`) picks places with `% 32` (`:155`, `:181`, `:187`, `:239`) and
  tracks its own objects in `u32` masks (`:212-214`, `:265-273`, `:349`, `:361`). The library takes places from
  the top, so at 64 the fuzzer would still pass while tracking almost nothing it made. It must change with the size,
  and its answered counts must not fall.
- **Core tests that take the budget to be the last place:** `tests/scheduler.rs:501`, `:533`, `:1434`, `:1538`
  (a "full" table would no longer be full) and `tests/revoke.rs:291` (`SLOTS - 1`). `scheduler.rs:106` would still
  pass, since the kernel's spawn check stays at `BUDGET_SLOT`; its comment would be wrong. `dma.rs:71` and
  `large.rs:342` search below the budget and would pass without using places above 31. The harness
  (`harness.rs:627-635`) takes the lowest free place, so random tests would rarely reach above 31.
- **Root's stack.** `root.rs:173` and `:885` build arrays of `Give` (32 bytes) sized by `SLOTS`: about 1 KiB more
  each. Root's own stack was 16 KiB and is 24 KiB since 2027-01-01 (`ROOT_STACK_PAGES`); 7 480 bytes was the deepest measured then (**doc**,
  `design-one-kernel.md` 10.4), and the boots of the matrix say what it is now (`root: stack:`, at most three quarters). With both live it would be about 9.5 KiB (**estimate**). Measure it again.

**The version.** `abi/CHANGELOG.md` says a change in the meaning of an argument, result or status is a major
version, and a new call or feature bit a minor one. It does not name a larger constant. Read strictly, a place from
32 to 63 changes from refused to accepted, a change of meaning. No correct program depends on the refusal. A
program built for 64 takes place 63 first and would fail on a kernel of 32, and a minor version makes it end at
once with the reason (`user::check_version`). **Recommend 4.5**, stated in the changelog as a reading of the rule.
Raising `MAX_IMAGES` alone changed no version last time.

| | |
|---|---|
| ABI | `SLOTS = 64`, `BUDGET_SLOT = 31`. Places 32 to 63, refused today, become valid. Old programs: their receive windows stay valid (`ipc.rs:115`), and their library treats places 32 up as taken (`slots.rs:42-58`). `Boot::read` refuses a list longer than the `MAX_IMAGES` it was built with (`boot.rs:58`). Version: see below |
| Places gained | **32** for `root`, `usbroot`, `netroot` and every program |
| Images | 18 can go to 25 with no change to how root is started; recommend 24 |
| Security | No new authority. A program can hold twice the capabilities; kernel memory for them is fixed already |
| Real time | As the table, with build steps 1 and 2 first |
| Size | `abi` and its `CHANGELOG`; `core` (`scheduler.rs`, `faults.rs`, five or so test files); `user` (`fuzzer.rs`, `root.rs`); the test script's places lines; `realtime.md`. `user/src/slots.rs` needs no change at 64. About 15 files (**estimate**) |
| Tests | Host tests and the system-call fuzzer at 64; the fuzzer program's coverage compared before and after; a test that ends a domain with a full table and long derivation chains, counting holds in both loops; one that counts places read by the fault search; the loom models (`PLACES` goes from 144 to 272 there; run time **not known**); Miri; the matrix's places lines; a boot |

### 4.3 Option C: the growing table

As `limits.md` section 5 with the corrections of section 3 above.

**Prerequisites.**

1. Every object knows its own capabilities (a list), so that `make_dead`, `detach_ending` and the fault search do
   not sweep tables. `limits.md` gets this from locking stage 5 (holders). Built under the world lock instead, as
   the mapping rings were, it needs no paused stage (**estimate**: the calls that make capabilities in shared mode,
   `ALLOCATE`, `CREATE`, `SPLIT`, `RANGE_CREATE` and `RANGE_DERIVE` (`shared.rs:371-400`), make only a new
   object's first one; this must be proven).
2. Tree links in the slots, and links for handler and pager locations in their records.
3. Locations that are not `domain × 32 + place`: wider numbers in the tree and rings.
4. Table pages charged to the budget, freed with the domain; `RECEIVE`'s window checked against the table's size.
5. A domain's end and `REVOKE` stepped over any number.

**Build order.** C1 the per-object list, sweeps removed, table still 32 or 64. C2 links into the slots. C3 wider
location numbers. C4 table pages and growth. C5 stepped end. C6 the user library's free list.

| | |
|---|---|
| ABI | Places up to 65 535; `SLOTS` stops being a program's limit; budget errors where `OCCUPIED` or `INVALID` were |
| Places gained | All a budget pays for |
| Security | A program can fill its own budget with table pages. Every walk over them must be stepped, or one program delays all |
| Real time | Better than today once built: no sweep grows with tables |
| Size | Most of `core/` (cap, tree, scheduler, teardown, revoke, mapping, DMA, faults), `abi`, `user`, every bound test |
| Tests | As `limits.md` section 8: models under random operations, small leaves in the fuzzer and `check_waits`, loom for growth against delivery, the matrix with thousands of capabilities |

It does not remove the other fixed numbers (16 domains, 64 threads).

## 5. Recommendation and build order

**B at 64 now; C stays the plan; A only if it is wanted for its own sake.** B is the small change that helps both
full supervisors. A leaves `usbroot`, at 1 free, with only 3 more.

1. Batch **both** loops at a domain's end. The first hold still marks every place as being deleted, so that none
   can be used; only the removal is spread over holds. Worth having at 32. Test it. **Done:** 16 capabilities and
   128 children a hold, `DROP_STEP`.
2. Make each fault search read the tables once. Worth having at 32. Test it.
3. `BUDGET_SLOT` fixed at 31, apart from `SLOTS`. No behaviour change.
4. Make the fuzzer program and the tests of 4.2 follow `SLOTS` and `BUDGET_SLOT` separately.
5. `SLOTS = 64`, the version, `MAX_IMAGES = 24`. Check that the fuzzer's coverage did not fall, measure root's
   stack and the places again, and update `realtime.md` section 7, its stale figures included.
6. When more than 64 places or 25 images are wanted: start C at C1, not another constant.

## 6. Questions for the owner

| | Question | Recommended answer |
|---|---|---|
| 1 | A, B or C now? | **B at 64** |
| 2 | 64 or more? | **64.** More needs multi-word bitmaps and doubles the holds again |
| 3 | Accept longer holds that have not been timed on hardware? The 100 µs admission allowance does **not** cover these holds (`realtime.md` section 8 excludes those marked "remains"). In a bad case the fault search alone reads about 13 M places in one hold today and 26 M at 64 (**estimate**) | **Yes, only with steps 1 and 2 first**, which lower both holds below today's (**estimate**). Time the longest holds on the laptop when a run is next approved |
| 4 | Raise `MAX_IMAGES` with it? | **Yes, to 24** |
| 5 | May the per-object list of C1 be built under the world lock while locking is paused? | **Yes, but not now**: when C is started |

## 7. Not verified

- No size, count or gain marked **estimate** was measured. The counts in 4.2 come from reading the code. Some
  cannot all happen at once, and the bad case of a fault search hold is not a bound and was not constructed.
- That no path besides those listed depends on the table's size: found by searching for `SLOTS`, `PLACES` and table
  scans.
- Kernel stack use at 64 (stacks are 64 KiB, **code**; the DMA array grows to about 1 KiB, **estimate**).
