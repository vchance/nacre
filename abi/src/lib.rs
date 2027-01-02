//! The system-call interface between the kernel and programs. The kernel
//! (`nacre-core`) and the `user` library both take these numbers from here, so
//! they cannot drift apart.
//!
//! A system call is a number and up to eight argument words, and returns up to
//! eight result words, the first a status. A call ignores the arguments it does
//! not take, and the results it does not give are zero. An unknown number
//! returns `status::INVALID`.
//!
//! **Destination slots.** Every call that puts a new capability in the
//! caller's table (`ALLOCATE`, `SPLIT`, `CREATE`, `DERIVE`, `THREAD_CREATE`,
//! `DOMAIN_CREATE`, `DEVICE_MEMORY`, `INTERRUPT_CREATE`, `PORTS_CREATE`,
//! `RANGE_CREATE`, `RANGE_DERIVE`) takes
//! the slot to put it in from the caller, as its last argument, and a message
//! received with capabilities puts them in the window of slots the receiver
//! named (`RECEIVE_BASE_SHIFT`). The kernel never chooses a slot, and there is
//! no "any free slot": a program that wants one asks the `user` library, which
//! keeps the free list. A destination that is not a slot answers
//! `status::INVALID`; one that holds a capability answers `status::OCCUPIED`.
//! Both are answered before anything is changed or charged, and the call does
//! not return the slot, which the caller knows. See `abi/CHANGELOG.md`.
#![no_std]

/// Argument and result words of a system call.
pub const ARGS: usize = 8;
/// Data words in a message.
pub const MESSAGE_WORDS: usize = 4;
/// Capabilities in a message.
pub const CAPS: usize = 4;
/// Slots in a capability table.
pub const SLOTS: usize = 64;
/// The slot every program starts with its budget in.
pub const BUDGET_SLOT: usize = 31;
const _: () = assert!(BUDGET_SLOT < SLOTS);
/// The slot a program holds its print capability in, if it has one
/// (`call::PRINT`): the last slot of the table, which no image, no fixed
/// capability and no library's first choice is (`rt::slots` hands out from the
/// top, and skips it). The root task puts it there.
pub const PRINT_SLOT: usize = SLOTS - 1;
const _: () = assert!(PRINT_SLOT != BUDGET_SLOT);

