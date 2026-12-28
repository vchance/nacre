# Domain and address-space objects, and spawning from user space

Status: accepted by the owner, 2026-12-13. Implements the rest of the owner's decision 2
(ARCHITECTURE.md section 6): thread, domain and address-space objects with
generation-checked handles, and user-space spawn, before IPC steps 9 and 10.
Threads are built (docs/threads.md). All the steps of section 8 are built (as
built, sections 9 and 10). Budget teardown, fault endpoints and the
linked derivation tree come after this and build on it.

## 1. Before this (2026-12-13)

- Only the kernel makes domains: `kmain` spawns nine embedded programs at boot
  with `Scheduler::spawn(name, image, argument, capabilities, budget)`, which
  parses the ELF image, builds the address space, fills the capability table
  and starts the first thread.
- A domain is named by its slot (`MAX_DOMAINS` = 16). No capability names a
  domain or an address space, so no program can make, inspect or end another.
- `MAP (memory, address)` maps only into the caller's own space.
- Ending another program is impossible: `EXIT` and faults end the caller's
  own domain.

## 2. Objects

One new kind of kernel object, paid for by a budget like the others, named by
a generation-checked capability (slot plus generation, `GONE` when stale), as
thread objects are:

- **Domain**: a capability table, a set of threads, the budget it was made
  from, and its own address space (page tables, mappings record, TLB tag and
  shootdown mask), made with it and freed with it. An address space is not a
  separate object (decision 1).

Rights on a domain capability: `CONTROL` (change it: map into it, give it
capabilities, start threads in it, end it) and `READ` (inspect: its state,
and later its metrics).

## 3. Calls (ABI 1.2, `feature::DOMAINS` = 2)

Call numbers: `DOMAIN_CREATE` 24, `DOMAIN_GIVE` 25, `MAP_INTO` 26,
`DOMAIN_END` 27, `DOMAIN_INFO` 28. `THREAD_CREATE`'s second argument is a
domain slot, `NO_SLOT` for the caller's own.

| Call | Arguments | Does |
|---|---|---|
| `DOMAIN_CREATE` | budget, name0, name1, destination | a new domain with an empty table and a new empty address space, paid from `budget`; its capability goes in slot `destination` (ABI 2.0; as built it returned the slot) |
| `DOMAIN_GIVE` | domain, slot here, slot there, rights, badge | copies (derives) one of the caller's capabilities into the new domain's table, with no more rights |
| `MAP_INTO` | domain, memory, address, rights | maps a memory object into the domain's space (as `MAP`, but into another space); `rights` may drop write or execute |
| `THREAD_CREATE` | budget, domain, destination | (extended) a stopped thread in `domain` instead of the caller's; needs `CONTROL` |
| `THREAD_START` | thread, entry, stack, argument | (unchanged) works for a thread of any domain the caller controls |
| `DOMAIN_END` | domain | ends it as `EXIT` would; what its budget paid for stays until destroyed (`docs/teardown.md`) |
| `DOMAIN_INFO` | domain | its state: running, ending, ended; its thread count; how it ended |
| `DOMAIN_NOTIFY` | domain, notification, bits | (ABI 4.2, call 65) signals `bits` once when the domain has ended, instead of polling `DOMAIN_INFO` |

`EXIT`, `MAP` and the rest are unchanged; `MAP` is `MAP_INTO` of the caller's
own domain.

## 4. Spawning from user space

A parent with a budget, the image's memory and the capabilities it wants to
pass:

1. `DOMAIN_CREATE (budget)`.
2. For each segment of the image: `ALLOCATE` memory, copy the segment into it
   through its own mapping, then `MAP_INTO` the child with the segment's
   rights (read-only or execute, no write and execute together).
3. `ALLOCATE` and `MAP_INTO` a stack.
4. `DOMAIN_GIVE` the capabilities the child starts with.
5. `THREAD_CREATE (budget, child)` and `THREAD_START (entry, stack, argument)`.

A `user` library function, `spawn(image, capabilities, budget)`, does all of
this, ELF parsing included (decision 2).

## 5. Boot

The kernel starts one program, the **root task**, with the rest of memory as
its budget, the embedded images as read-only memory objects, and a capability
to the console. The root task spawns the other programs and wires their
endpoints, which kmain does today (decision 3).

## 6. Decisions (owner, 2026-12-13)

1. **An address space is part of its domain**, made and freed with it; one
   per domain for life. Memory is shared through shared memory objects.
2. **Programs load images themselves.** The `user` library parses ELF and
   builds the child with `ALLOCATE`, `MAP_INTO` and `THREAD_START`. The
   kernel keeps its ELF loader only for the root task at boot.
