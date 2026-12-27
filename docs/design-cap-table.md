# The 32-place capability table and the 18 boot images

Status: **proposed**, 2026-12-27, against master `41f80bc`. Nothing here is built. It adds to `docs/limits.md`
section 5 and does not replace it.

Marks used: **code** was read in this tree; **doc** is what another document or the test script records;
**estimate** was derived here and not measured. Nothing here was built, booted or measured.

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

Work in progress on branch `shell-log`, not committed, adds a `log` entry to the same list and takes `crash` out of
`full`: still 18 of 18.

## 3. `limits.md` section 5 against the code

| It says | Now (**code**) | Updated design |
|---|---|---|
| A slot is about 64 bytes with links (*estimate*) | A capability alone is 40 bytes (**estimate** from its fields). Since mapping records, each tree node also heads two rings of mappings (`Global::heads`), which the section does not have | About 88 bytes a slot (**estimate**): capability 40, four links 32, two ring heads 16. A 4 KiB page then holds about 42 slots, not 64 |
| Tree nodes move into slots | Locations are also domain and thread fault handlers and 1 024 **pager places**, and handlers sit on per-endpoint rings (`ring_links`) | Those locations get their links in the domain, thread and region records that hold them |
| 16 million slots, no call changes | A message and a receive window name a place in 16 bits | **65 535 places at most** without an ABI change |
| `DELETE` today costs the number of children | Still so: up to `PLACES - 1` = **1 615**. `realtime.md` and `revocation.md` still say 591 and 592, from before the pager places | Constant time, as the section says |
| Waits for locking stage 5, because teardown sweeps every table and `MAP_INTO` and fault searches scan every domain | The holder checks on `DELETE` became counts (`held_elsewhere`, `mapping.rs:630`). Sweeps remain in `make_dead`, `detach_ending` and the fault search (4.2) | See option C: a list of holders under the **world lock** would remove the sweeps without stage 5 (**estimate**, not proven) |
| Ends become stepped | Built for mappings and memory (L2). The first hold still visits every place of the ended table (`scheduler.rs:3770`) | That hold must be stepped too once tables grow |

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
the number 32. A larger table makes the holds longer and nothing else. It has not been built or tested.

Every operation that visits tables (**code**; counts are upper bounds, **estimate**; 16 domains, 64 threads):

| Operation | Lock | 32 | 64 | 128 | 256 |
|---|---|---|---|---|---|
| Look up, insert, check free | own table | 1 | 1 | 1 | 1 |
| `make_dead`: each object destroyed, places read (`teardown.rs:654`) | world | 512 | 1 024 | 2 048 | 4 096 |
| `DELETE` of one capability: children relinked (`tree.rs`) | world | 1 615 | 2 127 | 3 151 | 5 199 |
| A domain's end, first hold: relinks for all its places (`scheduler.rs:3770`) | world | 52 000 | 136 000 | 403 000 | 1 330 000 |
| `detach_ending`: places read for DMA holders (`dma.rs:576-600`) | world | 544 | 1 088 | 2 176 | 4 352 |
| Fault search, only while a thread waits for a handler: places read at worst (`faults.rs:626`, `realtime.md` section 7) | world | 2.1 M | 4.2 M | 8.4 M | 16.8 M |
| `DELETE` of an endpoint or notification with waiting threads: places read, per waiting thread (`mapping.rs:805-825`) | world | 64 | 128 | 256 | 512 |
| Last thread of a domain faulting (`faults.rs:207`), **on the shared fault path** | memory, own table | 32 | 64 | 128 | 256 |
| `note_ports` (`devices.rs:473`) | world | 32 | 64 | 128 | 256 |
| `REVOKE`, finding a leaf: links followed | world | 1 616 | 2 128 | 3 152 | 5 200 |

Taking every table for the exclusive lock costs 16 lock takes at any size.