/// System call numbers.
pub mod call {
    /// Retired in 6.0 (it was `WRITE (address, length)`, which needed no
    /// capability): in `RETIRED`, it returns `status::INVALID`. Printing is
    /// `PRINT`, through a capability.
    pub const WRITE: u64 = 0;
    pub const EXIT: u64 = 1;
    /// Retired: the numbers 2 and 3 were the one-word `SEND` and `RECEIVE`, and
    /// 0 the `WRITE` that needed no capability. They return `status::INVALID`,
    /// as any unknown number does, and are never reused.
    pub const RETIRED: [u64; 3] = [2, 3, 0];
    /// (notification)
    pub const SIGNAL: u64 = 4;
    /// (notification, mask: 0 for every bit, -, deadline: the time to give up,
    /// in nanoseconds on the clock; 0 does not wait, `NEVER` waits for ever)
    /// -> bits
    pub const WAIT: u64 = 5;
    /// (memory, address): `MAP_INTO` of the caller's own domain, writable if
    /// the capability has `rights::WRITE` and never executable.
    /// From version 3.2 an object of any size is mapped 512 pages at a time:
    /// the caller can be preempted between, and a part of the object may be
    /// seen mapped by other threads before the call answers. `GONE` if the
    /// capability is deleted, moved or revoked, or the object destroyed,
    /// or a `REVOKE` has reached the capability, before the last page is
    /// mapped; any failure leaves nothing mapped.
    ///
    /// Version 3.6, the unmap notice (`docs/ipc.md` 4.15): the call reads
    /// two more words, (memory, address, notification, bits). With `bits`
    /// zero, which is what every program before 3.6 passes, the third word
    /// is not read and nothing is different. Otherwise `notification` is a
    /// slot holding a notification capability with `rights::SIGNAL`, and
    /// the kernel sets `bits` in it when the mapping has been removed, by
    /// whatever removed it: a `REVOKE`, the `DESTROY` of the budget that
    /// paid for the memory or of any other that takes the mapping with it,
    /// the end of a domain, and the mapper's own `DELETE` of the capability
    /// it mapped through as well (a removal that another call began and
    /// the mapper's `DELETE` finished must be told, and the kernel does not
    /// tell the two apart). The notice is given once, when the last page is
    /// out of the tables; before that a thread that reads the mapping may
    /// already fault (`RECOVER`). So when the mapper's `DELETE` has
    /// answered, the bits are set. `NO_CAPABILITY` if the slot holds no notification;
    /// `NOT_PERMITTED` without the right, or if the capability has a badge
    /// and `bits` has a bit the badge lacks. The kernel remembers the
    /// notification and holds no reference to it: if it is gone when the
    /// mapping goes, nothing is signalled, so a mapper makes it from a
    /// budget of its own. The right to signal is asked for when the
    /// mapping is made, as for `INTERRUPT_BIND` and `CONTEXT_NOTIFY`: a
    /// mapping keeps its one notice if the capability is revoked later. A `MAP` that fails, or is cut
    /// short and answers `GONE`, gives no notice.
    pub const MAP: u64 = 6;
    /// (slot) -> how many capabilities were deleted. Deletes everything
    /// derived from the one in `slot`, and the mappings and fault handlers that
    /// came from it, a few at a time: the caller can be preempted. One that is
    /// not done at once first goes over everything it is to delete, and from
    /// the moment it has *reached* a capability, adding to it and passing it on
    /// answer `GONE`: `DERIVE` and `DOMAIN_GIVE` of it, a message that carries
    /// it (copied or with `info::MOVE`), `MAP`, `MAP_INTO` and `DMA_MAP` of it,
    /// `REGION_ATTACH` and `FAULT_HANDLER` with it. What was there goes on
    /// working until it is deleted: the capability is used, its mappings are
    /// read. If the walk is broken off, as its thread ends or it answers
    /// `GONE`, what is left works again in full. `GONE` if the capability
    /// stops being in `slot` before the walk is done (another thread deleted or
    /// moved it, or another revocation deleted it): the walk stops there.
    pub const REVOKE: u64 = 7;
    /// (budget, pages, destination): a new memory object, paid for by the
    /// budget, with the read, write and execute rights (no mapping has both of
    /// the last two), in slot `destination`.
    /// From version 3.2 `pages` is anything up to `MEMORY_PAGES_MAX` (it was
    /// 512): `INVALID` above that, `NO_MEMORY` if the budget cannot pay. The
    /// object costs its pages and the pages that list them
    /// (`memory_cost`). The pages are taken and cleared 512 at a time: the
    /// caller can be preempted between. If the budget cannot pay while memory
    /// it paid for is still being freed (see `DELETE`), the call frees that
    /// first, in the same steps, and tries once more.
    pub const ALLOCATE: u64 = 8;
    /// (budget, pages, destination): a new budget holding pages taken from
    /// this one, in slot `destination`.
    /// The new capability has the source's rights and `rights::DESTROY`: the one
    /// who splits a budget off may destroy it. `FULL` past `budget::MAX_DEPTH`.
    /// A budget counts pages only: page tables, kernel objects and page lists
    /// are paid for from the same pages as memory objects (version 2.1; before
    /// it a share of "kernel pages" went with the pages).
    pub const SPLIT: u64 = 9;
    /// (budget, kind: one of `super::kind`, destination): a new object of that
    /// kind, in slot `destination`.
    /// The fourth word is 0 (since 5.0), else `INVALID`; for
    /// `kind::ENDPOINT` it holds the flags of `super::endpoint` (since 5.1).
    pub const CREATE: u64 = 10;
    /// (slot): drops that capability, and what its holder mapped through it.
    /// From version 3.0 the mappings are removed a bounded number at a time:
    /// the caller can be preempted between, and until the last is gone the
    /// capability is *being deleted*: it stays in its slot (which is
    /// `OCCUPIED`), every other call that names it answers `GONE`, and a
    /// `DELETE` of the slot by another thread carries on with the same work.
    /// The call answers when the capability is gone. What `MAP_INTO` put in
    /// other domains from it stays, and goes with the capability it was
    /// derived from (`REVOKE` of that one removes it).
    /// From version 3.2 the pages of a mapping are unmapped, and the pages of
    /// a memory object nothing names any more are freed, 512 at a time, the
    /// caller preempted between: the object is gone at once, its pages are
    /// *being freed*, still charged to its budget, and the call answers when
    /// they are free. Pages left being freed by a thread that was stopped
    /// are freed by the `DESTROY` of the budget, by the end of a domain
    /// that the budget pays for, or by the next `ALLOCATE` the budget cannot
    /// pay.
    /// `DELETE` of the capability to a thread that was made and never started
    /// does not free its place in the thread table: that is `THREAD_STOP`
    /// of it, or the end of its domain.
    pub const DELETE: u64 = 11;
    /// (slot, rights to keep, badge: 0 keeps the source's, destination): a new
    /// capability for the same object, in slot `destination`, with fewer
    /// rights, and a badge if the source has none. `GONE` if the object is
    /// destroyed, or a `REVOKE` has reached the source.
    pub const DERIVE: u64 = 12;
    /// () -> nanoseconds on the monotonic clock
    pub const CLOCK: u64 = 13;
    /// (endpoint | accept << 32 | base << 48, info, slots, deadline, m0..m3) ->
    /// (info, slots, -, -, m0..m3) of the reply. Sends, then waits for the
    /// answer, both until the deadline. The reply's capabilities go to the
    /// `accept` slots from `base` (see `RECEIVE`).
    pub const CALL: u64 = 14;
    /// As `CALL`, and returns only a status: waits only for a receiver.
    ///
    /// Of every message, an answer too: `GONE` if a capability in it has been
    /// deleted or a `REVOKE` has reached it by the time the message is
    /// delivered. Nothing of it is.
    pub const SEND: u64 = 15;
    /// (endpoint | reply << 16 | accept << 32 | base << 48, -, -, deadline) ->
    /// (info, slots, badge, m0..m3 at r4..r7). The receiver names a window of
    /// `accept` (at most `MAX_ACCEPT`) slots, `base` to `base + accept - 1`:
    /// the capability in position `k` of the message's slots lands in slot
    /// `base + k`, and the result's slots word says where each landed. A
    /// message with a capability in a position at or past `accept`, or whose
    /// slot in the window holds a capability when it is delivered, is not
    /// delivered: the sender gets `REFUSED` and the receiver goes on waiting.
    /// `INVALID` if `accept` is more than `MAX_ACCEPT` or the window is not
    /// all slots (`base + accept` above `SLOTS`). `GONE` if the endpoint is
    /// destroyed, from the step of the `DESTROY` that closes it on, as for a
    /// `SEND`.
    pub const RECEIVE: u64 = 16;
    /// (reply, info, slots, -, m0..m3): answers the caller bound to the reply.
    pub const REPLY: u64 = 17;
    /// `REPLY` then `RECEIVE`, with the arguments of both, in one call. One
    /// refused with `GONE` because its endpoint is destroyed has not answered
    /// the caller: `REPLY` still can. One whose answer moved away the last
    /// capability to receive from that endpoint has: the answer is given, and
    /// then the call answers `GONE` and takes no message (a `REPLY` after it
    /// answers `GONE` too).
    pub const REPLY_RECEIVE: u64 = 18;
    /// () -> (major, minor, features), as the words after the status: the
    /// ABI version of the kernel and a bitmap of `super::feature`. The major
    /// version changes only when the meaning of a call changes; call numbers
    /// are never reused. The minor version grows when calls are added. Programs
    /// check it once, at start.
    pub const VERSION: u64 = 19;
    /// (budget, domain, destination): a new thread of the domain the
    /// capability in `domain` names (`NO_SLOT`: the caller's own), stopped: it
    /// has no registers yet and never runs until `THREAD_START`. The
    /// capability in slot `destination` names it and has `rights::CONTROL`. The thread's object is paid
    /// for by the budget (its share of an object chunk, as an endpoint's is).
    /// A domain capability needs `rights::CONTROL` (`NO_CAPABILITY` if the
    /// slot holds none, `NOT_PERMITTED` without the right, `GONE` if the domain
    /// is ending or has ended). `NO_MEMORY` if the budget cannot pay or the
    /// kernel has no free thread slot. The domain argument is new in version
    /// 1.2: a program must pass `NO_SLOT` for its own domain, not zero.
    /// A thread made and never started keeps its place in the kernel's table
    /// until `THREAD_STOP` of it or the end of its domain, also if the
    /// capability to it is deleted (nothing can start it then): a program that
    /// makes threads and drops them unstarted uses up its share of the table
    /// (`LIMITS`), `NO_MEMORY` past it.
    pub const THREAD_CREATE: u64 = 20;
    /// (thread, entry, stack, argument): starts a stopped thread at `entry`,
    /// with `stack` as its stack pointer and `argument` in its first argument
    /// register, on the core that handles this call. Needs `rights::CONTROL`.
    /// The thread may be of any domain: the thread capability is the
    /// authority. `INVALID` if the thread is not stopped (started already), or
    /// if `entry` or `stack` is not an address of a program (in the thread's
    /// domain); `GONE` if the thread has ended, as every thread of a domain
    /// that is ending has.
    pub const THREAD_START: u64 = 21;
    /// (): ends the calling thread. It does not return. If it was the last
    /// thread of its domain that has been started, the domain ends as by
    /// `EXIT`; otherwise the rest of the domain runs on. The thread's slot is
    /// free for a new thread, and capabilities to it read as `GONE`.
    pub const THREAD_EXIT: u64 = 22;
    /// (thread): ends another thread of the caller's domain, whatever it is
    /// doing, and returns when it has stopped: if it was running on another
    /// core, only after that core has stopped it. Needs `rights::CONTROL`.
    /// `GONE` if the thread has ended already; `INVALID` if it is in another
    /// domain. A thread that stops itself does what `THREAD_EXIT` does.
    pub const THREAD_STOP: u64 = 23;
    /// (budget, name0, name1, destination): a new domain with an empty capability
    /// table, an empty address space and no threads. The two words are its name
    /// in the kernel's log lines, as `super::pack_name` packs it: up to
    /// `super::NAME_BYTES` of `a-z A-Z 0-9 _ -`, then zeroes. Anything else,
    /// both words zero included, names it `child`. The name is no authority and
    /// need not be unique. The capability in slot `destination` names it and has
    /// `rights::CONTROL` and `rights::READ`. The budget (which needs
    /// `rights::SPEND`) pays for the domain's page tables, for as long as the
    /// domain lasts, and for its object; it is not put in the new table: give
    /// the domain a budget with `DOMAIN_GIVE` if it is to allocate.
    /// `NO_MEMORY` if the budget cannot pay, memory has run out or the kernel
    /// has no free domain slot.
    pub const DOMAIN_CREATE: u64 = 24;
    /// (domain, slot here, slot there, rights, badge): puts in slot `there` of
    /// the domain's table a capability derived from the one in slot `here` of
    /// the caller's, with those of its rights that are in `rights`, and
    /// `badge` as `DERIVE` sets one. It is the source's child, so `REVOKE` of
    /// the source takes it back. Needs `rights::CONTROL` on the domain
    /// capability. `NO_CAPABILITY` if `domain` is not a domain capability or
    /// slot `here` is empty; `NOT_PERMITTED` without the right, for a reply
    /// object (which cannot be derived) or for a second badge; `INVALID` if
    /// `there` is not a slot; `OCCUPIED` if it is taken; `GONE` if the domain
    /// is ending or has ended, or a `REVOKE` has reached the source.
    pub const DOMAIN_GIVE: u64 = 25;
    /// (domain, memory, address, rights): maps the memory object in slot
    /// `memory` of the caller's table into the domain's address space, as
    /// `rights` says: `rights::READ`, alone or with one of `rights::WRITE` and
    /// `rights::EXECUTE`. The domain capability needs `rights::CONTROL`; the
    /// memory capability needs `rights::READ` and every right asked for. The
    /// domain's budget pays for page tables. A mapping in the caller's own
    /// domain goes with the capability, as `MAP`'s does. One in another domain
    /// is derived from the capability: deleting the capability leaves it,
    /// `REVOKE` of the capability removes it, and it goes with the domain.
    /// `INVALID` for rights without `READ`, with both `WRITE` and `EXECUTE`,
    /// or with any other bit; `NOT_PERMITTED` for more than the capability
    /// has; `BAD_ADDRESS` if the address is not page aligned, not program
    /// memory or already mapped; `NO_MEMORY` if its budget cannot pay for the
    /// page tables or the mapping's record (a domain holds as many mappings
    /// as its budget pays for: there is no `FULL` from version 3.0); `GONE`
    /// if it is ending or has ended, or the capability is being deleted or a
    /// `REVOKE` has reached it, and as `DESTROY` says. Executable pages are
    /// synchronised with the instruction cache when mapped, so write them before.
    pub const MAP_INTO: u64 = 26;
    /// (domain): ends the domain, as `EXIT` by one of its threads would: its
    /// capabilities are of no use at once, its threads are ended, and its
    /// address space goes when the last of them has stopped running. Needs
    /// `rights::CONTROL`. Ending the caller's own domain is `EXIT`, and does
    /// not return. Otherwise it returns when the capabilities that nothing is
    /// mapped or attached through are gone, but for those to memory of more
    /// than 512 pages and those to endpoints that regions still name, which
    /// may go later; `DOMAIN_INFO` says when the domain has gone. `GONE` if
    /// it is ending or has ended.
    pub const DOMAIN_END: u64 = 27;
    /// (domain) -> (state: `super::domain::state`, threads, how:
    /// `super::domain::how`): needs `rights::READ`. `threads` counts those
    /// started and not yet ended. It answers for as long as the capability
    /// exists, after the domain has ended and its slot has been used again.
    pub const DOMAIN_INFO: u64 = 28;
    /// (device control, physical base, pages, destination): the device
    /// registers there, in slot `destination`, as an object `MAP` and `MAP_INTO` map uncached and never
    /// executable, with the read and write rights. The control capability
    /// needs `rights::CONTROL`, as for the other two calls that make device
    /// objects. The kernel hands out only devices it knows cannot write
    /// memory (`docs/devices.md`): `NOT_PERMITTED` for anything else, RAM and
    /// the kernel's own devices among them; `INVALID` for a base that is not
    /// page aligned or a size of no pages or more than
    /// `super::device::MAX_PAGES`; `FULL` if part of the range is held
    /// already; `NO_MEMORY` if the kernel has no free device slot.
    pub const DEVICE_MEMORY: u64 = 29;
    /// (device control, line, destination): the interrupt line, in slot
    /// `destination`, with `rights::CONTROL`, masked until it is bound. A line is a GIC interrupt
    /// number on AArch64 and a global system interrupt on x86-64.
    /// `NOT_PERMITTED` for a line that is the kernel's, not there, or not of a
    /// device the kernel hands out; `FULL` if it is held already.
    pub const INTERRUPT_CREATE: u64 = 30;
    /// (device control, first port, count, destination): I/O ports, x86-64
    /// only, in slot `destination`, with the read and write rights, both of which the capability needs for
    /// its holder's domain to reach the ports. `INVALID` on a machine without
    /// port I/O, for no ports or past port 65535; `NOT_PERMITTED` and `FULL`
    /// as for `DEVICE_MEMORY`.
    pub const PORTS_CREATE: u64 = 31;
    /// (interrupt, notification, bits): the interrupt signals the
    /// notification with `bits`, is routed to the core this call is made on,
    /// and is unmasked. Replaces an earlier binding. The interrupt capability
    /// needs `rights::CONTROL`, the notification `rights::SIGNAL`. `INVALID`
    /// for no bits; `NOT_PERMITTED` for bits outside the badge of a badged
    /// notification capability. The binding ends, and the line is masked,
    /// when the interrupt capability used here is deleted or revoked (moved,
    /// it keeps the binding).
    pub const INTERRUPT_BIND: u64 = 32;
    /// (interrupt): unmasks a bound line that fired. Needs `rights::CONTROL`.
    /// `INVALID` if it is not bound. After this call the driver looks at its
    /// device once more: an edge that came while the line was masked may not
    /// be seen again.
    pub const INTERRUPT_ACK: u64 = 33;
    /// (target, endpoint, badge): where the faults of a thread, or of every
    /// thread of a domain that has none of its own, go. `target` is a slot
    /// holding a thread capability or a domain capability with
    /// `rights::CONTROL`; `endpoint` a slot holding an endpoint capability
    /// with `rights::SEND`, or `NO_SLOT` to remove what was set. `badge` is
    /// set on what the kernel keeps, as `DERIVE` sets one (zero keeps the
    /// capability's own). The kernel keeps a capability derived from the one
    /// given, for the thread or domain and not in any table: `REVOKE` of the
    /// one given, or of an ancestor, removes it, and if the endpoint closes it
    /// counts as none. `NO_CAPABILITY` if either slot holds nothing of the
    /// right kind; `NOT_PERMITTED` without the right, or for a second badge;
    /// `GONE` if the thread or domain is ending or has ended, or a `REVOKE` has
    /// reached the endpoint capability, and as `DESTROY` says. See
    /// `super::fault` for the message and the answer.
    pub const FAULT_HANDLER: u64 = 34;
    /// (budget): destroys the budget in the slot and every budget split from
    /// it, and everything they paid for (`docs/teardown.md`): their domains are
    /// ended, their threads stopped, their endpoints, notifications, reply
    /// objects, memory and devices destroyed, and the pages go back to the
    /// budget this one was split from. Capabilities to what was destroyed stay
    /// in their slots and answer `GONE`; `DELETE` frees the slot. Needs
    /// `rights::DESTROY`. `NOT_PERMITTED` without it, and for a budget that was
    /// not split from another (the root budget); `GONE` if it is destroyed
    /// already. From the start nothing more can be charged to it or to a budget
    /// split from it, and calls that would add to it answer `GONE`; so do
    /// calls that would add to something it paid for, or to a device one of
    /// its domains claimed: a mapping or a DMA window of it, a device attached
    /// to a DMA space, memory or an endpoint given to a region, an endpoint
    /// set as a fault handler.
    ///
    /// The caller does the work, in steps it can be preempted between, and the
    /// call returns when it is all done. If the caller ends half way, the
    /// budget stays dying, and calling `DESTROY` on it again (by any holder of
    /// the right) finishes. If the budget pays for the caller's domain or
    /// thread, the call does not return: the caller ends with it, after the rest
    /// is gone.
    pub const DESTROY: u64 = 35;
    /// (context, level, core, budget, period): what the scheduling context in
    /// the slot is (`docs/realtime.md` 7c), and its core; `super::NONE` as
    /// the core is the caller's. The fourth and fifth words are its CPU
    /// budget and its period in nanoseconds: the thread that runs on it does
    /// so for at most the budget in each period and then waits for the next.
    /// Since 5.0 both are required, and the three words after them are 0. A
    /// level of `1..=super::sched::LEVELS` is a place in the driver band,
    /// above every reservation; `super::sched::RESERVATION` (0) is a
    /// reservation, scheduled earliest deadline first. A thread bound to it
    /// takes level and core at once. A new budget, period, core or class
    /// (band or reservation) starts a period at the context's zero-lag time,
    /// its period's end less what is left of the budget at the budget's rate:
    /// at once if the context is not ahead of its rate, and until then its
    /// thread waits. (For a thread running on another core that time is
    /// known once that core has charged it.) Needs `rights::CONTROL`.
    /// `NOT_PERMITTED` for a level above the ceiling of the caller's domain,
    /// or of the bound thread's; `INVALID` for a level out of range, a word
    /// that must be 0, a core the kernel does not run, a period outside
    /// `super::sched::PERIOD_MIN_NS` to `PERIOD_MAX_NS`, or a budget below
    /// `BUDGET_MIN_NS` or above the period.
    ///
    /// Since 3.5 a context is admitted to its core (`docs/realtime.md` 7b)
    /// by this call, and since 5.0 paid for by it: what its core counts,
    /// budget over period and for a reservation the kernel's longest hold
    /// with the budget, is taken from the CPU share of the caller's domain,
    /// whoever set the context before getting its own back, until the
    /// context goes.
    /// `NOT_ADMITTED` if the core cannot promise it beside what it has
    /// promised, or the caller's share does not cover it. What a context had
    /// ahead of its rate stays counted until its zero-lag time (up to two of
    /// the longest periods), so a change can be refused only because the old
    /// rate still counts, and be admitted later. Numbers replaced before
    /// their first period began have had nothing and are not counted. Refused,
    /// the context is as it was.
    ///
    /// The kernel records what ran before a waiting change for 4 contexts of
    /// each paying domain at a time. With none free, the whole old rate is
    /// counted beside the new until its zero-lag time, so `NOT_ADMITTED` can
    /// answer a change, a lowering too, that would else be admitted.
    pub const CONTEXT_SET: u64 = 36;
    /// (context, thread): binds the scheduling context to the thread, which
    /// then runs at its level or deadline, on its core only; `super::NONE` as
    /// the thread unbinds it, which makes its thread best-effort again. The
    /// third word is 0. Needs `rights::CONTROL` on both. `INVALID` for a
    /// context never set; `FULL` if the context has another thread or the
    /// thread another context; `NOT_PERMITTED` above the ceiling of the
    /// thread's domain (a reservation is above none); `GONE` if the thread
    /// has ended. A context whose last capability goes, or whose budget is
    /// destroyed, is unbound. Since 5.0 it takes nothing from a share.
    /// Unbinding a thread that is running on another core uses up the rest
    /// of the budget of its period.
    pub const CONTEXT_BIND: u64 = 37;
    /// (domain, priority): the highest level of the driver band the domain's
    /// threads may have, `super::sched::BEST_EFFORT` to `super::sched::LEVELS`
    /// (16 since version 5.0). A new domain's is
    /// `BEST_EFFORT`. Needs `rights::CONTROL` on the domain capability.
    /// Since version 5.1 (approved 2026-12-30) this is the highest level a domain can give
    /// its own threads; a thread serving a donating endpoint runs at its
    /// caller's level while it serves.
    /// `NOT_PERMITTED` above the caller's own domain's; `INVALID` above
    /// `LEVELS`; `GONE` if the domain is ending or has ended. Threads above a
    /// lowered ceiling are lowered to it at once.
    ///
    /// Version 3.5: (domain, priority, share). `share` is the CPU the
    /// contexts the domain sets may be promised (since 5.0; before, those
    /// bound to its threads), in parts per million of one core (`super::sched::SHARE_WHOLE`), over all
    /// cores. It is split off the caller's own share while the domain
    /// lives, and comes back when it ends or the share is lowered. A new
    /// domain's is 0, with which it can set no context. A share is guaranteed
    /// CPU with any ceiling, 0 included: the domain sets reservations.
    /// `NOT_ADMITTED` for more than the caller has left, or less than the
    /// domain has spent; `NOT_PERMITTED` to change a share another domain
    /// gave (pass it as it is to change only the priority).
    ///
    /// Since 5.0, when a domain ends before one it gave a share to, its own
    /// giver becomes that domain's: it may change the share, if it holds a
    /// capability to the domain with `CONTROL`, and has it back when the
    /// domain ends. The part of an ended domain's share held by
    /// contexts others still hold, or still leaving (`CONTEXT_SET`), comes
    /// back to the giver later, as those contexts go or their time passes.
    /// The fourth word is 0 (since 5.0), else `INVALID`.
    pub const DOMAIN_CEILING: u64 = 38;

