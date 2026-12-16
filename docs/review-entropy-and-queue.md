# Review: entropy and wall-clock time as built; the kernel queue proposal

2026-12-15. An independent, hostile read by a reader who wrote none of it.
Read-only: no source and no other note was changed. Tree reviewed: `master`
at `7411305`.

Part 1 reviews the code of `docs/entropy-and-time.md` (ABI 3.1). Part 2 is the
critical read `CONTRIBUTING.md` requires before `docs/queue.md` may be marked
accepted.

## Summary (one page)

### Part 1: entropy and time

The primitives are correct. The construction is sound. Four bugs were
confirmed, one of which breaks a stated promise; none gives an attacker the
keys.

| # | Rank | Finding | Where |
|---|---|---|---|
| E1 | **Bug, confirmed with a failing loom model** | A read that did not allow weak output can be answered `OK` with `SEEDED` set from a key made *before* seeding. `SEEDED` is published before the generation that makes cores rekey. One 32-byte answer a core, in a window of a few instructions, on a machine that started unseeded | `core/src/entropy.rs` 389-397, 439-453 |
| E2 | **Bug, confirmed by reading** | `user::entropy::fill_weak` returns the quality of the *last* 32-byte call. If the generator is seeded part way through a fill, the answer says "seeded" for a buffer whose first part is weak | `user/src/entropy.rs` 40-48 |
| E3 | **Bug, confirmed by arithmetic** | A firmware time in the year 2555 or later overflows `seconds * 1_000_000_000` with overflow checks on: the kernel panics during boot instead of having no clock | `kernel/src/arch/x86_64/firmware.rs` 121 |
| E4 | **Bug, confirmed with a failing test** (low) | Credit below 256 bits is thrown away by any reseed while unseeded, and any read, even a refused one, can cause that reseed. 128 bits, a read, 128 bits: not seeded | `core/src/entropy.rs` 236, 432-437 |
| E5 | Design weakness | Key material is left on the kernel stack after every read (the ChaCha20 state holds the old key; BLAKE2s working words; the output). Promise 4 of the note ("reading the kernel's memory at one moment does not reveal output already given out") does not hold for the last read on each core. Linux wipes exactly this | `core/src/entropy.rs` 50-85, 135-170, 424-474 |
| E6 | Design weakness | A firmware or device-tree seed that is all zeroes or constant is credited in full. The tree's seed is zeroed in place, not removed, so a tree seen twice offers 32 zero bytes that seed the generator | `arch/aarch64/services.rs` 31-42, 85; `arch/x86_64/firmware.rs` 78-84 |
| E7 | Design weakness | The step count of `TIME_READ` cannot be relied on: a reader can get the new time with the old count, so one step goes unseen. The note says so and also tells readers to rely on the count | `core/src/wallclock.rs` 64-89 |
| E8 | Design weakness | "The CMOS clock, which the firmware's time confirms" is circular on a PC: the firmware reads the same clock and reports no zone, which UEFI defines as *local time*. A machine that keeps local time is logged as confirmed UTC | `arch/x86_64/services.rs` 61-66; `kernel/src/services.rs` 38-39 |
| E9 | Nits | Eleven, in the detail (section 1.8) | |

Verified by running: ChaCha20 against 43 vectors and BLAKE2s against 420,
made independently; the compiled code of both for secret-dependent branches;
E1 and E4 as failing tests; a fix for E1 under loom. Not verified: anything on
real hardware or under QEMU, the linked kernel image, the CPU instructions and
firmware calls themselves.

### Part 2: `docs/queue.md`

**Recommendation: not accepted as it stands. Accept with the listed changes**,
and not before 2026-12-16 (the proposal was committed 2026-12-15 03:41 -0500,
`70d6993`; rule 1 of `CONTRIBUTING.md`). The design's main choices survive the
read: caller-owned memory through the window, indices in registers, one copy
then checks, owner-written completions. What fails is specification: six
places where the note contradicts itself or built code in a way that would
become a kernel bug if built as written.