**Memory.** Static, in the kernel image, charged to nobody: table 40, tree node and index 12, ring heads 16, about
68 bytes a place (**estimate**). For 16 domains: 35 KiB at 32, 70 at 64, 139 at 128, 279 at 256. The `u16` node
numbers allow about 4 000 places.

**Real time.** `realtime.md` section 7 bounds holds by counts and says no worst-case time has been measured on
hardware. Admission assumes a longest hold of 100 µs (`DEFAULT_HOLD_NS`, **code**). Whether today's or a doubled
hold is within it is **not known**. The two rows to fix or watch are a domain's end, which should remove its
capabilities a batch a hold, as its mappings already go, and the fault search, already marked "remains".

**What changes besides the constant.** `BUDGET_SLOT` becomes 31 by itself, no longer `SLOTS - 1`, in `abi` and
`core`. Places above 31 are then ordinary. The library hands out places from the top, so it uses the new ones first.
At 64 the two `u64`s still fit; above 64 `cap::Table`, `free_slots` and `user/src/slots.rs` need several words, and
the library's one-word compare-and-swap for a run of places must be redesigned. **So 64 is the cheap step.**

| | |
|---|---|
| ABI | `SLOTS = 64`, `BUDGET_SLOT = 31`; a minor version. Places 32 to 63, refused today, become valid |
| Places gained | **32** for `root`, `usbroot`, `netroot` and every program |
| Images | 18 can go to 25 with no change to how root is started; recommend 24 |
| Security | No new authority. A program can hold twice the capabilities; kernel memory for them is fixed already |
| Real time | As the table; the first-hold fix should come with it |
| Size | `abi` (and `CHANGELOG`), `core` (`scheduler.rs`, a stepped removal), `user/src/slots.rs` needs no change at 64, tests, `realtime.md`. Under 10 files |
| Tests | Host tests and the system-call fuzzer at 64; a test that ends a domain with a full table and long derivation chains, counting holds; the loom models (their state grows: run time **not known**); Miri; the matrix's places lines; a boot |

### 4.3 Option C: the growing table

As `limits.md` section 5 with the corrections of section 3 above.

**Prerequisites.**

1. Every object knows its own capabilities (a list), so that `make_dead`, `detach_ending` and the fault search do
   not sweep tables. `limits.md` gets this from locking stage 5 (holders). Built under the world lock instead, as
   the mapping rings were, it needs no paused stage (**estimate**: the calls that make capabilities in shared mode,
   `ALLOCATE`, `CREATE` and `SPLIT`, make only a new object's first one; this must be proven).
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

1. Step the removal of an ended domain's capabilities (worth having at 32 too). Test it.
2. `BUDGET_SLOT` fixed at 31, apart from `SLOTS`. No behaviour change.
3. `SLOTS = 64`, ABI minor version, `MAX_IMAGES = 24`, places lines re-measured, `realtime.md` section 7 updated,
   including the stale 591.
4. When more than 64 places or 25 images are wanted: start C at C1, not another constant.

## 6. Questions for the owner

| | Question | Recommended answer |
|---|---|---|
| 1 | A, B or C now? | **B at 64** |
| 2 | 64 or more? | **64.** More needs multi-word bitmaps and doubles the holds again |
| 3 | Accept longer holds that have not been timed on hardware? | **Yes, with step 1 first**, and time the longest holds on the laptop when a run is next approved |
| 4 | Raise `MAX_IMAGES` with it? | **Yes, to 24** |
| 5 | May the per-object list of C1 be built under the world lock while locking is paused? | **Yes, but not now**: when C is started |

## 7. Not verified

- No size, count or gain marked **estimate** was measured. The counts in 4.2 are upper bounds from reading the
  code, and some cannot all happen at once.
- That no path besides those listed depends on the table's size: found by searching for `SLOTS`, `PLACES` and table
  scans.
- Kernel stack use at 64 (stacks are 64 KiB, **code**; the DMA array grows to about 1 KiB, **estimate**).