    // Version 2.2: entropy and wall-clock time (`docs/entropy-and-time.md`).
    // None of the four reads or writes the caller's memory: bytes travel in
    // the argument and result words.

    /// (entropy, flags: `super::entropy::ALLOW_WEAK` or 0) -> (quality: bits
    /// of `super::entropy::quality`, w0..w3): 32 bytes from the kernel's
    /// generator, as four words. Needs `rights::READ`. While the generator has
    /// not been seeded from a source the kernel credits, the call answers
    /// `status::NOT_READY` (with the quality word, and no bytes) unless
    /// `ALLOW_WEAK` is passed, in which case it answers bytes that an attacker
    /// may be able to predict, and the quality word lacks `SEEDED`. It never
    /// waits. `INVALID` for any other flag.
    pub const ENTROPY_READ: u64 = 39;
    /// (entropy, length | credit << 32, w0..w3): mixes the first `length` (at
    /// most 32) bytes of the four words into the kernel's pool; what a driver
    /// for a hardware generator calls. Needs `rights::WRITE`. Mixing can only
    /// add to what the pool holds, never take away. `credit` is how many bits
    /// of entropy the caller vouches for, at most eight a byte: more than 0
    /// needs `rights::CONTROL` too, and counts towards seeding. `INVALID` for
    /// a length over 32 or a credit over eight bits a byte, and for anything
    /// but zero in the bytes of the words past `length` or in the two
    /// argument words after them, which are kept for later use.
    pub const ENTROPY_ADD: u64 = 40;
    /// (clock) -> (wall, monotonic, info: bits of `super::time`, boot, bound,
    /// zone, standing): the
    /// wall-clock time, in nanoseconds of UTC since 1970-01-01T00:00:00 not
    /// counting leap seconds (Unix time); what `CLOCK` read at the same
    /// moment; where the time came from and how many times it was set; and
    /// the wall-clock time at which the monotonic clock read 0, as now
    /// believed. Needs `rights::READ`. `NOT_READY` if the machine has no
    /// clock the kernel reads and none was set. The last three words are of
    /// version 6.1 (`bound`, a zone word, `super::time::standing`); each is 0,
    /// which says nothing is known, on a kernel before it.
    pub const TIME_READ: u64 = 41;
    /// (clock, wall): sets the wall-clock time to `wall` (as `TIME_READ`
    /// gives it) at this moment. Needs `rights::WRITE`, which a time service
    /// holds and readers do not. The clock steps, forwards or backwards;
    /// `TIME_READ`'s info counts the steps. The monotonic clock is not
    /// affected. `INVALID` for a time before `super::time::EARLIEST`, or of
    /// 2^63 ns or more (the year 2262), which the clock could not carry.
    pub const TIME_SET: u64 = 42;

    // Version 3.4: CPU budgets (`docs/realtime.md` section 7a).

    /// (context, notification, bits): from now on each overrun of the
    /// context (its thread used up its budget before its period ended, and
    /// waits for the next) signals `bits` on the notification, as `SIGNAL`
    /// would; `super::NONE` as the notification ends that. Needs
    /// `rights::CONTROL` on the context and `rights::SIGNAL` on the
    /// notification; a badge on the notification capability limits the bits
    /// (`NOT_PERMITTED`). `INVALID` for no bits.
    /// The fourth word is 0 (since 5.0), else `INVALID`.
    pub const CONTEXT_NOTIFY: u64 = 43;
    /// (context) -> (overruns, misses, used, periods, budget, period, left):
    /// what the context's account says. `overruns` counts the times its
    /// thread was made to wait for its next period, `misses` the periods
    /// that ended with budget left although its thread wanted the CPU for
    /// all of them, `used` the nanoseconds charged to it, `periods` how many
    /// periods have begun; then its budget and period as set, and what is
    /// left of the budget in this period. Any capability to the context
    /// reads it. While a change waits for its first period (`CONTEXT_SET`),
    /// budget and period are the new ones and `left` is 0.
    /// The second word is 0 (since 5.0), else `INVALID`.
    pub const CONTEXT_INFO: u64 = 44;

    // PCI functions and DMA (`docs/iommu.md` sections 11 and 12, and
    // `super::dma`), version 3.3. The numbers begin at 48: 43 to 47 were
    // left for calls added at the same time (43 and 44, above).