| # | Rank | Finding |
|---|---|---|
| Q1 | **Must change** | Section 13 says completions are written "with nothing held"; section 14 says the memory cannot be freed during an `ENTER` step because removal is exclusive. Both cannot hold. As written, a `REVOKE`, `DELETE` or `DESTROY` on another core can free a queue page while it is under the owner's window, and the kernel then writes a completion into a frame that may belong to another domain |
| Q2 | **Must change** | Chains: the note never says where a chain's later requests are kept while an earlier one is stepped or parked. Section 8 keeps them in the array (which stops everything behind them); section 10 says only the chain is held up; section 9 says nothing is stored |
| Q3 | **Must change** | In-flight records multiply by up to 256 the work other parties do on existing paths: the walk of a notification's waiters by `SIGNAL` and by interrupt delivery, deadlines falling due, the scans of revocation and teardown. Section 17's "no row longer" and section 14's "a constant" are false as written |
| Q4 | **Must change** | An event that readies a parked request "signals the queue's notification" under the lock of the object waited on: two IPC object locks at once, which `docs/ipc.md` 4.13 forbids. And one queue's notification can be what another queue's request waits on: a chain or a loop of signals on the signaller's time |
| Q5 | **Must change** | The queue's death is under-specified where it matters: a queue killed by a request it is running, and an owner ended by a path that is one hold today (`THREAD_STOP`, a domain's end) with up to 256 records to end |
| Q6 | **Must change** | Four liveness and overflow gaps: an `ENTER` that can wait for ever; a queue with no in-flight records that sticks for ever on its first stepped request; `MULTI` completions that can take a place reserved for another request; "cancel everything" as one hold |
| Q7-Q12 | Should change | Stale against code merged the same day (L1, L2, ABI 2.0, the kernel-made thread of a domain's end); `BIND` relied on and not planned; one error in the Arm column of the barrier table; `docs/limits.md` L4 designed without the records Q3 needs; an unverified record size; small things |

### Decisions for the owner (section 3)

1. How to accept the queue note: all at once after the changes, or stage Q1
   alone now. *Recommend: Q1 alone.*
2. How to bound what parked requests cost other parties. *Recommend: one
   parked wait a queue a notification, and resumable walks.*
3. Key material on the stack: wipe it, or narrow promise 4. *Recommend: wipe.*
4. Seeds from firmware and the device tree: keep full credit with checks, or
   credit nothing. *Recommend: keep, with checks.*
5. The wall clock's step count and the "confirmed" UTC claim. *Recommend: make
   the count reliable; say "confirmed" only when the firmware gives a zone.*

---

## 1. Entropy and wall-clock time: detail

### 1.1 What was checked, and how

Throwaway tests were run in a copy of the tree outside the repository. Nothing
was added to the tree.

- **ChaCha20** (`chacha20_block`) against 43 blocks: the RFC 8439 section
  2.3.2 vector, all-zero and all-ones keys, block counters 0, 1 and
  `0xffff_ffff`, random keys and nonces. Each expected value was computed
  twice, by a reference written for this review in Python and by
  `openssl enc -chacha20`; the two agreed. All pass.
- **BLAKE2s-256** (`Blake2s`) against 420 digests from Python's `hashlib`:
  lengths 0 to 199, 255 to 257, 511 to 513, 1 000, 4 096, 65 536 and 65 537,
  unkeyed and with a 32-byte key. Each was fed whole and in pieces of 1, 3,
  63, 64 and 65 bytes with empty updates between. `hashlib` itself was
  checked against the first entry of the official keyed test file. All pass.
- **Edge cases by reading.** Empty input unkeyed (one zero block, count 0,
  final) and keyed (the key block is the final block, count 64) follow RFC
  7693. A full block is compressed only when more data follows, so the last
  block is always compressed as last. The byte count is 64 bits and the pool
  is restarted at each extraction. The ChaCha20 block counter cannot overflow:
  it is always 0, one block a key. Only 32-byte keys and digests exist; no
  other length can be asked for.
- **Compiled code.** Assembly of `nacre-core` for `x86_64-unknown-none` and
  `aarch64-unknown-none`, release. `chacha20_block` has one conditional
  branch, the round counter. `Blake2s::compress` branches on the `last` flag,
  on loop counters and on bounds checks of the message schedule's indices,
  which are public constants. No branch and no memory index depends on a key,
  the pool or output. This is the crate built alone; the kernel image is
  linked with LTO and was not disassembled.
- **Linux**, for the comparison: `drivers/char/random.c`, `drivers/of/fdt.c`
  and `arch/x86/kernel/cpu/rdrand.c` at tag v6.12, fetched from
  `raw.githubusercontent.com/torvalds/linux/v6.12/` on 2026-12-15. Line
  numbers below are of those files.
- **UEFI**: section 8.3 of the 2.10 specification, fetched from
  `uefi.org/specs/UEFI/2.10/08_Services_Runtime_Services.html`.
- **Bernstein's design** (the note's source 2) from memory, not fetched: one
  block a request, the first key-sized part replaces the key, the rest is
  output, the key is overwritten before the output is released.

Not verified: behaviour under QEMU or on hardware (none was run, by
instruction); `RDRAND`, `RDSEED`, `RNDR`, `RNDRRS`, `GetRNG`, `GetTime`, the
CMOS clock and the PL031 as devices; AMD-SB-7055 and Intel's guide were not
fetched again; the Arm manual's flag values for `RNDR` are from memory and
match the code (`NZCV` 0b0100 on failure, tested with `cset ne`).

### 1.2 E1: a seeded answer from an unseeded key

`Entropy::extract` (`core/src/entropy.rs` 389-397) sets `SEEDED` in the
quality word and *then* stores the new generation. `read` (439-453) loads the
quality word with no lock, and rekeys only if its core's generation differs
from the shared one. A reader on another core that runs between the two
stores sees `SEEDED`, sees the old generation, takes no shared lock and
answers from the key it has.

That key is unseeded material whenever the core took a weak key earlier. On a
machine that boots unseeded, core 0 always has: `boot_seed`
(`kernel/src/services.rs` 62) reads with `allow_weak`. The pattern the note
recommends for such machines is the one that hits it: a program polls
`ENTROPY_READ` until a driver's `ENTROPY_ADD` seeds the generator.