3. **Boot moves to a root task now.** The kernel starts only the root task;
   the root task spawns and wires the test programs. The matrix output stays
   the same.
4. **`DOMAIN_END` now, as an interim.** A holder of a domain capability with
   `CONTROL` can end it, as `EXIT` would. Budget teardown is built
   since (ABI 1.5, `docs/teardown.md`), and `DOMAIN_END` stays beside it.

## 7. Metrics

Domains created and ended (and why), per budget; `MAP_INTO` and `DOMAIN_GIVE`
counts per domain; root-task spawn time.

## 8. Steps

1. Done. Domain and address-space objects; boot spawns through them,
   unchanged in behaviour.
2. Done. The calls in section 3; the host tests.
3. Done. User-space spawn in the `user` library; a matrix program that spawns a
   child, talks to it and ends it.
4. Done. Boot through a root task.
5. Done. Fuzzers learn the new calls; loom for ending a domain racing
   `MAP_INTO` and `THREAD_START` into it.

## Loader (as built)

The `loader` crate (workspace member; `no_std`, no heap, no `unsafe`, no
system calls; `cargo test -p loader`) is the loading half of section 4:

- `parse(image, machine, limits)` checks an ELF64 executable, static or
  position independent, and returns its entry point and loadable segments. `abi` does not give the program
  address range, so it is a parameter; `Limits::NACRE` is the kernel's.
- `Plan::new(image, stack, limits)` is plain data: one step per memory object
  (pages, the bytes to copy and their offset, address, access), the stack's
  among them, with the entry point and first stack pointer. Access is
  read-only, read-write or read-execute. What a step does not copy is zero, as
  `ALLOCATE` gives it. A segment or a stack is one object whatever its size,
  and a plan has a step for each segment the image has: no table holds the
  segments or the steps, they are read from the image as the plan is
  performed (docs/limits.md 4.4 step 4; before it, objects of at most 512
  pages and at most 16 of them). Loadable segments must come in ascending
  order of address, as ELF has them, so that any number is checked in one
  pass.
- `execute(builder, plan, request)` performs it through the `Builder` trait:
  create the domain; for each step allocate, copy, map into the child and
  release; give the capabilities; create and start the thread. On failure it
  releases what it allocated and abandons the child (`DOMAIN_END`).

**Position independent images** (`docs/design-aslr.md`, stage 1). Every
program is built as a static PIE, linked at the start of program memory.
`Image::slid` moves one by a whole number of pages: every segment and the
entry. The one relocation there is, the relative one (`R_X86_64_RELATIVE`,
`R_AARCH64_RELATIVE`), is eight bytes holding an address of the image; a step
lists those in its bytes, and the parent writes them, slide added, into its
copy before the child can see it. So no program relocates itself and code is
never written.

- **Refused:** any other relocation type or kind of table (`DT_REL`,
  `DT_RELR`, `DT_JMPREL`, text relocations); a target that is not eight aligned
  bytes of the file bytes of a writable segment, or not above the one before;
  a table that is misaligned, not whole, named twice or not inside a segment
  that is only read; a slide that is not of whole pages or takes anything, a
  relocated address among them, out of program memory or past the end of the
  numbers. An image that asks for an interpreter, thread-local storage, a
  library or initialisation functions, or has Android's packed tables, is
  refused too.
- **Read-only once relocated:** the constants that hold addresses (vtables,
  tables of `&str`: `.data.rel.ro`, `.got`, `.dynamic`) are in a segment of
  their own, marked writable in the file, as a target must be, and covered by
  `PT_GNU_RELRO`. It is mapped **read-only** in the child: the parent writes it
  through its own window, so the child never has it writable. A `PT_GNU_RELRO`
  that is not one whole writable segment is refused. (On x86-64 these were
  writable before: the old script put them in `.data`.)
- The kernel loads the root task at the addresses it was linked at and applies
  nothing: the linker writes each relocation's value at no slide into the bytes
  (`--apply-dynamic-relocs`), and `kernel/build.rs` fails a build where one is
  missing or where the loader refuses a program. The kernel's loader takes
  `ET_DYN` and `PT_GNU_RELRO` for that, and reads no relocation.

The `user` library's `spawn` (`user/src/spawn.rs`) implements `Builder`. It
has to:

- remove its own temporary mapping after copying. With no unmap call, that is
  `DERIVE`, `MAP` through the derived capability, copy, `DELETE` it;
- release a memory object without removing the child's mapping of it.

The kernel has to give `MAP_INTO` a way to map memory executable (`MAP` only
makes data and read-only mappings, and `abi::rights` has no execute bit), and
to make code written through the parent's mapping runnable (`sync_code`) when
it does.