    /// (control, index, bar, which) -> address, ids, state, and then either a
    /// BAR or a virtio region. `which` zero is the answer every caller passed
    /// before version 3.7, and it is unchanged: address, ids, state, base,
    /// pages, faults. `which` 1, 2, 3 or 4 asks for the virtio common, notify,
    /// ISR or device structure. Those four result words are then its BAR
    /// number, its offset, its length, and (for notify) the multiplier
    /// `queue_notify_off` is multiplied by; the other three leave that word
    /// zero. A length of zero means the function has no structure of that
    /// kind, or the first one does not fit in the BAR it names, or, before a
    /// claim, that the function is not one the kernel answers for: not a
    /// virtio endpoint, or one that may not be handed out. The region does not
    /// require the claim.
    ///
    /// With `which` 5, since 4.3: the function's shared group
    /// (`docs/iommu.md` 11.10), in `bar`, `offset`, `length` and the word
    /// after it: the group's number, how many functions it has (0 if it is in
    /// none, and then all four are 0), which of them are held off (switched
    /// off for this boot, also once the group is marked `GROUP_CHANGED`) and which are claimed now, both as a mask with bit
    /// n for function number n. A `which` above 5 is `INVALID`.
    ///
    /// With `which` zero: the `index`-th PCI function the kernel found at boot
    /// (`INVALID` past the last), for the holder of the device control
    /// capability. `address`
    /// is `segment << 16 | bus << 8 | device << 3 | function`; `ids` is the
    /// vendor (16 bits), the device (16), the class code (24) and the
    /// revision (8), from the low bits up; `state` is `dma::quality` bits and,
    /// above `dma::quality::REASON_SHIFT`, why the function is not handed
    /// out (`dma::reason`, 0 if it is); `base` and `pages` are its memory BAR
    /// number `bar` (0 to 5), measured when it is handed out and given only
    /// while a program holds it (0 before, and if there is none), and what
    /// `DEVICE_MEMORY` takes once the function is claimed; `faults` is how
    /// many of its requests the IOMMU has refused since boot.
    pub const PCI_INFO: u64 = 48;
    /// (control, address, destination, accept) -> quality: a capability for the PCI
    /// function at `address`, with `rights::CONTROL`, and the mark on it
    /// (`dma::quality`): `CONFINED` (its DMA goes through an IOMMU and
    /// reaches only the windows of the space it is attached to; nothing
    /// until then), with `WEAKER` if nothing confines the interrupts it can
    /// raise, or `TRUSTED` (no IOMMU, named in the boot option: it reaches
    /// all of memory). `INVALID` for no such function, `NOT_PERMITTED` for
    /// one that is not handed out (`PCI_INFO` says why), `FULL` if it is held
    /// already. A function is held once a boot: after its capability goes it
    /// is `SPENT`, because nothing resets it.
    ///
    /// Since 4.3: a function marked `SHARED` is one of several that may reach
    /// each other without the IOMMU seeing it. The claim switches the others
    /// off for the boot, and no other of them is handed out. It is given only
    /// if `accept` has `dma::accept::SHARED`, else `NOT_PERMITTED`: a program
    /// that does not know the mark does not get such a function. Any other bit
    /// of `accept` is `INVALID`.
    ///
    /// Since 4.3 a USB xHCI is also `NOT_PERMITTED`, with nothing written to
    /// it, if its registers do not show that the firmware has let it go, and
    /// so is a function whose claim would switch such a controller off.
    pub const PCI_CLAIM: u64 = 49;
    /// (budget, destination): a DMA space with no window, with
    /// `rights::CONTROL`, paid for by `budget` (two pages, and up to four for
    /// each window's tables). `FULL` if there are `dma::SPACES` already.
    pub const DMA_CREATE: u64 = 50;
    /// (space, device): attaches the function in `device` to the space: it
    /// may master the bus, and reaches the space's windows and nothing else.
    /// One function a space and one space a function, `OCCUPIED` otherwise;
    /// `REFUSED` for a `TRUSTED` function. It is detached when either
    /// capability's object goes.
    /// Since 4.3, for a `SHARED` function its group is read again first:
    /// `NOT_PERMITTED` if it changed (the function then stays cut off,
    /// `dma::reason::GROUP_CHANGED`), and `INVALID` if a window of the space
    /// lies on the addresses of the function's own memory BARs.
    /// `NOT_PERMITTED` also if, behind a root port, the port or the function
    /// no longer reads as at the claim: nothing behind the port is handed out
    /// or attached again this boot. `GONE` as `DESTROY` says.
    pub const DMA_ATTACH: u64 = 51;
    /// (space, memory, address, access): makes a window: the whole of the
    /// memory object in `memory` (RAM, of at most `dma::WINDOW_PAGES` pages)
    /// at device address `address`, for the device to read
    /// (`dma::access::READ`, needs `rights::READ`) or read and write
    /// (`dma::access::WRITE`, needs `rights::WRITE` too). `INVALID` for an
    /// address not page aligned, a window that would end above
    /// `dma::ADDRESS_LIMIT` or touch `dma::INTERRUPTS`, or an object too
    /// large; `OCCUPIED` if it would overlap a window; `FULL` at
    /// `dma::WINDOWS` windows; `GONE` if a `REVOKE` has reached the capability
    /// in `memory`. The window keeps the memory, and goes with
    /// the capability in `memory` (`DELETE`, `REVOKE` of an ancestor, the
    /// domain's end), with `DMA_UNMAP`, and with the space. Whichever way,
    /// the device can no longer reach the pages before they are used again.
    /// Since 4.3, `INVALID` also for a space whose function is `SHARED` and a
    /// window that lies on the addresses of that function's own memory BARs:
    /// its transfer could end at a register instead of memory. `GONE` as
    /// `DESTROY` says.
    pub const DMA_MAP: u64 = 52;
    /// (space, address): removes the window that begins at `address`;
    /// `INVALID` if none does.
    pub const DMA_UNMAP: u64 = 53;
    /// (device) -> quality, faults, windows: the mark on the function in
    /// `device` now (`dma::quality`, with `ATTACHED` and `FAULTS_OFF` as they
    /// are), how many of its requests the IOMMU has refused, and how many
    /// windows the space it is attached to has.
    pub const DMA_INFO: u64 = 54;
    /// (device, memory, page) -> address: the physical address of page
    /// `page` of the memory object in `memory` (needs `rights::READ` and
    /// `rights::WRITE`), for the holder of a `TRUSTED` function, whose device
    /// is given physical addresses because nothing translates for it.
    /// `NOT_PERMITTED` for any other function.
    pub const DMA_PHYSICAL: u64 = 55;
    /// (start, end, resume): the calling domain's recovery range, of which
    /// it has one (version 3.6, `docs/ipc.md` 4.15). From now on, when a
    /// thread of the domain takes a memory fault reading or writing while
    /// its instruction pointer is in `start..end`, the kernel does not stop
    /// the thread, tell its fault handler or end the domain: the thread
    /// runs on at `resume`, with the address it could not reach in its
    /// first argument register (x0 on AArch64, rdi on x86-64), the pager
    /// failure cause or zero in the second (x1 or rsi), and every other
    /// register as the fault left it. It is how a service copies from
    /// memory a client pays for, which goes when the client does: the copy
    /// routine is the range, and where it resumes returns an error.
    ///
    /// The kernel does not ask what the address was: a mapping that has
    /// gone has left nothing to ask, so every data fault in the range
    /// recovers, a write to a page that is mapped read-only among them, and
    /// the routine in the range must touch only memory whose loss it means
    /// to survive. A recovered fault says that a byte could not be reached,
    /// not that a mapping has gone. A recovered fault reaches no fault
    /// handler; the kernel counts them for the domain. (Faults of a region
    /// with a pager go to the pager first, and recover
    /// only if the pager fails them: `docs/filesystem.md` 12.4.) A fault fetching an instruction, an
    /// illegal instruction or a breakpoint in the range is a fault as ever.
    ///
    /// A second call replaces the range; all three words zero removes it.
    /// `INVALID` if `start` is not below `end`; `BAD_ADDRESS` if the range
    /// or `resume` is not in program memory. Needs no capability.
    pub const RECOVER: u64 = 56;
    /// (budget, start, blocks, write, destination): a new range, a root, in
    /// slot `destination` (version 3.8, `feature::RANGE`). `write` is 0 or 1.
    /// `blocks` is not zero, and `start + blocks` does not wrap: otherwise
    /// `INVALID`. It costs no pages of its own, only its share of a chunk,
    /// paid by the budget (`rights::SPEND`). The capability has `rights::READ`.
    /// `RANGE_INFO` of a root answers that object's own id, packed with the
    /// generation in the high 32 bits and the index in the low 32. That word
    /// is never zero. The kernel does not know which device a root names.
    pub const RANGE_CREATE: u64 = 57;
    /// (range, start, blocks, write, destination): a new range inside the one
    /// in `range`, in slot `destination`. It may not leave the parent. A
    /// writable child of a read-only parent is `NOT_PERMITTED`. `blocks` of
    /// zero, a `write` other than 0 or 1, or a range that wraps or leaves the
    /// parent is `INVALID`. The child names the parent's origin: a root's own
    /// packed id, or the origin the parent already names. Needs `rights::READ`.
    /// Paid for by the budget that paid for the parent.
    pub const RANGE_DERIVE: u64 = 58;
    /// (range) -> (start, blocks, write, origin). `origin` is the packed id of
    /// the root this range was derived from, or this object's own packed id
    /// when it is a root. Needs `rights::READ`.
    pub const RANGE_INFO: u64 = 59;
    /// (function, destination, how): an interrupt the function raises by a
    /// message, in slot `destination` (version 3.9, `feature::MESSAGE`).
    /// `how` (version 5.2) is `message::DEFAULT` (0: MSI-X if the function has
    /// it, else MSI) or `message::MSI` (1: MSI only; a function without it is
    /// `NOT_PERMITTED`, nothing programmed). Any other value is `INVALID`.
    /// A function has one message at a time: delete the interrupt of the first
    /// `MESSAGE` before asking again (dropping either turns off the function's
    /// MSI and MSI-X both).
    /// The kernel writes one interrupt-table entry that accepts only that
    /// function's requester ID, and programs the function's MSI or MSI-X
    /// capability. `INTERRUPT_BIND` and `INTERRUPT_ACK` are the same as for
    /// a line. `NOT_PERMITTED` when the machine does not remap interrupts,
    /// or the function has no message capability. Needs `rights::CONTROL`
    /// on the function.
    pub const MESSAGE: u64 = 60;