All the orderings are `Relaxed`, so on Arm the window is not only the two
instructions in source order.

Linux sets its ready flag last, in the same critical section that replaces
the key and the generation (`random.c` 274-296), and a reader that finds the
generator not ready checks again under the base lock (352-365).

Reproduction, a loom model in the manner of `core/src/loom_services.rs` (the
existing models all start seeded, so none covers this):

```rust
loom::model(|| {
    let entropy = Arc::new(Entropy::new());
    entropy.read(1, 0, true, |_| {}).expect("weak");      // core 1's weak key
    let seeder = { let e = entropy.clone();
        thread::spawn(move || e.mix(quality::DRIVER, &[2; 32], 256)) };
    let answered = entropy.read(1, 1, false, |_| {});
    let rekeys = entropy.totals().rekeys;
    seeder.join().unwrap();
    if answered.is_ok() { assert_eq!(rekeys, 2); }       // fails: 1
});
```

It fails: "left: 1, right: 2". Fix tried under loom, which then passes with
the three existing models: store the generation first, set `SEEDED` after it
with `Release`, and load the quality word in `read` with `Acquire`.

### 1.3 E2, E3, E4

**E2.** `fill_with` (`user/src/entropy.rs` 40-48) overwrites `quality` with
each call's word and returns the last. `fill_weak`'s contract is "the answer
says which". A 64-byte `fill_weak` whose first call is before seeding and
second after returns `seeded() == true` for a buffer half weak. Test sketch:
a fake `syscall8` that answers quality 0 then `SEEDED`; assert the result is
not seeded. Fix: keep the first call's word, or clear `SEEDED` unless every
call had it.

**E3.** `Civil::unix_seconds` accepts years to 9999 and UEFI allows 1900 to
9999. A `u64` of nanoseconds ends in July 2554. `firmware.rs` 121 computes
`seconds * 1_000_000_000 + nanosecond` unchecked, and the workspace keeps
`overflow-checks = true` in release, so `GetTime` answering 2555-01-01 panics
the kernel before it leaves boot services. The CMOS path beside it uses
`checked_mul` (`arch/x86_64/services.rs` 46). Fix: the same here.

**E4.** `Shared::extract` sets `credit = 0` (line 236). While unseeded it is
reached from `read`'s timed reseed (432-437), which runs before the seeded
check, so a refused read triggers it. Test, which fails at the assertion:

```rust
let e = Entropy::new();
e.mix(quality::DRIVER, &[1; 16], 128);
assert!(e.read(0, 0, false, |_| {}).is_err());
e.mix(quality::DRIVER, &[2; 16], 128);
assert!(e.seeded());
```

Linux's count only rises until ready (`_credit_init_bits`, `random.c`
724-738) and it does no timed reseed before then (`crng_make_state`, 352-365).
The failure is in the safe direction, and nothing in the tree credits in
pieces across time: the boot sources and the first read's gather accumulate
before the first extraction. A driver that credits a few bits a call would
meet it, and a holder of `READ` alone can then hold seeding off by reading
once an interval. Fix: do not zero the credit, or do not reseed by time,
while unseeded.

### 1.4 The construction, against Linux and fast key erasure

What matches, checked line by line: one block a read, first half replaces the
key, second half is output, under the core's lock; a core's key made from the
base key by the same step under the shared lock, the base key replaced; the
pool keyed afresh from the seed at each extraction; the seed wiped. Lock order
is core then shared everywhere, and `fresh` runs with neither.

The two stated deviations are sound. Hashing the old base key into the new
one can only add. Putting fresh `RDSEED` through the pool instead of into the
extraction block (Linux, `random.c` 672-719) loses nothing: it is hashed
before the extraction that follows.

Differences not stated in the note:

- **Reseed interval.** Linux: `max(1 s, uptime / 2)` until uptime reaches 120
  s, then 60 s, on a timer (`random.c` 235-248, 262-263). Nacre: uptime
  clamped to 5 to 60 s, added to now, done by the first read after it. The
  note's guess of 60 s is right. Nacre's early intervals are about twice
  Linux's. No harm.
- **Reseeds happen only when somebody reads**, in that reader's call, with
  interrupts masked: at worst 64 `RDSEED` and 40 `RDRAND` attempts. Another
  program draining `RDSEED` forces the worst case once an interval. Bounded,
  but it is a hold that `docs/realtime.md` section 7 does not list.
- **`RDRAND` doubling on x86** follows whether the CPU *has* `RDSEED`
  (`random.rs` 140), not whether `RDSEED` gave four words this time. The Arm
  code does the latter (`random.rs` 103-105). With `RDSEED` drained, an x86
  gather is credited 128 bits.
- **The boot check.** Linux samples `RDRAND` eight times on each CPU and
  wants five changes (`rdrand.c` `x86_init_rdrand`). Nacre samples four times
  on core 0 only and wants all different. The note says as much.

Asked specifically:

- *Can a holder of `WRITE` inflate credit or force a known state?* No. Credit
  above zero needs `CONTROL`, checked before the arguments
  (`scheduler/services.rs` 72-76); credit is capped at eight bits a byte twice
  (there and in `mix`). Input goes into a hash keyed with a value derived from
  the last seed, and the new base key hashes in the old one, so chosen input
  cannot cancel or fix anything. A `WRITE` holder can set the `UNCREDITED` bit
  of the quality word and take the shared lock as often as it calls; neither
  matters.
