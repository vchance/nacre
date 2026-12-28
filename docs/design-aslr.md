# Random addresses for programs, and whether for the kernel

Status: **stages 1 to 3 approved** by the owner with the recommended answers, 2026-12-27; **stages 1 and 2 are
built** (section 8, and `docs/domains.md`, "Loader (as built)"). Sections 1 to 7 are the proposal.

## To decide

**What it gives.** A bug that lets hostile input write over a program's memory (in `net`, `files`, a USB driver,
a parser of a stick) becomes much harder to turn into control of that program, because the attacker no longer
knows where its code, stack and data are. A restarted program gets new addresses.

**What it does not give.** It fixes no bug, adds nothing to what capabilities already confine, is no barrier to
speculation, and falls to any second bug that leaks an address.

**What it costs.** About 1 500 lines with tests for programs, a few pages of page tables for each, and relocation
when a program starts. Programs built this way were tried for this note: all of them, on both architectures, build
with one simple kind of relocation and are 2 to 3 % larger. Speed was not measured.

**Recommendation.** Do it for programs: images and stacks first (stages 1 and 2), then heaps and mapping windows
(stage 3). Do not do it for the kernel now.

**Questions for the owner.**

| | Question | Recommended |
|---|---|---|
| 1 | How far? | **Stages 1 to 3.** Stage 2 alone leaves writable memory at known addresses; say so until stage 3 is in |
| 2 | The kernel too? | **No.** Section 6 |
| 3 | A machine with no good random source | **Start anyway, with weak addresses, and say so once on the screen.** Refusing would stop the Pi 4 from booting |
| 4 | Random in the test boots too? | **Yes**, with each program's address printed, and a test-only feature for a fixed seed |

## 1. What assumes fixed addresses today

| Where | What it assumes |
|---|---|
| `user/user.ld` | Every program is linked at `0x4000_0000_0000`, the start of program memory |
| `kernel/build.rs:42-50` | Programs are built as static executables (`static`; on x86 `pic` with `--no-pie`) |
| `loader/src/elf.rs:223` | Only `ET_EXEC` is accepted (`NotExecutable` otherwise); no relocation is applied |
| `loader/src/plan.rs:17-25`, `user/src/spawn.rs:87` | The first stack ends 1 GiB into program memory |
| `core/src/elf.rs:75`, `core/src/scheduler.rs:120` | The same for the root task, which the kernel loads |
| `user/src` | About 120 lines, in about 50 files, hold a fixed address in program memory: the heap (`heap.rs:26`), the spawner's window (`spawn.rs:21`), the boot set (`boot.rs:15-16`), extra threads' stacks (`reserve.rs:25`, `recover.rs:34`), and each driver's BAR, queues and buffers |
| `user/src/link.rs:128`, `user/src/crashtest.rs:7` | `NOWHERE` addresses that a test expects to be unmapped. They must stay outside every random range |
| `docs/domains.md` 4 | Describes the fixed stack and window |

**The pager and recoverable faults** name memory by addresses the program chooses and check only that they are in
program memory (`core/src/pager.rs:175`), so nothing there changes. A fault handler is told the faulting address,
so a parent learns its child's layout; it built it. **IPC and capabilities** carry no program addresses. **DMA
addresses** (`vnet.rs:63-66`) are the device's address space, not the program's, and are not part of this.

**`no-direct-map.md`** concerns the kernel's half only (section 6).

## 2. Programs: the design

- **Build** them position independent (static PIE). Tried on this tree, 38 programs a target: only
  `R_X86_64_RELATIVE` (2 874 in all, 465 in the largest) and `R_AARCH64_RELATIVE` (2 623, 461). x86 code is
  position independent already; AArch64 code generation changes.
- **Load:** `loader` accepts `ET_DYN`, takes a slide, adds it to every segment and the entry, and applies the
  relative relocations to the bytes it copies. Any other relocation type, a target outside a writable segment, or
  a table outside the image is refused. No program relocates itself.
- **Place:** image, stack and heap each in a range of its own, at a random 4 KiB page. The fixed addresses of
  section 1 lie in the first 16 GiB, at 256, 384 and 448 GiB; the random ranges avoid them until stage 3 removes
  them.