    /// Pager M1 calls (docs/pager.md). Available with feature::REGIONS.
    /// (domain, address, pages, ceiling, deadline, destination).
    /// The deadline is a relative interval in ns, or NEVER.
    pub const REGION_CREATE: u64 = 61;
    /// (region, source0, source1, endpoint, badge). NO_SLOT omits a source.
    /// `GONE` if the endpoint is closed or a `REVOKE` has reached a source or
    /// the endpoint, and as `DESTROY` says; what was attached before stays.
    pub const REGION_ATTACH: u64 = 62;
    /// (region, page, source, object_page, count, access). Count is 1..=512.
    pub const REGION_MAP: u64 = 63;
    /// (region, page, count) -> (done). Repeat with the same range while done is zero.
    pub const REGION_UNMAP: u64 = 64;
    /// (domain, notification, bits): when the domain reaches `ENDED` (what
    /// `DOMAIN_INFO` answers once its threads, capabilities, address space and
    /// slot have all gone), the kernel signals `bits` on the notification, as
    /// `SIGNAL` would, once; the registration is then spent. `super::NONE` as
    /// the notification takes the registration back. Needs
    /// `rights::CONTROL` on the domain capability and `rights::SIGNAL` on the
    /// notification capability; a badge on the latter limits the bits
    /// (`NOT_PERMITTED`). `INVALID` for no bits. A domain that has ended
    /// already (the capability still names it) signals at once, so an end is
    /// never missed whenever the call is made. Each domain holds one
    /// registration, owned by the domain that made it: that domain may
    /// replace or clear it, and any other caller gets `NOT_PERMITTED` until
    /// the owner has ended. It lapses without a signal when the owner begins
    /// to end (a domain registering on itself loses it so) or the
    /// notification is destroyed. An unbadged `SIGNAL` capability allows any
    /// bits, as for `CONTEXT_NOTIFY` and the unmap notice of `MAP`. The
    /// registration is the kernel's own: it survives `REVOKE` or `DELETE` of
    /// the capability it was made with (unlike an unmap notice, it costs no
    /// reference and no record), and ends only with the notification. `NO_CAPABILITY` if `domain` is not a
    /// domain capability or `notification` is not a notification capability.
    pub const DOMAIN_NOTIFY: u64 = 65;
    /// (capability, length, bytes 0..8, bytes 8..16) -> (taken, cut).
    /// Since 4.4: writes to the serial port the kernel's log goes to, so that
    /// a program's lines and the kernel's stay whole (`docs/terminal.md`).
    /// `capability` must be for that port, with `rights::WRITE`: the I/O
    /// ports that hold it on a PC, its registers on Arm; else `NO_CAPABILITY`
    /// (or `NOT_PERMITTED`, `GONE`). The bytes are the little-endian words,
    /// `length` of them, at most `serial::WRITE_MAX`, else `INVALID`; no
    /// memory of the caller is read. The call waits neither for the port nor
    /// for another core's line: it writes what the transmit FIFO takes now and
    /// answers how many bytes that was, which may be 0, and is while the
    /// kernel or another call is writing. `cut` is 1, and nothing is written,
    /// if the kernel has written since the caller's last bytes while they had
    /// not ended their line: the kernel ended the line first, and the caller
    /// may want to write it again. It is said once.
    ///
    /// When to try again: the port's transmit interrupt, or the kernel's
    /// signal. To whatever notification and bits the port's interrupt is bound
    /// (`INTERRUPT_BIND`), the kernel signals them after a refusal for a busy
    /// writer, once it is done, and after it has ended an unfinished line, so
    /// that a call with `length` 0 may ask and the line be written again. The
    /// line itself is neither masked nor counted, and `INTERRUPT_ACK` of it
    /// changes nothing. A program that expects only its device must take such
    /// a signal as it does an interrupt with no cause.
    pub const CONSOLE_WRITE: u64 = 66;
    /// (reply): what became of the call the reply object answers, as bits of
    /// `super::reply` (version 5.1, `feature::DONATION`;
    /// `docs/realtime.md` 9). `NO_CAPABILITY` for anything but a reply
    /// object. Any thread of the domain that holds the capability may ask;
    /// `LENT` and `WITHDRAWN` are about the calling thread.
    pub const REPLY_INFO: u64 = 67;
    /// (print, address, length) -> taken: writes the text of the caller's
    /// memory to the kernel's console, through a capability for the print
    /// service with `rights::WRITE` (version 6.0; `docs/design-write-capability.md`).
    /// `print` names a `Service` capability: `NO_CAPABILITY` for anything
    /// else, `NOT_PERMITTED` without `WRITE`. At most `print::MAX` (256) bytes;
    /// `BAD_ADDRESS` for more, or for memory that is not the caller's. A
    /// badged capability's text goes out as lines of its own: see `print`.
    /// The first result word is how many bytes the call took, and it may be
    /// fewer than asked: with a badge the text up to and including the first
    /// line break, or all of it if there is none; with none, all in this kernel. The caller
    /// sends the rest with the next call (a kernel may take fewer bytes a call
    /// without a new ABI); a count of 0 for text that is not empty is an error.
    /// Empty text takes 0. Anything but printable ASCII, tab and newline is
    /// written as `?`. A badged line that does not end in a newline stays open:
    /// the next call with the same badge goes on in it, with no tag, until
    /// anyone else writes or the line has 256 bytes of text, when the call that
    /// reaches 256 takes only what is left and the next starts a line with its
    /// name. A program started by a supervisor prints under the supervisor's
    /// badge, and a line of one of them can go on another's open line.
    pub const PRINT: u64 = 68;
    /// (budget, set, domains, threads, dma) -> (left, total): what a budget
    /// may take of the kernel's fixed tables (version 6.0; `docs/design-program-limits.md`).
    /// `left` and `total` are words of three counts, a byte each (domains,
    /// then threads, then DMA spaces: `super::limits`), as are the three words given.
    /// With `set` 0 it reads them: needs `rights::SPEND`. With `set` 1 it sets the
    /// totals to the three words given, moving the difference between the budget
    /// and the one it was split from, in one step: needs `rights::DESTROY`, which
    /// the one that split it has and a program given only `SPEND` does not, so a
    /// program cannot raise its own limit, nor that of a budget it splits off
    /// beyond what it has. `NO_MEMORY` if the parent has less than the budget
    /// is to gain, or the budget has used more than the new total; `NOT_PERMITTED`
    /// for a budget that was not split from another or has no share of its own
    /// (a kernel without `feature::LIMITS` has none); `INVALID` for `set` above 1,
    /// a count above 255, or words past the fifth that are not 0; `GONE` if the
    /// budget is being destroyed.
    ///
    /// In a kernel with the shell a budget split off is given `limits::DEFAULT`
    /// of them, taken from its parent's, or what its parent has if that is
    /// less; other kernels give it a copy of its parent's total and take none
    /// (`set` then answers `NOT_PERMITTED`). A domain, thread or DMA space past
    /// what its budget has left is refused with `NO_MEMORY`: the status a full
    /// table of domains or threads gave before; a full table of DMA spaces still
    /// answers `FULL`.
    pub const LIMITS: u64 = 69;

    /// (clock, wall, source, bound, zone): `TIME_SET` that says where the time
    /// came from and how good it is (version 6.1, feature
    /// `super::feature::TIME_QUALITY`). The same right, `rights::WRITE`.
    ///
    /// `source` is `super::time::source::SET` (a person typed it), `NETWORK`,
    /// `UNPROVEN` or `ZONE`; the sources of a boot reading are the kernel's and
    /// are refused. `bound` is how far off the time may be, in nanoseconds, or
    /// `super::time::BOUND_UNKNOWN`; the kernel grows it with age. `zone` is a
    /// zone word (`super::time::zone_word`), `ZONE_CLEAR`, or 0 to leave the
    /// zone as it is; with source `ZONE` there must be one afterwards. The
    /// clock steps and counts the step as for `TIME_SET`.
    ///
    /// With `wall` 0, only the zone changes: `source` and `bound` are 0 and
    /// `zone` is not; the time, its source and the count of steps stay.
    /// `NOT_READY` if there is no time to keep. The zone of a time with source
    /// `ZONE` was used to work it out and is not changed this way: set the
    /// time again with the new zone, in one call (source `ZONE` with both).
    ///
    /// `INVALID` for anything else, a time `TIME_SET` does not take, or a
    /// nonzero word past the fifth.
    pub const TIME_SET_FROM: u64 = 70;
}

/// `call::PRINT`.
pub mod print {
    /// The most bytes one call may be given, with a badge or without. A call
    /// may take fewer: its answer says how many.
    pub const MAX: usize = 256;
    /// What the kernel writes before a badged call's text: `[`, the badge's
    /// bytes from the low one up to the first 0 or 8 of them (a byte that is
    /// not printable ASCII as `?`), `] `.
    pub const TAG_MAX: usize = 11;

    /// The badge that makes the tag `name`: its first 8 bytes.
    pub fn badge(name: &str) -> u64 {
        let mut bytes = [0; 8];
        let length = name.len().min(8);
        bytes[..length].copy_from_slice(&name.as_bytes()[..length]);
        u64::from_le_bytes(bytes)
    }
}

/// Flags of an endpoint, the fourth word of `call::CREATE` of
/// `kind::ENDPOINT` (version 5.1). Any other bit, and any bit
/// for another kind, is `INVALID`.
pub mod endpoint {
    /// A call through it lends the caller's scheduling context to the thread
    /// that receives it (`docs/realtime.md` 9). `RECEIVE` and `REPLY_RECEIVE`
    /// on it by a thread with no context of its own are `INVALID`, before
    /// anything is done. A server that ends answers `GONE` to every call it
    /// took through one and had not answered when it last received.
    ///
    /// A caller cannot tell a donating endpoint from another: one that does
    /// not trust the server sets a deadline on its call. A message received
    /// through one without `super::info::LENT` came with no context (its
    /// caller had none to lend), and may leave the server running as best
    /// effort.
    pub const DONATING: u64 = 1;
}

/// What `call::REPLY_INFO` says (version 5.1): how things stood as it was
/// asked. Another core may have changed them by the time the answer is read.
pub mod reply {
    /// A caller waits for the answer.
    pub const BOUND: u64 = 1;
    /// The calling thread runs on that caller's context now.
    pub const LENT: u64 = 2;
    /// It did, and the kernel took the context back.
    pub const WITHDRAWN: u64 = 4;
}

/// Not part of the ABI: the one call that only a kernel built to measure (its
/// `bench` feature) answers. Its first argument says what is asked.
pub mod bench {
    pub const CALL: u64 = 0xbe4c_0000;
    /// Print the lock and shootdown totals so far.
    pub const MARK: u64 = 0;
    /// (on): switch off the shootdown accounting on returns to a loaded domain.
    pub const ENTER_OFF: u64 = 1;
    /// (pages): time TLB invalidations of that many pages (AArch64).
    pub const TLBI: u64 = 2;
    /// (case | cores << 8 | round << 16, rate, p50, p99, late, worst, trip):
    /// keep what a run measured, for the report a PC shows and saves.
    pub const RECORD: u64 = 3;
    /// Every case ran.
    pub const DONE: u64 = 4;
    /// (index, value): a figure of the PC's probe, core 0's.
    pub const PROBE: u64 = 5;
    /// The cases' names, by the number `RECORD` gives.
    pub const CASES: [&str; 10] = [
        "spin-own",
        "null-own",
        "null-shared",
        "null-own-off",
        "null-shared-off",
        "pagein",
        "unmap-1",
        "unmap-16",
        "unmap-512",
        "delete-16",
    ];
}

/// `call::CONSOLE_WRITE`, and what a byte stream to a terminal is in the
/// middle of.
pub mod serial {
    /// The most bytes of one write.
    pub const WRITE_MAX: usize = 16;

    /// Between characters, or inside an escape sequence or a character of
    /// several bytes.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Within {
        #[default]
        Nothing,
        /// After `ESC`, and any intermediate bytes.
        Escape,
        /// After `ESC [`, until the final byte.
        Control,
        /// An `ESC ]`, `P`, `X`, `^` or `_` string, until `BEL` or `ESC \`.
        String,
        /// An `ESC` inside such a string.
        StringEnd,
        /// The first byte of a C1 control written as a character (`U+0080` to
        /// `U+00BF` begin with it), some of which open a sequence.
        C1,
        /// A UTF-8 character with this many bytes to come.
        Character(u8),
    }

    impl Within {
        /// Whether an escape sequence is open: one that would take what is
        /// written next for its own.
        pub fn escaped(self) -> bool {
            !matches!(self, Within::Nothing | Within::Character(_) | Within::C1)
        }

        /// What `byte` leads to.
        pub fn after(self, byte: u8) -> Within {
            use Within::*;
            // CAN and SUB end any sequence; ESC starts one anew.
            match (self, byte) {
                (_, 0x18 | 0x1a) => Nothing,
                (String, 0x1b) => StringEnd,
                (String, 0x07) => Nothing,
                (String, _) => String,
                (_, 0x1b) => Escape,
                (Escape, b'[') => Control,
                (Escape, b']' | b'P' | b'X' | b'^' | b'_') => String,
                // A control byte inside a sequence is carried out, and the
                // sequence goes on.
                (Escape | Control, 0..0x20 | 0x7f) => self,
                (Escape, 0x20..=0x2f) => Escape,
                (Escape, _) => Nothing,
                // `ESC` ends the string and begins a sequence of its own.
                (StringEnd, _) => Escape.after(byte),
                (C1, 0x9b) => Control,
                (C1, 0x90 | 0x98 | 0x9d | 0x9e | 0x9f) => String,
                (C1, 0x80..=0xbf) => Nothing,
                (Control, 0x40..=0x7e) => Nothing,
                (Control, _) => Control,
                (Character(left), 0x80..=0xbf) if left > 1 => Character(left - 1),
                (Character(_), 0x80..=0xbf) => Nothing,
                (_, 0xc2) => C1,
                (_, 0xc0..=0xdf) => Character(1),
                (_, 0xe0..=0xef) => Character(2),
                (_, 0xf0..=0xf7) => Character(3),
                _ => Nothing,
            }
        }
    }
}