- *Across cores.* Keys are distinct by construction (the base key is replaced
  under its lock each time one is made), and loom covers it. A core number
  past the installed count wraps onto another core's state: two cores then
  share a lock, nothing worse.
- *Fork-like duplication.* Not handled, and documented: two resumes of one
  snapshot give the same bytes until a reseed mixes a CPU source, and for
  ever on a machine without one. Linux has the VM generation ID for this.
- *Integer overflow.* `now + interval` at line 433 panics for a monotonic
  clock within 60 s of 2^64 ns (584 years); confirmed by test, unreachable.
  Nothing else found.
- *Uninitialised or stale state.* A core whose generation is 0 always takes
  the shared lock and extracts first if nothing has been extracted. The only
  stale read is E1.

### 1.5 E5: key material left behind

`wipe` is applied to the 64-byte block, the seed and the two derived keys.
It is not applied to:

- `initial` and `x` in `chacha20_block`: `initial[4..12]` is the key that was
  just replaced, and `x + initial` is the whole block, so both the output just
  given and the new key follow from either. In the x86-64 build 47
  instructions store this state to the stack and the function returns with
  `add rsp, 80` and no clearing.
- `m` and `v` in `Blake2s::compress` (the block being hashed, which is the
  seed or a key when called from `keyed_hash`), and `h` of a hasher consumed
  by `finalize` (the digest: the seed, the next pool key, the base key).
- `out` in `read`, the `results` array in `entropy_read`, `page` in
  `boot_seed`, and every copy the compiler makes when these move.

Linux's comment on the same function: "The returned ChaCha state contains
within it a copy of the old key value, at index 4, so the state should always
be zeroed out immediately after using in order to maintain forward secrecy"
(`random.c` 308-310).

The stack is per core and in the kernel pool, which no program maps, so this
is reachable only by what the note's promise 4 is about: a read of kernel
memory. With no speculation mitigations yet (`docs/speculation.md` section 2)
that is not hypothetical. Whoever reads the stack after a call learns the
output that call gave, which is the one thing fast key erasure exists to
prevent. The output also stays in the caller's saved registers until its next
trap; that is the caller's own and unavoidable.

### 1.6 Hardware sources and the quality word

Sound: only the 64-bit forms are used; zero and all ones are refused on every
call, which covers the AMD-SB-7055 case and the stuck-at-ones case without
relying on the boot check; retries are bounded and a failure gives up for
this gather only; the carry flag is read by the next instruction; the `RNDR`
success test is the right flag. The UEFI protocol's GUID and both structure
layouts (`EFI_TIME` is 16 bytes with the zone at offset 12; `GetTime` is the
first runtime service) are right. The firmware's seed and the tree's seed are
held in kernel statics and swapped to zero when taken.

**E6.** Neither boot seed is looked at. `GetRNG` answering success with a
buffer it did not fill, or a tree whose `rng-seed` is zeroes, is credited 256
bits and the kernel prints "seeded". The second can be produced by Nacre
itself: `wipe_device_tree` zeroes the bytes and leaves the property, so a
tree that is presented again (a loader that keeps the blob across a warm
restart, a later kexec-like path) holds a 32-byte seed of zeroes. Linux
removes the property (`fdt_nop_property`, `fdt.c` 1038-1043). A `kaslr-seed`
of zero is also what a consumed seed looks like on Linux systems. Cheap fix:
refuse a seed that is all one byte value, and overwrite the property with
no-op tokens.

Smaller: the comment at `arch/aarch64/services.rs` 13-15 says seed bytes past
64 are "hashed in ... by being wiped unread"; they are discarded. `kaslr-seed`
is 8 bytes credited 64 bits, though boot loaders often fill it from weaker
sources than `rng-seed`.

**Can a caller be fooled into using unseeded output?** Through the kernel
interface only by E1; through the library by E2. Otherwise no: without
`ALLOW_WEAK` an unseeded generator answers `NOT_READY` and no bytes, and
`fill` never passes the flag. The quality word's source bits mean "was mixed
in", not "was credited", which the ABI comment says.

### 1.7 The wall clock