- **Mapping windows** (stage 3): one small allocator of addresses in `user`, started at a random place, replaces
  the constants.

**How many bits.** Program memory is one root entry, 512 GiB (`core/src/space.rs:17-18`), of 4 KiB pages: 2^27
positions at most, the same on x86-64 and AArch64. With a 64 GiB range for each of image, stack and heap: **24
bits each**, drawn separately. The segments of one image move together. For scale, a published attack guessed 16
bits of a 32-bit server in 216 seconds on average
([Shacham and others, CCS 2004](https://hovav.net/ucsd/dist/asrandom.pdf), abstract). A supervised service here is
restarted at most 5 times in 10 minutes (`supervise/src/lib.rs:43-45`), with new addresses each time.

## 3. Where the randomness comes from

The kernel's generator, through `ENTROPY_READ` (`docs/entropy-and-time.md`). Not every program that starts others
has the capability, and places are short (`docs/design-one-kernel.md` 10.4). So a parent that will itself start
programs is handed **32 random bytes at its start**, in its stack, and derives each child's slides from them. No
capability and no system call is added. Such a parent can predict its own children's addresses, which it chose
anyway.

**Without a good source** the generator says it is not seeded and refuses, unless weak output is asked for
(`abi/src/lib.rs:754-755`). Weak output follows from the kernel image, the order of events and the cycle counter
(`docs/entropy-and-time.md` 3): guessable by someone who knows the machine. That is the case for x86 QEMU with no
CPU model named and for `raspi4b` in the matrix (`docs/entropy-and-time.md` 13). The same section says a PC with
an Intel CPU since Broadwell or an AMD one since Zen has `RDSEED`, and that a real Pi 4 is seeded only if its
firmware passes a seed **(unverified there, and not checked here)**. Recommended: ask for weak output, and log
once that addresses can be guessed. `net` keeps refusing to start without a seed, as now.

## 4. What it protects, in a system of capabilities

A program that is taken over can do only what its capabilities allow, whether or not addresses are random. What
random addresses change is **how hard taking it over is**, for programs whose capabilities matter:

| Program | What taking it over gives |
|---|---|
| `files`, the disk drivers | Every file |
| `net`, the network drivers | All traffic |
| `root`, the supervisors | Much of the machine |
| A stick's parser or writer | That stick |

Limits:

- Programs are Rust. The bug has to be in `unsafe` code, in the compiler, or in the handling of a buffer a device
  or another program can change under it. No program memory is both writable and executable
  (`loader/src/elf.rs:48`), so the attack is reuse of the program's own code, which is what needs addresses.
- A read bug that returns a pointer undoes it for that instance.
- Attacks that only change data (a length, a capability number) need no code address. Stage 3 makes some harder.
- One domain cannot reach another's memory in any layout, so it protects nothing **between** domains.
- **Speculation:** none of this is a barrier (`docs/speculation.md:155`). A program can find its own mappings by
  side channels ([Gruss and others, CCS 2016](https://gruss.cc/files/prefetch.pdf), abstract); that does not give
  it another domain's, which is another address space.

## 5. Cost, and reproducing a failure

**Page tables.** Image, heap and most windows are already in different gigabytes, so each has tables of its own.
Moving the stack out of the image's gigabyte adds one page, and an image or stack that crosses a 2 MiB line one
more: a few pages a program, charged to its budget (computed from the table layout, not measured).

**Speed.** At most 465 additions when a program starts. No cost afterwards on x86. On AArch64 the change from
`static` to position-independent code was measured on 2026-12-28, by the instructions counted in QEMU (`scale`,
AArch64, one core, `-icount shift=0`; master de6a6da against 7714d4f; two runs of one kernel agree within
0.1 %): a call and its answer, allocating, mapping and passing a capability on cost the same within 0.3 %.
Creating, starting and destroying a small program takes 860 000 instructions, was 670 000: the relocations, the
seed, and page tables for three places instead of one. Caches and TLB misses are not in that count. Under
Apple's hypervisor the machine was too busy for a figure.

**Reproducing.** Each spawn logs `loaded <name> at <address>`, so a fault's address can be turned back into a
line with the program's file. The log is on the screen and serial port only, which no program reads. A kernel
feature, `fixed-layout` (slide 0) or `layout-seed`, gives the same layout every boot; no option in a file does, as
a file on the boot stick must not turn this off.

## 6. The kernel

Today the kernel sits at `DIRECT + where the firmware loaded it`, with `DIRECT` a constant
(`kernel/src/arch/x86_64/paging.rs:358-373`, `x86_64/mod.rs:136`, `aarch64/mod.rs:27`), and the per-core windows
at a constant (`kernel/src/window.rs:31`). The firmware chooses the load address; no specification read for this
note promises that it varies (**unverified**). The AArch64 kernel is already position independent.

Making `DIRECT` and the windows random is possible: both are in the kernel's half, which has 256 root entries.
Not recommended now:

- The gain is smaller. The kernel maps no sandbox memory (`docs/no-direct-map.md`), is Rust, and has a narrow
  interface.
- The kernel stays mapped while programs run, and timing and prefetch attacks find it
  ([Gruss and others](https://gruss.cc/files/prefetch.pdf) report defeating kernel ASLR on Linux's and Windows'
  kernels with them, on the CPUs of 2016). Today's CPUs were not checked.
- It touches both boot paths, the start of other cores and the tests that read addresses, where a mistake is a
  machine that does not boot.
- The root task is also told an address of kernel code, for the fault tests (`abi/src/lib.rs`, the boot
  information's header), which would have to become test-only.

## 7. Stages

Each is one pull request.

| | Stage | Lines, code + tests | Tests |
|---|---|---|---|
| 1 | `loader` takes PIE and a slide; programs built PIE; every slide still 0 | 200 + 250 | Host tests of the loader with slides and bad relocations; its fuzz target; the daily boots unchanged; IPC benchmarks |
| 2 | Random image, stack and heap; the seed handed down; the log line; `fixed-layout` | 250 + 150 | The shell, restart and USB boots; a boot that starts one program twice and sees two layouts; one on a machine with no seed |
| 3 | The address allocator; no fixed mapping addresses left but `NOWHERE` | 400 + 100 | All boots that map devices |
| 4 | If wanted: the root task's image and stack, slid by the kernel | 100 + 100 | |
| 5 | Not recommended: the kernel | Not sized | |

## 8. As built (stages 1 and 2)

**Who is placed.** Every program that a parent starts with `user::spawn`. **The kernel and the root task are
not**: the root task has the image, stack and heap it was linked with (stage 4 is not approved). Its mapping
windows are random like every program's.

**Where**, as offsets into program memory (`loader/src/place.rs`), each drawn on its own, at a 4 KiB page:

| Part | Range | Bits |
|---|---|---|
| Image (all segments together) | 64 to 128 GiB | 24 (the programs are far smaller than the range) |
| First stack | 128 to 192 GiB | 24 |
| Heap's start | 192 to 256 GiB; it grows at most 128 GiB, below the windows at 384 GiB | 24 |
| Mapping windows' base | 384 to 448 GiB; the windows are within 64 GiB of it | 24 |

**Mapping windows** (stage 3, `user/src/mapping.rs`). Every address a program chooses for itself (queues,
registers, buffers, more threads' stacks, the window `spawn` fills a child through) is a `Spot`: a constant
offset from the program's base. Section 2 said "one small allocator"; what was built is one random base and the
offsets as they were. An allocator would have to hand an address back on every unmap, or a restarted session would
spend new page tables each time, and it would hide no more: it too hands out addresses in order from a random
start. So **the windows of one program are at fixed distances from each other**: one that is found gives the
others. `map`, `map_into`, `map_with_notice` and `pager::create` take a
`mapping::Addr`, which only a `Spot` makes, or `Addr::fixed`, which says that it is none: so a number written in a
program is not mapped at by mistake. A `Spot` is written `spot!(offset, size)`, both constants of the program's
text, and the build fails if it ends past the 64 GiB. An address is taken from it with the number of bytes mapped
(`at(bytes)`, `part(offset, bytes)`, `in_child(base, bytes)`), and the program ends if they do not lie inside it.
That number is what the program allocated, or for another's memory what it accepts, which it checks
(`guarded::reaches_past`). Where the program does not know the object's size it is what it uses: a device's
registers in `igb`, the consoles and `serial`, and in the window a child is filled through the end of the copy.
Each program names in one `mapping::apart` every spot it maps at, its own and the library's (`SPOTS`), and the
build fails if two meet. CI's `check-addresses.py` fails a `Spot` that is in no list and a program that does not
name the list of a module it uses. It does not follow a library module that maps through another, nor see that a
`#[cfg]` leaves an entry out, and it lets the root task not name `lazy`'s spots, which are addresses of `lazy`'s. What a parent maps into a child is at the child's base
(`spawn::child_base`, `Spot::in_child`). A program that is not placed has the base at 384 GiB, the same for both.
The root task takes its boot seed before it maps anything, and draws its own base from it.

What is left at a fixed address: the `NOWHERE` ones, below 64 GiB, where nothing is ever placed; the boot seed's
page, at the default base for the moment before there is anything random; where the heap of a program that is not
placed starts (256 GiB); and test programs' maps into empty domains. `scripts/check-addresses.py` keeps
`Addr::fixed` to the files it lists, and looks for numbers in program memory written out; it does not find an
address worked out some other way. CI runs it.

A page is left free at the end of the image and stack ranges, so nothing of one range lies against the next.

**The window a child is filled through** starts at a table's start (2 MiB), not at any page: an object of up to
that size then needs no table of the parent's that an earlier one did not. The root task compares what its
budget holds before and after starting a child, and computes what starting `large` may cost from the address and
the segment's pages (`loader::place::new_tables`).

**Cost.** A base at any page means a window of several pages may cross a 2 MiB line, or two windows that shared a
table may fall in two: a few table pages more for a program, from its budget, and not the same every boot.

**The seed.** The root task hashes its boot seed (`abi::boot::SEED_SLOT`; it uses no capability or call for
this) into a seed of its own. For child number *n* of a parent, the places are `SHA-256(seed, n, "p")` and the
child's seed, if it is one that starts programs, `SHA-256(seed, n, "s")`: a child cannot work back to its
parent's seed, to a sibling's, or to where a sibling was put. *n* only counts up, so a restarted program has new
addresses. Seeds are held by the root task, `netroot`, `usbroot`, the shell and `scale`, and by nothing else: no
other program is sent one: `spawn::Program` has a field, `starts_programs`, with no default, which each parent
sets for each child (`scale`'s workers have it in the churn case alone). A program started without it places
nothing, and its children's lines say so. **What stays in memory:** the arrays that hold a child's note and the
root task's copy of the boot seed are wiped; copies in dead frames of a program that holds a seed are not.

**Hand-over.** 64 bytes at the top of the child's first stack, with the stack pointer at them: the heap's start,
and the seed or zeros. A stack pointer at a page's edge (the kernel's programs) means there are none. The entry
code of `program!` takes them before anything else runs and writes zeros over them; the parent writes over its
copy once the child is made. No ABI change. A start costs one more derive, map and delete than before: the
stack's object is now written through the window too.

**The line.** The parent, not the kernel, prints `loaded <name> at <address> (stack <top>, heap <start>)` before
the child starts, as program output: it is on the screen and serial port and **not** in the kernel's log ring,
so `log` does not show it. A program that was not placed says `(no seed)` or `(fixed layout build)`. `scale`'s
leaves, started in a loop that is measured, print none.

**Weak source.** The root task says once `no good random number source: programs' addresses are weak and can be
guessed`, and places programs all the same.

**`fixed-layout`.** A kernel feature, for tests: nothing is placed. No option in a file does this. Its programs
say `fixed layout build`, and `make_stick` refuses a kernel that holds those words, but for the one test line's.

**Boots.** `x86-aslr-weak`, `arm-aslr`, one boot of the shell each: `demo` twice, two layouts, each part in its
range; `demo` says where its own code, stack and heap are, which must be where its parent said; a write to its
relocated read-only data must be refused; the weak line once where the kernel says `entropy: NOT SEEDED` and
otherwise never. `arm-aslr` boots twice, and the two boots' places must differ. `x86-aslr-fixed`,
`arm-aslr-fixed`: the same layout each time, and the same checks of `demo`.
