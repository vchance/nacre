# Domain and address-space objects, and spawning from user space

Status: accepted by the owner, 2026-12-13. Implements the rest of the owner's decision 2
(ARCHITECTURE.md section 6): thread, domain and address-space objects with
generation-checked handles, and user-space spawn, before IPC steps 9 and 10.
Threads are built (docs/threads.md). Budget teardown, fault endpoints and the
linked derivation tree come after this and build on it.

## 1. Today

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
| `DOMAIN_CREATE` | budget | a new domain with an empty table and a new empty address space, paid from `budget`; returns a domain capability |
| `DOMAIN_GIVE` | domain, slot here, slot there, rights, badge | copies (derives) one of the caller's capabilities into the new domain's table, with no more rights |
| `MAP_INTO` | domain, memory, address, rights | maps a memory object into the domain's space (as `MAP`, but into another space); `rights` may drop write or execute |
| `THREAD_CREATE` | budget, domain | (extended) a stopped thread in `domain` instead of the caller's; needs `CONTROL` |
| `THREAD_START` | thread, entry, stack, argument | (unchanged) works for a thread of any domain the caller controls |
| `DOMAIN_END` | domain | ends it as `EXIT` would (interim, until budget teardown makes destroying the budget the way to end it) |
| `DOMAIN_INFO` | domain | its state: running, ending, ended; its thread count; how it ended |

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
   `CONTROL` can end it, as `EXIT` would. When budget teardown is built, it
   becomes destroying the budget the domain was made from, or is retired.

## 7. Metrics

Domains created and ended (and why), per budget; `MAP_INTO` and `DOMAIN_GIVE`
counts per domain; root-task spawn time.

## 8. Steps

1. Domain and address-space objects; boot spawns through them, unchanged in
   behaviour.
2. The calls in section 3; the host tests.
3. User-space spawn in the `user` library; a matrix program that spawns a
   child, talks to it and ends it.
4. Boot through a root task.
5. Fuzzers learn the new calls; loom for ending a domain racing `MAP_INTO`
   and `THREAD_START` into it.
