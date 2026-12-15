# ABI changelog

The `user` library is the stable interface of Nacre, not the raw call numbers
(owner decision of 2026-12-15, `docs/review-2026-12-15.md` section 12a, item
2). The raw interface may change with the kernel. A change that alters the
meaning of an argument, a result or a status bumps the major version; one that
adds a call or a feature bit bumps the minor version. `call::VERSION` reports
both. Call numbers are never reused.

## 2.1 (2026-12-15): a budget counts pages only

Why: kernel memory (page tables, object chunks, page lists) came from a pool
much smaller than the sandbox, while a budget was sized by the sandbox, so a
budget with pages left could find the pool empty (`docs/limits.md` 1.3). The
fix of "kernel pages" in a second currency is gone: kernel memory grows from
sandbox memory, one account (`docs/limits.md` 3).

Changed, no argument or result moves:

- `SPLIT` takes pages only. The new budget no longer gets a share of "kernel
  pages", and there are none to run out of. Every page a budget holds is
  spendable on memory objects, page tables and kernel objects alike.
- A budget with pages left is not refused a frame for them while the machine
  has free memory; `NO_MEMORY` still means the budget or the machine is out.
- The root budget is the sandbox's free pages less a reserve of 32 (the
  devices' slots).

Programs that ran under 2.0 run unchanged; they may split smaller budgets than
before. `user` checks `minor >= 2.0`'s minor, so it still starts on 2.0 kernels.

## 2.0 (2026-12-15): the caller names the destination slot

Why: the kernel put every new capability in the lowest free slot of the
caller's table. That made two creations in one table not commute (they search
the same table), made it impossible to say "create an endpoint, then derive
from it" without a trap in between, and made multi-threaded programs race on
slot numbers. Review section 2.1.

Changed (every call that makes a capability in the caller's table):

| call | arguments before | arguments now | result before | result now |
|---|---|---|---|---|
| `ALLOCATE` | budget, pages | budget, pages, destination | slot | none |
| `SPLIT` | budget, pages | budget, pages, destination | slot | none |
| `CREATE` | budget, kind | budget, kind, destination | slot | none |
| `DERIVE` | slot, keep, badge | slot, keep, badge, destination | slot | none |
| `THREAD_CREATE` | budget, domain | budget, domain, destination | slot | none |
| `DOMAIN_CREATE` | budget, name0, name1 | budget, name0, name1, destination | slot | none |
| `DEVICE_MEMORY` | control, base, pages | control, base, pages, destination | slot | none |
| `INTERRUPT_CREATE` | control, line | control, line, destination | slot | none |
| `PORTS_CREATE` | control, first, count | control, first, count, destination | slot | none |

`CALL`, `RECEIVE` and `REPLY_RECEIVE`: bits 48 to 63 of the first argument are
now the first slot of the receiver's window (`abi::RECEIVE_BASE_SHIFT`). The
capability in position `k` of a message lands in slot `base + k`, not in the
lowest free slot. `accept` (bits 32 to 47) is now the length of the window and
not a count: a capability in position `k >= accept` is refused, as is one whose
slot is taken when the message is delivered (`REFUSED`; the sender is told, the
receiver goes on waiting). A window that is not all slots is `INVALID`.

Statuses: new `status::OCCUPIED` (10) for a destination that holds a
capability; a destination that is not a slot is `INVALID`. Both are answered
before anything is changed or charged. `DOMAIN_GIVE` answers `OCCUPIED` where it
answered `FULL` for a taken slot. `FULL` no longer means "the caller's table is
full" for any call: it keeps its other meanings (`SPLIT` too deep, mappings
exhausted, a device range held).

There is no "any free slot". A program that wants one asks the `user`
library's slot allocator (`user::slots`), which keeps a free list in user
space, and tries the next slot on `OCCUPIED`. Reason: an escape in the kernel
would bring back the search through the table, which is what this change
removes (`docs/locking.md`, "Slots are the caller's").

Unchanged: the kernel's own placement of the first capabilities of a program
(`abi::boot`, and the capabilities `spawn` is given, which a parent places with
`DOMAIN_GIVE`).

## 1.6 and before

See the history of `abi/src/lib.rs`.