Where the parser differs from the kernel's loader (`core/src/elf.rs`), it
accepts less:

| Rule | Kernel | `loader` |
|---|---|---|
| ELF version, header sizes | not checked | version 1, 64 and 56 bytes |
| Program header table | read entry by entry | not empty or extended, wholly in the image |
| `p_align` | ignored | a power of two that address and file offset agree on |
| Entry point | in program memory | inside an executable segment |
| Segments sharing a page | refused when mapping | refused when parsing |
| Loadable segments | no limit but memory | at most 16 of non-zero size |
| Empty segment | maps a page if it does not start on one | ignored |

Both refuse a segment that is writable and executable, has more file than
memory, or is outside program memory. The stack is the caller's choice; the
kernel's is four pages ending 1 GiB into program memory
(`Stack::at_default`).

The tests build every program in `user/src/bin` for both targets (with the
flags `kernel/build.rs` uses) and parse and plan each; property tests and the
`loader` fuzz target also check that the kernel's loader accepts what this one
does and puts the same bytes in memory.

## 9. As built: the kernel (steps 1 and 2)

The exact arguments, results and statuses of each call are documented in
`abi/src/lib.rs`. What section 3 did not settle:

- **Objects.** A domain capability names a slot of the kernel's fixed table of
  16 domains and the generation it was made for. A call on a capability to an
  ended domain returns `GONE`, except `DOMAIN_INFO`, which answers `ENDED` and
  how, even after the slot is used again: the object keeps that itself. The
  object, unlike the domain, lasts as long as capabilities to it.
- **`DOMAIN_NOTIFY`.** Needs `CONTROL` on the domain, the right to end it: a
  child with no such capability has no way to watch another (a `READ` holder
  can still poll `DOMAIN_INFO`). The registration is a field of the domain's own record (one a
  domain, no memory of its own), and names the notification weakly, as an unmap
  notice does: it holds no reference, and a destroyed notification is simply
  not signalled. It is spent by the signal, which is made in the step that
  frees the domain (`free_domain_step`), under the global lock that also
  covers registering: a registration is seen by that step or made after it,
  when the call signals at once, so an end is told exactly once whenever the
  call is made. It lapses when the domain that registered it begins to end (also when it
  registered on itself). The registration is owned by that domain: another
  `CONTROL` holder gets `NOT_PERMITTED` for a replace or clear until the owner
  has ended. It survives `REVOKE` or `DELETE` of the `SIGNAL` capability it
  was made with (it holds no reference, so is cheaper than a `MAP` notice, and
  is not revoked with it); an unbadged `SIGNAL` capability allows any bits.
  Not told: an `ENDING` domain (a thread is still held by a core).
- **Statuses.** No free domain slot is `NO_MEMORY`, as for threads and
  endpoints; as built, `FULL` was the caller's full table (or, for
  `DOMAIN_GIVE`, a taken slot in the child). From ABI 2.0 the caller names the
  slot, and a taken one is `OCCUPIED` for both (`docs/ipc.md` 4.4a). A domain that is ending or has ended refuses
  `DOMAIN_GIVE`, `MAP_INTO`, `THREAD_CREATE` and `DOMAIN_END` with `GONE`.
- **Executable memory.** A new right, `EXECUTE` (512), which `ALLOCATE` grants
  with `READ` and `WRITE`. The last argument of `MAP_INTO` is one of
  `abi::access::{READ_ONLY, READ_WRITE, READ_EXECUTE}`; anything else,
  write with execute included, is `INVALID`, and asking for more than the
  capability has is `NOT_PERMITTED`. Executable pages are synchronised with
  the instruction cache (`sync_code`) as they are mapped, so what the parent
  wrote before the call is what runs. `MAP` still never maps executable.
- **What a mapping goes with.** One in the caller's own domain goes with the
  capability it was made through, as before: `DELETE` removes it and frees the
  address, which is how a loader removes its temporary mapping (`DERIVE`,
  `MAP`, copy, `DELETE`). One in another domain is like a capability derived
  from that one: `DELETE` leaves it (the mapping itself keeps the memory), and
  `REVOKE` of the capability or of an ancestor removes it. It also goes when
  the domain ends. A domain holds as many mappings as its budget pays for
  (ABI 3.0, docs/limits.md 4.4 step 2); a capability sent with `MOVE` keeps
  what its sender mapped through it, as if derived from it.
- **Threads.** `THREAD_START` needs only the thread capability and starts the
  thread in the thread's domain; `THREAD_STOP` still works only on a thread of
  the caller's own domain (`INVALID` otherwise). `DOMAIN_END` returns without
  waiting for threads that are running on other cores.