Checked and right: the civil-date conversion (worked by hand for 1970-01-01
and against the leap rule; 2100 is not a leap year, 2000 is); the zone sign
(UEFI 2.10 section 8.3: "Localtime = UTC - TimeZone", so UTC is local plus
zone, as coded); ignoring the daylight flag (the specification says the zone
itself is decreased when daylight time is entered, so nothing is left to
apply; the note's worry in section 11 can be dropped); BCD and binary, 12 and
24 hours (12 AM is 0, 12 PM is 12); the update-in-progress wait and the
two-equal-readings loop; a second of 60 read as 59; rights (`TIME_SET` needs
`WRITE`, a capability to the other service is `NO_CAPABILITY`); a `u64` of
nanoseconds until 2554; the PL031's 32 unsigned bits until 2106, not 2038;
the CMOS year, 20xx only, so in 2100 it reads as 2000, is before `EARLIEST`
and counts as no clock.

**E7.** `set` stores the offset and then bumps the count; `read` loads the
count and then the offset. A reader between the two gets the new offset with
the old count. If it holds an earlier reading with the same count it
concludes no step came between, and the difference it computes includes the
step. The module comment says the reader "could not have said which side of
the step it was on anyway"; that misses the use the note gives the count
("a reader that sees the count change knows that wall-clock differences
across it mean nothing"). `loom_services.rs` declines to model the clock for
the same reason. Fix: a sequence count that is odd during a set, with the
reader retrying a bounded number of times; or the count bumped before and
after.

**E8.** On a PC, `GetTime` reads the CMOS clock. OVMF and most firmware
report `EFI_UNSPECIFIED_TIMEZONE`, which the specification defines as "the
time is interpreted as a local time". The code takes it as UTC (a choice it
has to make) and then compares it with its own CMOS reading taken as UTC. The
two are the same clock read the same way: they always agree. The log then
says "which the firmware's time confirms" and the note says agreement "shows
it keeps UTC". Only a firmware that reports a real zone shows anything. A
machine that also runs Windows keeps local time and will be hours out with a
log line saying it was confirmed.

Smaller: `TIME_SET` has no upper bound. `set(u64::MAX)` is accepted, the
reading saturates and the clock stops (confirmed by test). The holder of
`WRITE` is trusted, but a bound (below 2^63, say) costs one comparison. The
step count has 56 bits and wraps silently; unreachable.

### 1.8 The four calls, and nits

Checked: the capability is looked up under the caller's table lock; kind,
then which service, then rights, then arguments; unknown flags are `INVALID`;
errors answer zeroed result words; nothing reads or writes program memory;
the library wrappers match the register layout. Derived and revoked
capabilities go through the generic paths, and a capability deleted between
the check and the answer was held at the call, which is all any call
promises.

Teardown: the boot code releases its own references to the two service
objects (`kernel/src/kmain.rs`, the loop after `spawn`). So `object.rs`'s
"made at boot and never destroyed" is not what happens: when the last
capability to a service is deleted, the object goes by its count and the
service cannot be reached again until reboot. That is consistent with
capabilities and harmless; the `unreachable!` at `scheduler/teardown.rs` 594
is safe because a service has no budget and so is never a `DESTROY` victim.
Worth one sentence in the note.

Nits:

1. `fill(entropy, &mut [])` answers `Ok(Quality(0))` with no call: no
   capability check.
2. `add(entropy, &[], 0)` likewise.
3. `ENTROPY_ADD` does not require the bytes past `length`, or the unused
   argument words, to be zero; they cannot be given meaning later.
4. `kernel/src/arch/x86_64/rtc.rs`'s header says the CMOS clock is read "when
   the firmware gave no time"; it is always read. `boot_time`'s comment in
   `services.rs` 40-42 is stale the same way.
5. The CMOS index register is left pointing at status B.
6. The update-in-progress wait is up to a million port reads: seconds under a
   hypervisor if the bit sticks.
7. The PL031 is read without looking at the node's `status`.
8. `RDRAND` alone is credited 256 bits for eight words; Intel's generator is
   128 bits strong. The note says so; the word "seeded" then promises less
   than it seems.
9. Reseed work is not in the hold table of `docs/realtime.md` section 7.
10. The note's section 11 can now say: Linux's interval is 60 s and its boot
    check is as in 1.4 above, both read from v6.12.
11. `core/src/entropy.rs` 433 can use `saturating_add`.

---

## 2. `docs/queue.md`: the critical read

Read in full, with `docs/no-direct-map.md`, `docs/teardown.md` and
`docs/revocation.md` in full, and the sections it cites of `docs/ipc.md`
(4.4, 4.7, 4.12, 4.13, 4.14), `docs/limits.md` (4.2, 6, 8),
`docs/locking.md` (3.9, 4, 4.1, 5), `docs/realtime.md` (7) and
`docs/speculation.md` (2). Code looked at: `After::Work` and `Flow::Working`
in `core/src/scheduler.rs`, `stop_thread` and `destroy_object` in
`scheduler/teardown.rs`, `Notification::next_waiter` in `core/src/ipc.rs`,
the lock ranks in `core/src/sync.rs`, `Making` in `scheduler/allocate.rs`.

Not checked: the note's 21 outside sources; the fast path's conditions in
code (`docs/ipc.md` 4.11); the admission arithmetic of `docs/realtime.md`
section 8.

### 2.1 What holds up

- **Copy once, then check** (5.2) closes the double-read hole. No index and
  no size is read from shared memory. The kernel never reads the completion
  array.
- **No fault is possible** on queue memory, given frames recorded at creation
  and given Q1 is fixed.
- **The completion array cannot overflow** for requests that complete once.
- **Citations of other notes are accurate**: teardown decision 2, the
  fairness of the world lock, mapping records under a capability, the wait
  epoch, "per message: nothing", `CANCELLED` named in `docs/ipc.md` and
  absent from `abi`, index masking not yet existing. `After::Work` is built
  as the note describes it.
- **The x86 column** of the barrier table and the store-then-load row on both
  architectures are right.

### 2.2 Must change before acceptance

**Q1. Queue pages can be freed under the window.** Section 13: "Completions
are posted without any global lock: the owner writes its own array through
its own core's window, with nothing held." Section 14: the memory cannot go
during an access because "removing it is an exclusive-mode step, which no
`ENTER` step overlaps". An exclusive holder waits only for cores that hold
the shared mark or a table (`docs/locking.md` 4.1 and 5). A core that holds
nothing is not waited for. So: core A, in `ENTER`, maps a completion page in
its window; core B, exclusive, revokes the memory capability, kills the
queue, drops its reference, and the frame is freed and handed to another
domain; core A writes 32 bytes into it. The same for reading a request. The
"dead" flag has the same problem if it is tested outside a section.

*Change:* every read of a request and every write of a completion, with the
test that the queue is alive, happens inside a section an exclusive holder
waits for: the caller's table lock today, the shared mark after limits L3.
Say so in 5.1, 8 and 13, and delete "with nothing held". Add the loom model:
a kill on another core against a completion write.

**Q2. Where does the rest of a chain wait?** A chain's first request is
stepped or parked; the others must not start until it ends. Section 8 step 5
speaks of "requests held back ... by links", still in the array, so the one
request head stops at them and every later request in the array waits too.
Section 10's table says a stepped or parked request "blocks later requests:
only its chain", and 6.3 says the ten requests behind a long `ALLOCATE` do
not wait. For that the kernel must move past the chain, which means keeping
its later requests somewhere: section 9 says nothing is stored, and 5.2 says
each entry is read once.

*Change:* choose. Either the head stops at a chain that is waiting (simple;
then say plainly that a chain with a parked `WAIT` in it stops the queue, and
drop "only its chain"), or the waiting members are copied into in-flight
records (then they count against `f`, the record grows by 64 bytes, and the
table in section 9 changes). The first is enough for stages Q1 and Q2.

**Q3. Work pushed onto other parties' paths.** `docs/realtime.md` section 7
bounds three rows by the 64 threads: "64 waiters woken by a signal", "a
device interrupt's delivery: 64 waiters", "deadlines falling due: 64
entries". `Notification::next_waiter` walks every waiter comparing masks.
With in-flight records as waiters and timer entries, each thread brings up
to 256: 16 384 at today's limits, unbounded after L4. The walk is done by
the signaller, by the interrupt path, or in a timer interrupt on whatever
thread is running. Section 9 ("costs the signaller ... constant"), section
14 ("each costs the signaller a constant") and section 17 ("adds no row
longer"; "wakes at most one thread") do not survive this. A program that
holds `WAIT` on a notification someone else signals can make each `SIGNAL`
cost 256 mask comparisons a thread it has, and can park 256 `TIMEOUT`s a
thread on one instant.

The scans have the same factor. `destroy_object` walks all threads for
waiters of a notification that goes; the budget's last step walks all
threads for `Work::Destroy`; `held_up` walks all threads' `making`; section
12 finds a parked `WAIT` through a revoked capability "the way a queued send
... is found today", which is a walk. Each becomes threads times `f` inside
an exclusive hold.

*Change:* a rule and a table. Proposed rule (decision 2): at most one parked
request a queue on any one notification; `MULTI` and several masks are
merged in the queue, not in the notification's list. Timer expiry and waiter
walks take a fixed number of entries a hold (limits L4 already plans this
for threads; say that records are included). In-flight records are found
from what they depend on by a list through the record, never by a scan, and
the record's size in section 9 includes those links. Section 17 then lists,
row by row, what each existing bound becomes.

**Q4. Signalling the queue's notification.** Section 13: under the lock of
the object waited on, the result is stored, a bit set, "then the owner is
woken ... or the queue's notification signalled". `docs/ipc.md` 4.13 allows
one IPC object lock at a time; signalling a second notification needs its
lock. And nothing stops queue B from parking a `WAIT` on the notification
that is queue A's. Then one `SIGNAL` readies A's record, signals A's
notification, which readies B's record, which signals B's notification, and
so on through as many queues as an attacker has threads; two queues that
wait on each other's notifications form a loop. Whether the loop ends
depends on whether the signal is made only when the ready bit goes from
clear to set, which the note does not say.

*Change:* state that the first lock is dropped before the second is taken;
that the queue's notification is signalled only when the queue's ready word
goes from zero to non-zero; and bound the chain. The simplest bound: the
signal of a queue's own notification wakes thread waiters only, and a parked
`WAIT` may not be placed on a notification that is some queue's own
(`INVALID`). Add the loom model: two queues, each waiting on the other's
notification.

**Q5. Death, in the cases that are hard.** Section 11 says in-flight
requests are ended "by whoever caused the death, in its own steps: one ... a
step". Three cases do not fit.

- *The queue kills itself.* An inline `DELETE` of the queue's own
  capability; a `REVOKE` or `DESTROY`, submitted through the queue, that
  reaches the queue's memory or budget. The in-flight record of the request
  that is running is among those to be freed. Section 12 covers only "a
  `DESTROY` request whose budget pays for the owner". *Change:* `ENTER` holds
  a reference to the queue while it runs; a request that kills its own queue
  runs to its normal end or stopping point, no completion is written,
  `ENTER` answers `GONE`; say what a `DESTROY` left half done by this looks
  like to the caller (the budget is dying; it calls `DESTROY`
  synchronously).
- *The owner ends on a path that is one hold.* `stop_thread`
  (`scheduler/teardown.rs`) retires a thread at once; a domain's end stops
  64 threads in one hold (`docs/realtime.md` section 7). With up to 256
  records a thread to unlink from notifications and timers, and half-made
  allocations to drop, these holds grow by that factor, or the work must be
  left for steps by someone. `EXIT` and a fatal fault have no caller left to
  take steps. *Change:* death is a constant-time mark under the exclusive
  hold; the records are ended afterwards in steps by a named party. The
  kernel-made thread that already finishes an ending domain
  (`docs/teardown.md` section 9) is the obvious one, and a `DESTROY` that
  finds a dead queue takes its steps as it does for a domain being freed.
- *An owner blocked in `ENTER` when the queue dies* must be woken with
  `GONE`. Not said.

**Q6. Liveness and overflow.**

1. Section 8 step 5: with no stepped request in flight, block until an event
   or the deadline. If nothing at all is in flight and `wait` is more than
   what is ready, with deadline `NEVER`, the thread blocks for ever. *Change:*
   return when nothing is in flight and no request can be taken.
2. `f` may be 0 (section 4). A stepped or parked request on such a queue can
   never be taken; it "stays in the array", which is "not an error", and
   everything behind it stays too. The same for a `DELETE` that turns out to
   need steps (see Q7). *Change:* a request that can never have a record
   completes with a status.
3. Section 9: a `MULTI` wait "writes its next completion only when a place
   is free". Places are reserved one for each in-flight request. If "free"
   counts reserved places, a `MULTI` completion can take the place kept for
   another request's only completion, and the array overflows after all.
   *Change:* a `MULTI` completion needs a place beyond all reservations, its
   own included.
4. Section 11: "a flag cancels everything in flight" is up to 256 unlinks
   under 256 object locks in one inline request, and section 8 step 2's
   flush is up to 256 completions in one stretch. Section 17 allows "one
   request or one step". *Change:* both take a fixed number a stretch.

### 2.3 Should change

**Q7. Stale against the tree.** The note was committed at 03:41; by evening
`master` had ABI 2.0 (caller-chosen slots), handles, limits L1, and L2 with
all four steps.

- Stage Q0 is "in progress, separately": slots and handles are built. What
  is left of Q0 is `status::CANCELLED` and the index clamp.
- Stage Q2 "needs limits L2, so that stepped `MAP` and freeing are written
  once, in this form". They have been written, in the other form: state in
  the thread's record, as `After::Work` (`docs/limits.md` 4.4). Q2 now
  includes moving `MAP`, `MAP_INTO`, the stepped `DELETE` and the freeing
  steps into in-flight records. Its size estimate should be redone.
- `DELETE` is listed as inline. As built it takes steps when the capability
  has many mappings or is the last reference to a large object, and which it
  will be is not known until it runs. *Change:* a request's kind is decided
  when it is taken, by what it finds; say what happens when it needs a
  record and none is free.
- Section 9, "after limits L1 ... until then to both counts": L1 is built.
- Sections 1, 8 and 10: "it adds no kernel thread", "the kernel has no
  threads of its own". Since L2 step 1 a domain that ends by itself "gets a
  thread of its own from the kernel to take the rest" (`docs/teardown.md`
  section 9). The argument against question 3 option (c) should be made
  without this premise, and Q5 can use the mechanism.
- Section 5.1, "the no-direct-map rule is kept in its present form": that
  rule was amended on 2026-12-14 (the kernel may hold sandbox frames as its
  own, `docs/no-direct-map.md` section 7).

**Q8. `BIND`.** Sections 1, 7, 10 and 12 rely on a server blocking in
`RECEIVE` with the queue's notification bound. Section 1 says `BIND` is "not
in the ABI". It is in no stage of section 21. Without it a single-threaded
server blocked in `RECEIVE` cannot learn that a parked request is ready.
*Change:* put `BIND` in the plan before Q3, or say what such a server does
without it.

**Q9. The barrier table (5.3), Arm column, first row.** "`stlr`, or `str`
followed by `dmb ishst`" for publishing a tail. The barrier must come
between the stores of the entry and the store of the tail, so before the
tail's `str`, not after it. As written the tail can be seen before the
entry. The second row (`ldr` of the tail, then `dmb ishld`, then the entry)
is right. For x86 add that "plain `mov`" holds for ordinary stores;
non-temporal stores need `sfence` before the tail. The same paragraph says a
header page "would be added in front" and that this moves nothing; it moves
every offset, so it is a new layout version. The table is for a design not
recommended, but the note says "for the record", and records get copied.

**Q10. `docs/limits.md` L4 does not know about records.** Its section 6
puts waiter lists and the timer tree "through the thread records". Stage Q3
needs a second kind of waiter and timer entry. If L4 is built first as
written, Q3 rewrites it. *Change:* one paragraph in `docs/limits.md` section
6 before L4 starts.

**Q11. The record size.** "About 128 bytes" for the tag, the operation's
state ("what `Thread::work` and `Scheduler::making` hold today"), a waiter
link and a timer link. Since L2 that state includes a mapping's progress and
the freeing steps, and Q2 and Q3 above add a list link or two and perhaps a
copied request. Measure `size_of` before fixing the charge in the ABI.

**Q12. Small.**

- `QUEUE_CREATE` by a thread that has a queue: which status? After a queue
  dies, may the thread make another? (It must: its memory may have been
  revoked by someone else.)
- A completion has two result words. Calls answer up to seven. Nothing
  queued today needs more, but there is no reserved way to widen a
  completion as `WIDE` widens a request.
- A request tail that moves back, withdrawing requests not yet taken, passes
  the check in section 4. Harmless; say it is allowed or refuse it.
- `core/src/queue.rs` and `core/src/tests/queue.rs` exist and are the run
  queues. The new module needs another name.
- A queued `ALLOCATE` charges its budget at the first step and may then sit
  unstepped for as long as its owner likes. That is no worse than holding
  the finished object, but `held_up` and the teardown code assume a thread
  with a half-made allocation is in the kernel. Say that this changes.

### 2.4 What a later stage would find impossible

Nothing found that closes a door. Three things make a later stage dearer if
left: Q10 (L4 built without records), Q7's second point (the stepped calls
now exist in the thread form), and Q2 if the choice is put off past Q2's
code. Question 2 option (b), completions written from any core, would need
everything in Q1 again for a writer that is not the owner: a signaller
holding someone else's frame under its window. The note's "the layout leaves
room for it" is true of the layout only.