/// PCI functions and DMA: `call::PCI_INFO` to `call::DMA_PHYSICAL`
/// (`docs/iommu.md`).
pub mod dma {
    /// The mark on a PCI function: what confines it, and its state.
    pub mod quality {
        /// Its DMA goes through an IOMMU the kernel drives.
        pub const CONFINED: u64 = 1;
        /// Nothing confines the interrupts it can raise: a device that
        /// writes to the interrupt address range can raise any vector on any
        /// core (`docs/iommu.md` section 3). Its memory access is confined.
        pub const WEAKER: u64 = 2;
        /// No IOMMU: named in the boot option, it reaches all of memory, and
        /// its driver is trusted as the kernel is.
        pub const TRUSTED: u64 = 4;
        /// It faulted so often that its faults are no longer recorded.
        pub const FAULTS_OFF: u64 = 8;
        /// A program holds it.
        pub const CLAIMED: u64 = 16;
        /// It was held since boot and cannot be reset: not handed out again.
        pub const SPENT: u64 = 32;
        /// It is attached to a DMA space.
        pub const ATTACHED: u64 = 64;
        /// Confined, and other functions that share its isolation group are
        /// switched off for its sake (`docs/iommu.md` 11.10). What confines it
        /// from memory is as for `CONFINED`; what keeps it from them is only
        /// that they are off. Since 4.3.
        pub const SHARED: u64 = 128;
        /// Above this many bits of `PCI_INFO`'s state: a `reason`.
        pub const REASON_SHIFT: u32 = 8;
    }
    /// Why a function is not handed out.
    pub mod reason {
        /// A bridge, or a header the kernel does not know.
        pub const NOT_ENDPOINT: u64 = 1;
        pub const HOST_BRIDGE: u64 = 2;
        /// Behind a bridge that is not a root port on a root bus with one
        /// bus below it (a switch, a PCI bridge, a deeper tree), or on a
        /// bus that another bridge claims too: its isolation group is not
        /// known.
        pub const BEHIND_BRIDGE: u64 = 3;
        /// One function of several in a device: they may reach each other.
        pub const MULTI_FUNCTION: u64 = 4;
        /// No IOMMU in its path, and the boot option does not name it.
        pub const NOT_TRUSTED: u64 = 5;
        /// Firmware reserved memory for it (an RMRR).
        pub const RESERVED: u64 = 6;
        /// Behind an IOMMU the kernel does not drive.
        pub const NOT_DRIVEN: u64 = 7;
        /// The firmware's tables contradict themselves about it.
        pub const CONFLICT: u64 = 8;
        /// Its root port is one function of several: what is behind the
        /// others shares its isolation group. Since 4.1.
        pub const SHARED_PORT: u64 = 9;
        /// Something else is, or may be, behind its root port. Since 4.1.
        pub const SHARED_GROUP: u64 = 10;
        /// Its root port did not take the settings that isolate it (ACS) and
        /// forward its requests. Since 4.1.
        pub const PORT_REFUSED: u64 = 11;
        /// Its root port's slot is Hot-Plug Capable, and the boot options
        /// do not name the port. Since 4.1.
        pub const HOT_PLUG: u64 = 12;
        /// Its shared group may not be shared: something in it may not be
        /// switched off, or something in its path cannot be relied on. Since
        /// 4.3.
        pub const GROUP_UNSAFE: u64 = 13;
        /// Its shared group was found changed, or a function of it did not
        /// stay switched off: none of it is handed out again this boot, and
        /// an attached function of it is cut off. Since 4.3.
        pub const GROUP_CHANGED: u64 = 14;
        /// Another function of its shared group was claimed this boot, or it
        /// is of a kind that is only ever switched off. Since 4.3.
        pub const HELD_OFF: u64 = 15;
    }
    /// What `call::PCI_CLAIM`'s fourth argument says the program takes.
    pub mod accept {
        /// A function marked `quality::SHARED`. Since 4.3.
        pub const SHARED: u64 = 1;
    }
    /// What a device may do with a window.
    pub mod access {
        pub const READ: u64 = 1;
        pub const WRITE: u64 = 3;
    }
    /// How many DMA spaces there can be.
    pub const SPACES: usize = 8;
    /// The most windows a space has.
    pub const WINDOWS: usize = 64;
    /// The most pages a window has.
    pub const WINDOW_PAGES: usize = 512;
    /// Device addresses are below this.
    pub const ADDRESS_LIMIT: u64 = 1 << 39;
    /// Device addresses no window may cover: interrupt requests on x86.
    pub const INTERRUPTS: (u64, u64) = (0xfee0_0000, 0xfef0_0000);
}

/// `call::ENTROPY_READ` and `call::ENTROPY_ADD` (`docs/entropy-and-time.md`).
pub mod entropy {
    /// Bytes one `ENTROPY_READ` gives and one `ENTROPY_ADD` takes.
    pub const BYTES: usize = 32;
    /// Flag of `ENTROPY_READ`: answer even if the generator is not seeded.
    pub const ALLOW_WEAK: u64 = 1;
    /// Where the credit is in `ENTROPY_ADD`'s second argument.
    pub const CREDIT_SHIFT: u32 = 32;
    /// The bits of credit at which the generator counts as seeded.
    pub const SEED_BITS: u64 = 256;

    /// The quality word: whether the generator is seeded, and every source
    /// that has gone into it since boot.
    pub mod quality {
        /// At least `SEED_BITS` bits have been credited from sources the
        /// kernel trusts. Never cleared once set.
        pub const SEEDED: u64 = 1;
        /// A CPU instruction that gives conditioned noise: RDSEED, RNDRRS.
        pub const CPU_SEED: u64 = 1 << 8;
        /// A CPU instruction that gives the output of the CPU's own
        /// generator: RDRAND, RNDR. Credited at half the rate.
        pub const CPU_GENERATOR: u64 = 1 << 9;
        /// The firmware's generator, asked at boot (the UEFI RNG protocol).
        pub const FIRMWARE: u64 = 1 << 10;
        /// A seed the boot loader left in the device tree (`rng-seed`,
        /// `kaslr-seed`).
        pub const DEVICE_TREE: u64 = 1 << 11;
        /// `ENTROPY_ADD` with credit: a driver the system trusts.
        pub const DRIVER: u64 = 1 << 12;
        /// `ENTROPY_ADD` without credit.
        pub const UNCREDITED: u64 = 1 << 13;
        /// The times of events on the cycle counter. Never credited.
        pub const TIMING: u64 = 1 << 14;
    }
}

/// `call::TIME_READ`, `call::TIME_SET` and `call::TIME_SET_FROM`
/// (`docs/entropy-and-time.md`).
pub mod time {
    /// The low bits of the info word: where the time came from.
    pub const SOURCE_MASK: u64 = 0xff;
    pub mod source {
        /// No clock: `TIME_READ` answers `NOT_READY`.
        pub const NONE: u64 = 0;
        /// The firmware's `GetTime`, read once at boot (UEFI).
        pub const FIRMWARE: u64 = 1;
        /// The PC's battery-backed clock (CMOS), read once at boot, taken to
        /// be UTC.
        pub const CMOS: u64 = 2;
        /// An Arm PL031 named by the device tree, read once at boot.
        pub const PL031: u64 = 3;
        /// `TIME_SET`, or `TIME_SET_FROM` for a time a person typed.
        pub const SET: u64 = 4;
        /// An authenticated network time (`TIME_SET_FROM`, version 6.1).
        pub const NETWORK: u64 = 5;
        /// A network time anyone on the way could have changed.
        pub const UNPROVEN: u64 = 6;
        /// The machine's clock, read with a zone the owner gave. Given is not
        /// checked.
        pub const ZONE: u64 = 7;
    }
    /// The sixth result of `TIME_READ` when nothing says how far off the time
    /// may be.
    pub const BOUND_UNKNOWN: u64 = 0;
    /// How fast a known bound grows: one part in this many of its age, 100
    /// parts per million.
    pub const BOUND_GROWTH: u64 = 10_000;
    /// A zone is at most this many minutes either side of UTC.
    pub const ZONE_MINUTES_MAX: i64 = 1440;
    /// What a zone word adds to the minutes, so that 0 says none was given.
    pub const ZONE_BIAS: i64 = 2000;
    /// The zone word of `TIME_SET_FROM` that takes the zone away.
    pub const ZONE_CLEAR: u64 = 1;

    /// The zone word of `minutes` east of UTC.
    pub const fn zone_word(minutes: i16) -> u64 {
        (minutes as i64 + ZONE_BIAS) as u64
    }

    /// The minutes east of UTC a zone word says; `None` for a word that says
    /// none.
    pub const fn zone_minutes(word: u64) -> Option<i16> {
        if word >= (ZONE_BIAS - ZONE_MINUTES_MAX) as u64 && word <= (ZONE_BIAS + ZONE_MINUTES_MAX) as u64 {
            Some((word as i64 - ZONE_BIAS) as i16)
        } else {
            None
        }
    }

    /// The eighth result of `TIME_READ`: what a boot reading rests on, as the
    /// kernel's log says it. `NONE` for a clock that has nothing to say (an
    /// Arm PL031) and once the time has been set.
    pub mod standing {
        pub const NONE: u64 = 0;
        /// The CMOS clock alone: no firmware time to hold against it.
        pub const CMOS_ALONE: u64 = 1;
        /// The CMOS clock; the firmware's time had a zone and agrees.
        pub const CONFIRMED: u64 = 2;
        /// The CMOS clock; the firmware's time agrees and had no zone.
        pub const UNCONFIRMED: u64 = 3;
        /// The firmware's time, with its zone.
        pub const FIRMWARE_ZONED: u64 = 4;
        /// The firmware's time, which had no zone.
        pub const FIRMWARE_UNZONED: u64 = 5;
        /// The firmware's zoned time; the CMOS clock does not agree.
        pub const DISAGREES_ZONED: u64 = 6;
        /// The firmware's unzoned time; the CMOS clock does not agree.
        pub const DISAGREES_UNZONED: u64 = 7;
    }
    /// Where the count of `TIME_SET` calls is in the info word.
    pub const STEPS_SHIFT: u32 = 8;
    /// The earliest time `TIME_SET` takes, and the earliest a hardware clock
    /// is believed: 2024-01-01T00:00:00Z. A clock that reads before it has
    /// lost its battery.
    pub const EARLIEST: u64 = 1_704_067_200_000_000_000;
}

/// Which of a call's argument words is the destination slot of the capability
/// it makes in the caller's table, if it makes one (see the module notes).
/// For tools that fill it in: the tests, the fuzzers and the `user` library.
pub const fn destination_word(number: u64) -> Option<usize> {
    match number {
        call::ALLOCATE
        | call::SPLIT
        | call::CREATE
        | call::THREAD_CREATE
        | call::INTERRUPT_CREATE
        | call::PCI_CLAIM => Some(2),
        call::DERIVE | call::DOMAIN_CREATE | call::DEVICE_MEMORY | call::PORTS_CREATE => Some(3),
        call::DMA_CREATE | call::MESSAGE => Some(1),
        call::RANGE_CREATE | call::RANGE_DERIVE => Some(4),
        call::REGION_CREATE => Some(5),
        _ => None,
    }
}