- **Locking.** The new calls take the general path: the global lock and every
  domain's table in slot order (`docs/ipc.md` section 4.13), so none needs a
  new order for two tables.
- **Compatibility.** `THREAD_CREATE`'s second argument was ignored in 1.1 and
  is a domain slot from 1.2: a program must pass `NO_SLOT` for its own.
- **A domain with no threads** ends only by `DOMAIN_END` or with the run.
  Deleting the last capability to it does not end it, so its slot stays taken
  until its budget is
  destroyed (`docs/teardown.md`).

## 10. As built: user-space spawn and the root task (steps 3 and 4)

### `spawn`

`user::spawn::spawn(program, budget)` takes the program's name, image,
argument and capabilities (as `Give`s: a slot of the caller's, a slot of the
child's, rights and badge) and a budget slot, and returns the slots of the
domain and thread capabilities. The caller may delete both: the program runs
on. A child that is to allocate is given a budget like any other capability,
at `abi::BUDGET_SLOT`.

- The budget argument pays for the domain, its page tables, its memory objects
  and its thread. Images are not shared: every child gets a copy of its own.
- The stack is four pages: at a random place where the parent holds a seed
  (`docs/design-aslr.md`, "As built"), and otherwise ending 1 GiB into program
  memory, as the kernel's.
- A memory object is filled through one of the parent's mapping windows
  (`user/src/mapping.rs`, at a random place), mapped through a derived
  capability which is then deleted. So two
  threads of one program must not spawn at once.
- A failure ends the child and releases what was made; the error says which
  step failed.

### Names

`DOMAIN_CREATE`'s second and third arguments, ignored until now, are the
domain's name in the kernel's log lines: up to 16 bytes of letters, digits,
`_` and `-` (`abi::pack_name`). Anything else, zeroes included, is `child`, so
the ABI version is unchanged: an older program passes nothing that changes its
behaviour beyond that name. The name is no authority.

### Root task

The kernel starts one program, `root` (`user/src/bin/root.rs`), with
`Scheduler::spawn` and the kernel's ELF loader. The contract is `abi::boot`:

| Slot | Holds | Rights |
|---|---|---|
| 0 | a memory object of one page: the boot information | `READ` |
| 1 | the device control (`docs/devices.md`) | `CONTROL` |
| 2 to n + 1 | one memory object per embedded image | `READ` |
| 31 | a budget of all the memory free when it was made | `SPEND` |

The information is little-endian words: `MAGIC`; the address of a kernel
function, for the intruder test; the number of images; then for each, its name
(two words), its length in bytes and its slot. At most 24 images, each of any
size (one memory object; `user::boot` keeps 1 GiB of addresses for each).
A kernel with the shell lists one more entry, `log`, which is no image: the
kernel's own lines, `READ`, in pages the kernel goes on writing
(`docs/terminal.md`, "The kernel's log").
Root has no console capability: `WRITE` needs none.
Endpoints, notifications, reply objects and memory it makes from its budget.
With the network service it also keeps the claimed virtio-net function
(`CONTROL`) and its BAR for the life of the network, so that the driver can
be restarted (`docs/restart-n6.md`, `docs/iommu.md` teardown).

In a kernel built with the shell (`docs/terminal.md`) the images are others,
with the device tree among them on AArch64, and root only starts the console
and the shell. Otherwise root maps the information and the images, then:

1. spawns `lodger`, lends it an endpoint (`DOMAIN_GIVE` of a derived
   capability), answers one call through it, takes it back with `REVOKE`, hears
   through a second endpoint that the lodger can no longer use it, and ends it
   with `DOMAIN_END`. This runs first, while domain slots are certainly free;
2. runs `serial`, the serial test driver, to its end, lending it the device
   control (`docs/devices.md`): it is gone before the others start, so it takes
   no domain slot from them;
3. makes the objects, and starts the other 13 programs with the slots, rights
   and badges `kmain` gave them, a budget of 1024 pages split from its own
   for each;
4. prints how many it started and how long that took, and exits, which drops
   its capabilities. The programs keep theirs, and the images are freed.

A program that cannot be started is reported (`root: could not start NAME:
why`), which fails the matrix, and the others are still started. If the kernel
cannot start root it says so and the run ends with nothing to do.

With root, 14 domains run at boot, and each of the two fuzzers has at most one
child: 16, the most there are. `MAX_DOMAINS` is not raised.

Differences in behaviour from the old boot: programs start one after another
while earlier ones run, not all at once; their memory is charged as memory
objects (a page more each, and the domain's object), out of the same 1024
pages; and the objects that wire them are charged to root's budget, not made
by the kernel for nothing.