### 2.5 Recommendation

**Not accepted as it stands. Accepted with the listed changes.**

- Before the accepting commit: Q1 to Q6 changed in the note. They are six
  edits to the text, not a new design, except that Q3 and Q4 need the
  owner's choice (decision 2 below).
- In the same edit or soon after: Q7 to Q12.
- Not before 2026-12-16. The accepting commit names the reader and the date
  the proposal was committed (2026-12-15, `70d6993`), and can cite this file
  for what the read found.
- The sections changed for Q1 to Q6 should be read once more by someone who
  did not write the changes. That can be short.

On the note's own five questions: this read found no reason to depart from
its recommendations (1a, 2a, 3a, 4a, 5a). Question 1 option (a) should carry
the rule of Q1 in its wording.

---

## 3. Decisions for the owner

**1. How to accept the queue note.**
(a) Make changes Q1 to Q6, have them re-read, accept the whole note.
(b) Accept stage Q1 only (inline requests, `LINK`, `QUIET`, no in-flight
records) once Q1, the self-kill part of Q5 and the first item of Q6 are in
the text; sections on stepped and parked requests stay a proposal until Q2
to Q6 are settled.
(c) Accept as written and fix in code.
*Recommend (b).* The must-change items other than those three only bite
when in-flight records exist. Stage Q1 is the cheap measurement of the
window's cost that the note itself wants before going further. (c) is what
the `CONTRIBUTING.md` rule was written to stop.