/// Scheduling (`docs/realtime.md` 7c): the driver band, a higher level
/// first; then reservations, the earliest deadline first; then threads with no
/// scheduling context.
pub mod sched {
    /// No level: the ceiling of a domain that may use none of the band.
    pub const BEST_EFFORT: u64 = 0;
    /// The level of a context that is a reservation (`call::CONTEXT_SET`).
    pub const RESERVATION: u64 = 0;
    /// The band's levels are 1 to this.
    pub const LEVELS: u64 = 16;
    /// The shortest and the longest period a context may have, in
    /// nanoseconds: 1 ms and 1 s.
    pub const PERIOD_MIN_NS: u64 = 1_000_000;
    pub const PERIOD_MAX_NS: u64 = 1_000_000_000;
    /// The smallest budget, in nanoseconds: 10 us.
    pub const BUDGET_MIN_NS: u64 = 10_000;
    /// A CPU share of one whole core (`call::DOMAIN_CEILING`): shares are
    /// parts per million of a core.
    pub const SHARE_WHOLE: u64 = 1_000_000;
    /// What admission keeps of every core for threads with no budget, in
    /// parts per million.
    pub const RESERVE: u64 = 50_000;
}

/// The third word of `call::MESSAGE` (version 5.2).
pub mod message {
    /// MSI-X if the function has it, else MSI: what the call did before 5.2.
    pub const DEFAULT: u64 = 0;
    /// MSI only.
    pub const MSI: u64 = 1;
}

/// The ABI version this interface describes. The kernel reports it with
/// `call::VERSION`.
pub const VERSION_MAJOR: u64 = 6;
pub const VERSION_MINOR: u64 = 1;

/// The most pages one memory object has (`call::ALLOCATE`): 509 GiB, what a
/// tree of three levels of page lists holds. More than any machine's budget
/// pays for today; the limit that matters is the budget.
pub const MEMORY_PAGES_MAX: u64 = 509 * 512 * 512;

/// What a memory object of `pages` pages costs its budget, in pages: the
/// pages, and the pages of the tree that lists them (one for up to 512; one
/// for every 512 and a root up to 260 608; one more for every 262 144 above
/// that). `None` above `MEMORY_PAGES_MAX` and for no pages. The first object
/// a budget pays for costs a page more, for the chunk the kernel keeps its
/// objects in.
pub const fn memory_cost(pages: u64) -> Option<u64> {
    if pages == 0 || pages > MEMORY_PAGES_MAX {
        None
    } else if pages <= 512 {
        Some(pages + 1)
    } else if pages <= 509 * 512 {
        Some(pages + pages.div_ceil(512) + 1)
    } else {
        Some(pages + pages.div_ceil(512) + pages.div_ceil(512 * 512) + 1)
    }
}

/// Bits of the feature bitmap `call::VERSION` returns, for parts of the
/// interface a kernel may or may not have. A bit is never reused.
pub mod feature {
    /// No optional feature.
    pub const NONE: u64 = 0;
    /// Several threads in a domain: `THREAD_CREATE`, `THREAD_START`,
    /// `THREAD_EXIT` and `THREAD_STOP`, and `rights::CONTROL`.
    pub const THREADS: u64 = 1;
    /// Domain objects: `DOMAIN_CREATE`, `DOMAIN_GIVE`, `MAP_INTO`,
    /// `DOMAIN_END`, `DOMAIN_INFO`, the domain argument of `THREAD_CREATE` and
    /// `rights::EXECUTE`.
    pub const DOMAINS: u64 = 2;
    /// Device memory, interrupts and I/O ports: calls 29 to 33.
    pub const DEVICES: u64 = 4;
    /// Fault handlers: `FAULT_HANDLER` (call 34), fault messages
    /// (`super::info::FAULT`) and their answers (`super::fault`).
    pub const FAULTS: u64 = 8;
    /// Budget teardown: `DESTROY` (call 35), `rights::DESTROY`, and capabilities
    /// to destroyed objects answering `GONE`.
    pub const TEARDOWN: u64 = 16;
    /// Fixed priorities: `CREATE` of `kind::CONTEXT` and calls 36 to 38.
    pub const PRIORITY: u64 = 32;
    /// The entropy capability: calls 39 and 40, `status::NOT_READY`.
    pub const ENTROPY: u64 = 64;
    /// The wall-clock capability: calls 41 and 42.
    pub const WALL_CLOCK: u64 = 128;
    /// PCI functions and DMA spaces: calls 48 to 55 (`super::dma`). The bit
    /// says the calls are there; `PCI_INFO` says what the machine has.
    pub const DMA: u64 = 256;
    /// CPU budgets: the budget and period of `CONTEXT_SET`, and calls 43
    /// and 44.
    pub const BUDGETS: u64 = 512;
    /// Admission: contexts with budgets are admitted to their core, and
    /// domains have a CPU share (`status::NOT_ADMITTED`).
    pub const ADMISSION: u64 = 1024;
    /// Unmap notices and recoverable faults: the notification and bits of
    /// `MAP`, and `RECOVER` (call 56).
    pub const RECOVERY: u64 = 2048;
    /// `PCI_INFO`'s fourth word names a virtio structure (`docs/virtio-blk.md`).
    /// Callers that pass zero are unchanged.
    pub const VIRTIO: u64 = 4096;
    /// A range of blocks: `RANGE_CREATE`, `RANGE_DERIVE` and `RANGE_INFO`
    /// (calls 57 to 59). A derived range cannot leave its parent. The kernel
    /// does not know which device a root names.
    pub const RANGE: u64 = 8192;
    /// One message interrupt of a claimed PCI function: `MESSAGE` (call 60).
    /// The kernel writes the remapping entry and programs the message.
    pub const MESSAGE: u64 = 16384;
    /// Demand-paged regions (M1), including fault causes on recovery.
    pub const REGIONS: u64 = 32768;
    /// Reservations by deadline and a driver band of 16 levels
    /// (`CONTEXT_SET`, `docs/realtime.md` 7c).
    pub const DEADLINE: u64 = 65536;
    /// Donation: `endpoint::DONATING`, `info::LENT` and `call::REPLY_INFO`
    /// (version 5.1).
    pub const DONATION: u64 = 131072;
    /// `LIMITS` (call 69), and the counts of the fixed tables a budget has
    /// (version 6.0).
    pub const LIMITS: u64 = 262144;
    /// `TIME_SET_FROM` (call 70), and the bound, zone and standing of
    /// `TIME_READ` (version 6.1).
    pub const TIME_QUALITY: u64 = 524288;
    /// Every feature this kernel has.
    pub const ALL: u64 = THREADS
        | DOMAINS
        | DEVICES
        | FAULTS
        | TEARDOWN
        | PRIORITY
        | ENTROPY
        | WALL_CLOCK
        | DMA
        | BUDGETS
        | ADMISSION
        | RECOVERY
        | VIRTIO
        | RANGE
        | MESSAGE
        | REGIONS
        | DEADLINE
        | DONATION
        | LIMITS
        | TIME_QUALITY;
}

/// `call::LIMITS`: a word of three counts.
pub mod limits {
    /// The word of counts of `domains`, `threads` and DMA spaces.
    pub const fn pack(domains: u64, threads: u64, dma: u64) -> u64 {
        domains | threads << 8 | dma << 16
    }
    /// What a budget split off has before it is set: its own domain, four
    /// threads, no DMA space.
    pub const DEFAULT: u64 = pack(1, 4, 0);
    /// How many domains and threads the kernel's tables hold (and `dma::SPACES`
    /// DMA spaces): what the budget the kernel makes has.
    pub const DOMAINS: u64 = 16;
    pub const THREADS: u64 = 64;
    /// The most one count holds.
    pub const MOST: u64 = 255;
    /// The count of `lane` (0 domains, 1 threads, 2 DMA spaces) in `word`.
    pub const fn lane(word: u64, lane: u32) -> u64 {
        word >> (8 * lane) & MOST
    }
}

/// What `CREATE` makes. Threads and domains are not here: they are made by
/// `THREAD_CREATE`, which puts a thread in a domain, and `DOMAIN_CREATE`, and
/// each needs a free slot of a fixed table of the kernel's, so they are not two
/// more kinds of object that any budget makes without limit. `CREATE` of an
/// unknown kind returns `INVALID`.
pub mod kind {
    pub const ENDPOINT: u64 = 0;
    pub const NOTIFICATION: u64 = 1;
    pub const REPLY: u64 = 2;
    /// A scheduling context (`call::CONTEXT_SET`), with `rights::CONTROL`.
    pub const CONTEXT: u64 = 3;
}

/// Limits of demand-paged regions.
pub mod region {
    /// How many regions of one domain can have a pager attached at once:
    /// `REGION_ATTACH` of one more answers `status::FULL`.
    pub const MAX_ATTACHED: usize = 128;
}

/// Limits of budgets.
pub mod budget {
    /// How many times a budget can be split off a split: `SPLIT` of a budget
    /// this far from the one the kernel made answers `status::FULL`. It bounds
    /// the work of finding whether a budget is being destroyed.
    pub const MAX_DEPTH: u64 = 16;
}

/// Limits of the device calls.
pub mod device {
    /// The most pages one `DEVICE_MEMORY` object covers: 64 MiB, which holds
    /// a framebuffer of 5120 by 2880 pixels.
    pub const MAX_PAGES: u64 = 16384;
}

/// The three ways `MAP_INTO` can map: its `rights` argument is one of these.
/// Each needs the capability to have those rights.
pub mod access {
    use super::rights::{EXECUTE, READ, WRITE};
    pub const READ_ONLY: u64 = READ;
    pub const READ_WRITE: u64 = READ | WRITE;
    pub const READ_EXECUTE: u64 = READ | EXECUTE;
}

/// What `DOMAIN_INFO` says.
pub mod domain {
    pub mod state {
        /// It exists: threads of it may run, or it has none yet.
        pub const RUNNING: u64 = 0;
        /// It has been ended, and a thread of it still runs on some core.
        pub const ENDING: u64 = 1;
        /// Nothing of it is left.
        pub const ENDED: u64 = 2;
    }

    /// How it ended; `NONE` while it is running.
    pub mod how {
        pub const NONE: u64 = 0;
        /// A thread of it called `EXIT` (or `DOMAIN_END` on itself).
        pub const EXIT: u64 = 1;
        /// A thread of it faulted.
        pub const FAULT: u64 = 2;
        /// Another domain ended it with `DOMAIN_END`, or the kernel did.
        pub const ENDED: u64 = 3;
        /// Its last started thread ended itself.
        pub const LAST_THREAD: u64 = 4;
    }
}

/// The bits of a message's info word: the label below, flags above.
pub mod info {
    pub const LABEL: u64 = 0xffff_ffff;
    /// Where the flags start.
    pub const FLAGS_SHIFT: u32 = 32;
    /// Sent: the capabilities leave the sender's table instead of being derived.
    /// What the sender mapped through a memory capability stays mapped and
    /// goes with the capability (version 3.0; before, it was unmapped): the
    /// receiver's `REVOKE` of it removes those mappings, and its `DELETE`
    /// leaves them to the capability it was derived from.
    /// A thread of the sender's domain that waits on the object (`WAIT`,
    /// `RECEIVE`) is woken with `status::GONE` when the message is delivered,
    /// unless the domain keeps another capability to it with the right to
    /// (`rights::WAIT`, `rights::RECEIVE`); one whose own message is still
    /// queued through the moved capability when the call is done, always. So with
    /// `DELETE` and `REVOKE`, whoever holds the object then.
    pub const MOVE: u64 = 1 << 32;
    /// Received: a reply is expected, through the reply object.
    pub const CALLED: u64 = 1 << 33;
    /// Received by `REPLY_RECEIVE`: the reply found no caller.
    pub const REPLY_LOST: u64 = 1 << 34;
    /// Received: the message is a fault, made by the kernel (`super::fault`).
    /// Only the kernel can set it: `CALL`, `SEND`, `REPLY` and
    /// `REPLY_RECEIVE` answer `status::INVALID` to a message that has it.
    pub const FAULT: u64 = 1 << 35;
    /// Received with `CALLED`: the call came with the caller's scheduling
    /// context, on which the receiver now runs (version 5.1).
    /// Only the kernel sets it: a message sent with it has the bit dropped.
    pub const LENT: u64 = 1 << 36;
}

/// Fault messages (`docs/faults.md`). A thread that faults and has a handler
/// stops; the handler's `RECEIVE` gives a message whose info is `info::FAULT |
/// info::CALLED` (label zero or a pager failure cause), with the badge of the handler capability, and
/// four words:
///
/// | word | contents |
/// |---|---|
/// | 0 | `kind` |
/// | 1 | the address, for a memory fault; else 0 |
/// | 2 | the instruction pointer |
/// | 3 | the page of the stack pointer, with `access` in its low bits |
///
/// The reply object is bound to the thread as to a caller, and `REPLY` (or
/// `REPLY_RECEIVE`) answers it: the label is one of `reply`, the message
/// carries no capabilities and every word not named is zero. Anything else is
/// a badly formed answer, which ends the faulted thread's domain. If the reply
/// object is deleted unanswered, the thread ends.
pub mod fault {
    pub mod kind {
        /// A memory access the hardware refused.
        pub const MEMORY: u64 = 0;
        pub const ILLEGAL_INSTRUCTION: u64 = 1;
        /// `brk` on AArch64, where the instruction pointer is on it; `int3` on
        /// x86-64, where it is after it.
        pub const BREAKPOINT: u64 = 2;
        pub const OTHER: u64 = 3;
        /// Pager message label. Words are badge, page, access and zero.
        pub const REGION: u64 = u32::MAX as u64 - 2;
    }

    /// Kernel causes of a failed region fault, carried in the supervisor label.
    pub mod cause {
        pub const PAGER_GONE: u64 = u32::MAX as u64 - 1;
        pub const PAGER_TIMEOUT: u64 = u32::MAX as u64;
    }

    /// Only the kernel can set FAULT. A normal call carrying identical
    /// words and label is never authority to service a fault.
    pub fn region_request(info: u64, words: [u64; 4]) -> Option<[u64; 3]> {
        use super::info::{CALLED, FAULT, LABEL};
        let [badge, page, mode, spare] = words;
        if info & (FAULT | CALLED | LABEL) != (FAULT | CALLED | kind::REGION)
            || spare != 0
            || !matches!(mode, access::READ | access::WRITE | access::EXECUTE)
        {
            return None;
        }
        Some([badge, page, mode])
    }

    #[test]
    fn region_messages_require_a_kernel_fault_and_a_waiting_caller() {
        use super::info::{CALLED, FAULT, REPLY_LOST};
        let words = [u64::MAX, 123, access::READ, 0];
        let info = FAULT | CALLED | kind::REGION;
        assert_eq!(region_request(info | REPLY_LOST, words), Some([u64::MAX, 123, access::READ]));
        for other in [info ^ FAULT, info ^ CALLED, FAULT | CALLED, FAULT | CALLED | cause::PAGER_GONE] {
            assert_eq!(region_request(other, words), None);
        }
        assert_eq!(region_request(info, [0, 0, access::NONE, 0]), None);
        assert_eq!(region_request(info, [0, 0, access::WRITE, 1]), None);
    }

    /// What a memory fault was doing.
    pub mod access {
        /// Not a memory fault.
        pub const NONE: u64 = 0;
        pub const READ: u64 = 1;
        pub const WRITE: u64 = 2;
        pub const EXECUTE: u64 = 3;
        /// The bits of word 3 that hold it.
        pub const MASK: u64 = 0xfff;
    }

    /// The label of an answer.
    pub mod reply {
        /// Runs the thread again: word 0 is zero for where it faulted, or an
        /// address of program memory to go to.
        pub const RESUME: u32 = 1;
        /// Ends the thread. If it was its domain's last started one, the
        /// domain ends.
        pub const END_THREAD: u32 = 2;
        /// Ends its domain.
        pub const END_DOMAIN: u32 = 3;
        /// Pager reply only. Word zero is the cause. Other words are zero.
        pub const FAIL: u32 = 4;
    }
}

/// The first result word of every call.
pub mod status {
    pub const OK: u64 = 0;
    pub const NO_CAPABILITY: u64 = 1;
    pub const NOT_PERMITTED: u64 = 2;
    pub const BAD_ADDRESS: u64 = 3;
    /// The object or capability went away.
    pub const GONE: u64 = 4;
    pub const FULL: u64 = 5;
    pub const NO_MEMORY: u64 = 6;
    /// An argument the kernel does not accept, or a call that does not exist.
    pub const INVALID: u64 = 7;
    /// The deadline came before what the call waited for.
    pub const TIMED_OUT: u64 = 8;
    /// The receiver of a message cannot take its capabilities: one is in a
    /// position past its `accept`, or a slot of its window is taken. The
    /// receiver is unaffected.
    pub const REFUSED: u64 = 9;
    /// The destination slot of a call that makes a capability holds one
    /// already (`DOMAIN_GIVE` too). Nothing was changed. A destination that is
    /// not a slot at all answers `INVALID`.
    pub const OCCUPIED: u64 = 10;
    /// What was asked for does not exist yet and the call does not wait for
    /// it: `ENTROPY_READ` before the generator is seeded, `TIME_READ` on a
    /// machine whose clock was never read or set (version 2.2).
    pub const NOT_READY: u64 = 11;
    /// The CPU time asked for cannot be promised: the core has promised too
    /// much already, or the domain's share does not cover it (version 3.5,
    /// `call::CONTEXT_SET`, `DOMAIN_CEILING`).
    pub const NOT_ADMITTED: u64 = 12;
}

/// Rights bits of a capability.
pub mod rights {
    pub const SEND: u64 = 1;
    pub const RECEIVE: u64 = 2;
    pub const SIGNAL: u64 = 4;
    pub const WAIT: u64 = 8;
    pub const READ: u64 = 16;
    pub const WRITE: u64 = 32;
    /// Draw on a budget.
    pub const SPEND: u64 = 64;
    /// Messages sent through an endpoint capability may carry capabilities.
    pub const GRANT: u64 = 128;
    /// Change what the capability names: start and stop a thread; map into a
    /// domain, give it capabilities, make threads in it and end it. On a
    /// domain capability `READ` lets its holder inspect it.
    pub const CONTROL: u64 = 256;
    /// Map memory executable (`MAP_INTO`).
    pub const EXECUTE: u64 = 512;
    /// Destroy a budget and everything it paid for (`call::DESTROY`). `SPLIT`
    /// gives it to the capability for the new budget, along with the source's
    /// rights; deriving a capability without it, as for a child, leaves it out.
    pub const DESTROY: u64 = 1024;
    /// Attach sources and manage translations of a region.
    pub const PAGE: u64 = 2048;
    pub const ALL: u64 = 2047 | PAGE;
}

/// No capability, in the slot field of a call that takes one slot.
pub const NONE: u64 = u64::MAX;
/// No capability, in one of the four 16-bit fields of a message's slots word.
pub const NO_SLOT: u64 = 0xffff;
/// The slots word of a message with no capabilities.
pub const NO_SLOTS: u64 = u64::MAX;
/// The most capabilities a receiver may say it takes.
pub const MAX_ACCEPT: u64 = CAPS as u64;
/// Where the first slot of a receiver's window is in the first argument of
/// `CALL`, `RECEIVE` and `REPLY_RECEIVE` (16 bits). `accept` is at bit 32.
pub const RECEIVE_BASE_SHIFT: u32 = 48;
/// Where `accept` is in that argument (16 bits).
pub const ACCEPT_SHIFT: u32 = 32;
/// A deadline that never comes.
pub const NEVER: u64 = u64::MAX;

/// The bytes of a domain's name (`call::DOMAIN_CREATE`).
pub const NAME_BYTES: usize = 16;

/// A name as two words, little-endian and padded with zeroes; what does not
/// fit is cut off.
pub fn pack_name(name: &str) -> [u64; 2] {
    let mut bytes = [0; NAME_BYTES];
    let length = name.len().min(NAME_BYTES);
    bytes[..length].copy_from_slice(&name.as_bytes()[..length]);
    let (low, high) = bytes.split_at(8);
    [low, high].map(|half| u64::from_le_bytes(half.try_into().expect("8 bytes")))
}

/// What the kernel tells the root task, the one program it starts
/// (docs/domains.md, "Root task"). Not a system call: a contract between the
/// kernel image and the programs embedded in it.
///
/// The root task's capability table holds a memory object in slot `INFO_SLOT`
/// with the boot information, then one memory object per embedded program,
/// each with `rights::READ` only, and in `BUDGET_SLOT` a budget of the memory
/// that was free when it was made. The information is one page of
/// little-endian words: `MAGIC`, the address of a kernel function (which the
/// intruder test tries to read), the number of images `n`, then `n` entries of
/// `ENTRY_WORDS` words: the name (two words, `pack_name`), the image's length
/// in bytes, and its slot.
pub mod boot {
    pub const MAGIC: u64 = 0x4e61_6372_6542_6f6f;
    pub const INFO_SLOT: usize = 0;
    /// The slot of the device control (`CONTROL` right), the one authority to
    /// ask for device memory, interrupts and ports (`docs/devices.md`).
    pub const CONTROL_SLOT: usize = 1;
    /// The slot of the entropy capability (`call::ENTROPY_READ`), with the
    /// read, write and control rights (version 2.2).
    pub const ENTROPY_SLOT: usize = 2;
    /// The slot of the wall clock (`call::TIME_READ`), with the read and
    /// write rights (version 2.2).
    pub const CLOCK_SLOT: usize = 3;
    /// The slot of the boot seed (version 2.2): a memory object, read only,
    /// of one page whose first `SEED_WORDS` words are 32 bytes from the
    /// kernel's generator and then their quality word
    /// (`super::entropy::quality`): what the root task has before its first
    /// call. If the quality lacks `SEEDED` the bytes are weak. The root task
    /// copies what it wants and deletes the capability; it must not hand the
    /// page on.
    pub const SEED_SLOT: usize = 4;
    pub const SEED_WORDS: usize = 5;
    /// The slot of the print service (`call::PRINT`), with `rights::WRITE` and
    /// no badge: the one capability that prints as it is. The root task
    /// derives badged ones for those it starts.
    pub const PRINT_SLOT: usize = 5;
    /// The images' capabilities are in the slots from this one up, as the
    /// information says.
    pub const IMAGE_SLOTS: usize = 6;
    /// The header: the magic number, the address of kernel code, how many
    /// images, then the screen a console program may be given: its physical
    /// address, width, height and pixels per line, all 0 if there is none
    /// (`docs/terminal.md`). The height is only the part the console owns. The
    /// last word holds the pixel's colour layout above its low 32 bits.
    pub const HEADER_WORDS: usize = 7;
    /// Where the screen's four words start in the header.
    pub const SCREEN_WORD: usize = 3;
    pub const ENTRY_WORDS: usize = 4;
    /// The most images: one capability each, leaving room in the root task's
    /// table for what it makes.
    pub const MAX_IMAGES: usize = 24;
}