**2. What parked requests may cost other parties.**
(a) One parked request a queue on any one notification; walks of waiters and
of due timers take a fixed number a hold; a queue's own notification wakes
threads only and cannot itself be waited on by a parked request.
(b) A small fixed cap on parked requests a queue (16, say), and accept that
factor on the existing bounds.
(c) As written: up to 256 a queue, no rule.
*Recommend (a).* It keeps `SIGNAL` and interrupt delivery independent of
what waiters choose to do, which is the property section 14 claims. (b) is
simpler to build and moves every "64" in `docs/realtime.md` section 7 to
1 024.

**3. Key material on the kernel stack (E5).**
(a) Wipe the ChaCha20 and BLAKE2s working state and the output copies, as
Linux does, and add a check on the disassembly of the linked kernel (no
conditional branch in the block function; the frame cleared before return).
(b) Leave the code and narrow promise 4 to "the stored keys do not reveal
past output".
*Recommend (a).* It is a few lines, it is the point of the construction, and
the disassembly check also closes the note's own "nothing checks what the
compiler made of it".

**4. Seeds handed over at boot (E6, E4).**
(a) Keep full credit for the firmware's and the tree's seeds; refuse one
that is all one value; remove the tree's property instead of zeroing it;
keep partial credit across reseeds while unseeded.
(b) Credit boot seeds nothing and require a CPU source or a driver.
(c) Leave as is.
*Recommend (a).* (b) leaves every QEMU Arm machine in the matrix unseeded
and most real boards with them. The checks in (a) cost nothing and stop the
kernel printing "seeded" over zeroes.

**5. The wall clock's honesty (E7, E8).**
(a) Make a reading consistent (a sequence count, bounded retries), and log
"confirmed" only when the firmware reported a zone; otherwise "taken to be
UTC".
(b) Keep the lock-free pair and take the step count's promise out of the
note; change only the log line.
(c) Leave as is.
*Recommend (a).* The count is in the ABI for one purpose and should serve
it; the retry is two loads in the common case.

Fix without a decision: E1 (the tried fix is in 1.2), E2, E3, and the nits.
