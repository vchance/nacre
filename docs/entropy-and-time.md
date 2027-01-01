# Entropy and wall-clock time

Status: built 2026-12-15 as ABI 3.1 (`feature::ENTROPY`, `feature::WALL_CLOCK`),
on x86-64 (UEFI) and AArch64. The first two devices of the plan
(`ARCHITECTURE.md` section 10 and section 16 item 7; review decision 10). What
is not built is in section 10, and what was not verified in section 11.

Revised after the independent review (`docs/review-entropy-and-queue.md`,
findings E1 to E8 and its nits; the owner's decisions are
`docs/review-2026-12-15.md` section 12g). What changed is said where it
applies, and listed in section 15.

## 1. What there is

Two kernel services, each one object made at boot and reached only through a
capability:

- **The random number generator.** A holder with `READ` gets 32 bytes a call.
  A holder with `WRITE` may mix bytes in; with `CONTROL` as well it may vouch
  for them.
- **The wall clock.** A holder with `READ` gets the time. A holder with
  `WRITE` may set it.

The root task is given both with every right, and a boot seed. It hands on
capabilities with fewer rights (`DERIVE`, `DOMAIN_GIVE`), so a program can read
random bytes or the time only if whoever started it decided so.

The two objects are counted like any other. The boot code gives up its own
references once the root task holds its capabilities, so if every capability
to a service is deleted the object goes, and that service cannot be reached
again until the machine restarts.

## 2. Why these are kernel objects and not device capabilities

`docs/devices.md` section 1 says the kernel drives only what it cannot do
without. Both are over that line, for different reasons:

- **Entropy.** The sources that exist before any driver runs are CPU
  instructions and what the firmware or boot loader left behind. Neither is a
  device a program can be handed: an instruction is ambient (a program can
  execute `RDRAND` itself, see section 3), and the firmware's seed is gone
  after boot. The mixing must also be one place: two programs that each
  seeded their own generator from the same boot seed would produce the same
  stream. Future users inside the kernel (section 10) need it too.
- **Wall-clock time.** Hardware clocks are read once (section 7), which needs
  no driver, and carrying the reading forward needs the monotonic clock,
  which is the kernel's. A user-space time server would work, and every
  program wanting the date would pay an IPC round trip for one addition.

They are a new object kind, `Object::Service`, not two new uses of the device
control: the device control is the authority to *claim hardware*, held by
whoever finds devices, and reading a random number claims nothing. A separate
capability lets a sandbox be given randomness and nothing else.

Devices that give entropy (virtio-rng, a TPM, a hardware generator on a
board) stay out of the kernel, as the owner decided: their drivers are
programs, which feed the pool through `ENTROPY_ADD`. None is built; virtio-rng
does DMA and waits for the IOMMU (`docs/iommu.md`).

## 3. Threat model for the generator

As `ARCHITECTURE.md` section 3: the attacker runs code in one or more domains,
makes any system call, and measures time. Firmware, the device tree, CPU
microcode and (in a VM) the hypervisor are trusted.

**Promised**, once the generator says it is seeded:

1. Output cannot be told from random bytes by anyone who does not know the
   generator's keys, including a program that holds an entropy capability and
   reads as much as it likes. An answer that says "seeded" comes from a key
   made after the generator was seeded, on every core: a core that took a
   weak key before then makes its key again first (section 8).
2. One holder's output says nothing about another's, or about its own earlier
   output: a key that produced output no longer exists when the output is
   handed over.
3. A program can add anything to the pool (with `WRITE`) and not make the
   output easier to guess, nor claim it is seeded without `CONTROL`.
4. Reading the kernel's memory at one moment does not reveal output already
   given out (backtracking resistance). The key that gave the output is
   replaced before the output is handed over, and what the work left behind
   is overwritten before the call returns: the cipher's state, the hash's
   working words, the block the output came from, the call's copies of the
   bytes, and the stack the call used ("Wiping", below). Two things are
   outside this and stay readable: the output itself in the reader's saved
   registers, which is the reader's own and is there until it next runs; and
   whatever a CPU register held when the call returned, until the register is
   used again. The kernel's memory also stops being useful for *later* output
   at the next reseed if the machine has a CPU source: within a minute, on a
   machine where anything reads (section 5).
5. The call never blocks, and takes a bounded time. The longest is the read
   that does a reseed: `docs/realtime.md` section 7 has its bound.

**Not promised:**

- **Anything, if no trusted source exists.** Then the generator is *not
  seeded*: it says so, and refuses unless the caller asks for weak output
  (section 6). Weak output is a deterministic function of the kernel image,
  the order of events and the cycle counter at a handful of moments.
- **That a source deserves its credit.** The kernel cannot measure entropy. It
  takes a CPU instruction, the firmware and the device tree at their word.
  A CPU or hypervisor that returns predictable values, a firmware whose
  generator is a counter, or a device tree that is a file with a seed written
  into it once: each leaves a "seeded" generator predictable to whoever knows
  the trick. Mixing several sources means all of them must be bad at once.
- **VM snapshots and clones.** A virtual machine resumed twice from one
  snapshot has the same keys both times and gives the same bytes, until a
  reseed mixes in a CPU source that differs between the two (within a minute,
  and only if there is one). There is no VM generation ID driver. Do not clone
  a running Nacre and expect distinct keys.
- **Early boot.** The kernel itself uses no random numbers before the
  generator is first seeded, because it uses none at all yet (section 10). The
  boot seed is drawn after every boot source has been mixed, so it is as good
  as the generator is; on a machine with no source it is weak and says so.
- **Strength beyond the sources.** Seeded from `RDRAND` alone, the output is
  no stronger than the CPU's own generator (128 bits on Intel's). The quality
  word says which sources were used.
- **Side channels.** The ChaCha20 and BLAKE2s code has no secret-dependent
  branch or table lookup. The review read the compiled code of the crate for
  both targets and found none either; that was the crate built alone, not the
  linked kernel, and no check in CI repeats it.
  Values that other cores can sample on CPUs with SRBDS get no credit
  (`docs/speculation.md` section 4.4). A program that can read the cycle
  counter learns when another program called, not what it got.
- **Secrecy of what a program does with its bytes**, and anything against an
  attacker inside the kernel.
- **A program's own instructions.** A program can execute `RDRAND` or read
  `RNDR` itself; no capability gates that, and it gets none of the mixing.

Key material is kept in the scheduler's static state and the per-core tables
(`kernel/src/percore.rs`), which are kernel memory no program maps. Output
passes through the caller's saved registers, which are kernel memory until it
runs.

**Wiping.** A compiler may drop a store that nothing reads, and keeps values
where it likes, so "overwritten" needs more than an assignment. Two things are
done (`core/src/entropy.rs`, whose only `unsafe` is these writes):

- *What has a name* is zeroed with volatile writes, which the compiler must
  keep: the ChaCha20 working and initial state (the initial state holds the
  key just replaced, and the block follows from the two), the BLAKE2s message
  and working words, a hasher's chaining value and block when it is dropped,
  seeds and derived keys, the 64-byte block of every read, `ENTROPY_READ`'s
  byte buffer and result words once the caller's registers hold them, the
  boot seed's copies once its page holds it, and the boot code's buffers of
  firmware, device-tree and CPU bytes. Blocks and digests are written through
  references, not returned by value, so that there is one copy to wipe.
- *What has none*, a register the compiler spilled or a copy it made when a
  value moved, is in stack memory. So `mix`, `reseed`, a read and the
  `ENTROPY_READ` call each do their work in a function that is never inlined,
  and when it returns the stack it and everything it called used is
  overwritten (`scrub_stack`, 3 KiB; the deepest chain is 1 760 bytes on
  x86-64 and 1 680 on AArch64 as built).

`scripts/check-wipe.py` checks this in the **linked release image** of each
kernel, in CI: the wipe functions are there and store; the functions that
hold key material call them as often as the source does; every chain of
calls that reaches ChaCha20 or BLAKE2s is followed by a scrub; and no such
chain is deeper than the scrub reaches. Its limits are in its header, and
are the limits of promise 4: registers are not cleared; the function that
scrubs cannot scrub its own frame (so it holds only references); "followed
by" is read from the order of the calls, not from control flow; a call
through a pointer is not followed; a debug build has frames larger than the
scrub; and a kernel that panics stops with its stack as it is.

## 4. Sources

| Source | Where | Credit | Taken |
|---|---|---|---|
| `RDSEED` (x86-64, CPUID.7.0:EBX[18]) | `arch/x86_64/random.rs` | 64 bits a word, 4 words | at boot and at every reseed |
| `RDRAND` (x86-64, CPUID.1:ECX[30]) | same | 32 bits a word, 4 words (8 if `RDSEED` gave fewer than 4 this time, or there is none) | same |
| `RNDRRS` (AArch64 FEAT_RNG, `ID_AA64ISAR0_EL1` bits 63:60) | `arch/aarch64/random.rs` | 64 bits a word, 4 words | same |
| `RNDR` | same | 32 bits a word, 4 words (8 if `RNDRRS` gave fewer than 4 this time) | same |
| UEFI `EFI_RNG_PROTOCOL.GetRNG`, default algorithm, 32 bytes | `arch/x86_64/firmware.rs` | 256 bits; none if every byte has one value | once, before `ExitBootServices` |
| Device tree `/chosen` `rng-seed` and `kaslr-seed`, up to 64 bytes | `arch/aarch64/services.rs` | 8 bits a byte; none for a property whose every byte has one value | once; then removed from the tree |
| `ENTROPY_ADD` with credit (a driver) | `core/src/scheduler/services.rs` | what the caller says, at most 8 bits a byte | whenever called |
| `ENTROPY_ADD` without credit | same | 0 | whenever called |
| The cycle counter (TSC, `CNTVCT_EL0`) at boot and at each reseed | both | **0, always** | boot, reseeds |

The generator is **seeded** when 256 bits have been credited. One full source
is enough. Credit short of that is kept until it is whole, however many reads
and reseed times come between (section 5).

**Boot seeds are looked at once.** A firmware or device-tree seed is trusted
and credited in full (owner's decision), with one check: a seed whose bytes
all have one value is not mixed and not credited, and the kernel says
`entropy: ... was refused`. That is what a `GetRNG` that answered success
without filling its buffer, a seed somebody zeroed in place, and a consumed
`kaslr-seed` look like; a real seed of eight bytes looks like it once in
2^56. The check cannot tell a counter, or a seed that is the same at every
boot: those are trusted with the firmware (section 3).

Rules for the CPU instructions, and why:

- **Probe before use.** CPUID or the ID register, then four samples: an
  instruction that fails, or gives the same value twice running, is not used.
  Linux makes a check of this kind at boot. It catches the AMD family 15h/16h and early
  Zen 2 fault where `RDRAND` gave all ones after suspend while reporting
  success.
- **Zero and all ones are refused** from every instruction. AMD's bulletin
  for the Zen 5 `RDSEED` fault (AMD-SB-7055, CVE-2025-62626: the 16-bit and
  32-bit forms return zero with the carry flag set) advises treating zero as
  failure; only the 64-bit forms are used here. The cost is two values in
  2^64.
- **Retries are bounded.** `RDRAND` ten times, as Intel's guide says a working
  CPU never needs more. `RDSEED` sixteen times with `pause` between: it fails
  legitimately when the entropy source is drained, which another program can
  cause on purpose. After that the source gives what it got and the reseed
  goes on without the rest; a failure is counted. So a program draining
  `RDSEED` can delay fresh entropy and cannot stall the kernel.
- **No credit where other cores can look on** (SRBDS, `docs/speculation.md`
  4.4). On an affected Intel CPU whose microcode does not stop it, both
  instructions are mixed in and credited nothing; the log says so.
- **`RDRAND` and `RNDR` at half credit.** They are the output of a generator
  the CPU reseeds when it likes; `RDSEED` and `RNDRRS` are closer to the
  noise.
- The other cores are assumed to be the same CPU as core 0.

Not sources, on purpose: interrupt timing and "jitter" loops with credit.
Linux credits both. Under emulation the cycle counter is close to
deterministic, and nothing here can tell emulation from hardware, so timing is
mixed in (it cannot hurt) and credited nothing. A machine with only timing is
not seeded.

`kaslr-seed` is taken as well as `rng-seed` because the kernel has no other
use for it. Both are **removed** from the tree, since the root task is given
the tree (`docs/devices.md` section 8) and a seed others can read is not one:
the whole property is overwritten with no-op tokens (`fdt::remove_chosen`, as
Linux's `fdt_nop_property`), so the bytes are gone from the blob and the tree
is otherwise as it was. They are not zeroed in place: that leaves a 32-byte
property of zeroes, which a tree presented a second time would offer as a
seed. Seed bytes past 64 are discarded with the property, unread.

## 5. Construction

The one Linux has used since 5.17 [1], smaller. All of it is
`core/src/entropy.rs`, with no dependency, and safe Rust but for the volatile
writes that wipe (section 3).

**Pool.** One running BLAKE2s-256 state [3]. Every input is hashed in as
(source, length, bytes). A hash, not an XOR or an LFSR: an input chosen by an
attacker who knows the pool cannot cancel what is there.

**Extraction** (at seeding, and at each reseed):

```
seed  = BLAKE2s(pool)
pool  = new BLAKE2s keyed with BLAKE2s(key = seed, 0x00)
base  = BLAKE2s(key = seed, 0x01 ‖ base)
```

and `seed` is wiped. Linux derives its two keys the same way [1]; the
difference is that the old base key is hashed into the new one, so that a
reseed from a pool the attacker happens to know cannot make things worse, and
that fresh `RDSEED` output goes through the pool rather than into this step.

**Output: fast key erasure** [2]. A core has a 32-byte ChaCha20 key [4]. One
read computes one block of key stream (counter 0, nonce 0): the first 32 bytes
replace the key, the last 32 are returned. A key is never used twice and never
outlives its output. 32 bytes a call is one block, so there is no longer path.

**Per core.** A core's key is derived from the base key by the same step (one
block with the core's number as nonce: half replaces the base key, half
becomes the core's key) when the core first reads and whenever the base key's
generation has changed. Only then does a read take the shared lock. Otherwise
it takes the lock of its own core's state, which no other core takes on that
path, so reads on different cores do not touch a shared cache line except the
generation and the quality word, which they only load. The world lock is not
taken at all (section 8).

**Reseeding.** The first read after the reseed time does it; others at the
same moment read on with the keys they have. It gathers the CPU sources and
the cycle counter, mixes them, and extracts; every core's next read rekeys.
The interval is the uptime, held between 5 and 60 seconds: early reseeds come
sooner, as in Linux [1], whose interval is `max(1 s, uptime / 2)` until the
uptime reaches 120 s and 60 s after that, on a timer (v6.12,
`drivers/char/random.c`, as the review read it). Nacre's early intervals are
about twice Linux's. There is no timer: a machine where nobody reads random
numbers does no work for them, and the reseed is done in the reader's call
(`docs/realtime.md` section 7 has what that holds up).

**Before the generator is seeded** the reseed time still gathers and mixes
(a CPU source that failed at boot may answer later), but it does not
extract, and credit only rises. The pool is extracted once before seeding,
for the first weak key, and then when the credit reaches 256 bits. The
reason is the reader of weak output: if the pool were extracted between two
small credits, that reader could search each piece on its own, and pieces
that add up to 256 bits would not be a seed. Linux does no timed reseed
before its generator is ready for the same reason. One case is left, as in
Linux: credit that went in *before* the first weak read can be searched by
whoever reads weak output if it was small, so a seed credited as `k` bits
before that read and `256 - k` after is, against that reader, as strong as
the larger of the two: 128 bits at worst. On the machines that exist the
boot sources go in before any read, in one piece.

**Seeded is published last.** The extraction that seeds stores the new
generation and then sets `SEEDED`, and a reader loads the quality word
before the generation, so a reader that sees `SEEDED` also sees that its
key is old and makes it again from the seeded base key (review E1).

## 6. Interface

| call | arguments | results |
|---|---|---|
| 39 `ENTROPY_READ` | entropy, flags (`ALLOW_WEAK` or 0) | quality, w0..w3 (32 bytes) |
| 40 `ENTROPY_ADD` | entropy, length \| credit << 32, w0..w3, 0, 0 | |
| 41 `TIME_READ` | clock | wall, monotonic, info, boot, and from 6.1 bound, zone, standing |
| 42 `TIME_SET` | clock, wall | |
| 70 `TIME_SET_FROM` (6.1) | clock, wall, source, bound, zone | |

Programs use `user::entropy::{fill, fill_weak, quality, add}` and
`user::time::{now, set}`; the numbers are not the stable interface.

What a call does not take must be zero, so that it can be given a meaning
later: `ENTROPY_ADD` answers `INVALID` for a bit set in the bytes of its
words past `length`, or in the two argument words after them.
`user::entropy::add` passes zeroes. `fill`, `fill_weak` and `add` make one
call even for an empty buffer, so the capability and, for `fill`, the
generator's state are always checked.

**No memory is touched.** Bytes are returned in registers, 32 a call, and
`fill` loops. The kernel has no path that writes a program's memory (there is
no kernel map of RAM, `docs/no-direct-map.md`), and this adds none: no window
mapping, no fault to handle, no address-space lock, nothing left behind in a
mapping. A 32-byte key is one call.

**Rights.** `READ`: read. `WRITE`: add, uncredited. `WRITE | CONTROL`: add
with credit. To restrict a program to reading, derive with `READ` only; to let
a driver feed the pool and not read it, `WRITE | CONTROL` only. A capability
to one service is `NO_CAPABILITY` for the other's calls.

**Who holds it (the owner's decision of 2027-01-01).** Every program the shell starts with a start block is given a `READ` copy of the
generator (`start::kind::ENTROPY`, `docs/design-posix.md` 4.2), so that a program gets real random numbers without asking each time. Never
`WRITE` or `CONTROL`: no program can add to the pool or credit it. If the generator is not seeded (a CPU with no source, and no driver that
added one), `fill` is `NotReady` and a program gets an error, not weak numbers; `fill_weak` stays a call a program must name.

**When there is no source.** `ENTROPY_READ` answers `NOT_READY` at once, with
the quality word (which sources exist, `SEEDED` clear) and no bytes. It does
not block: nothing in the kernel would ever wake it, since only a driver's
`ENTROPY_ADD` can change the answer, and a program is free to wait for that
itself. With `ALLOW_WEAK` it answers bytes and the same quality word, so the
caller knows what it got. The kernel prints `entropy: NOT SEEDED` at boot.
`user::entropy::fill` never passes `ALLOW_WEAK`; a program must ask for weak
bytes by name (`fill_weak`). `fill_weak` says whether the buffer is fit for
keys, and a buffer is only as good as its weakest part: the answer has
`SEEDED` only if every call that filled it did. A buffer the generator was
seeded half way through is weak.

**The quality word.** Bit 0, `SEEDED`; bits 8 to 14, every source that has
gone in since boot (`abi::entropy::quality`). It never loses a bit.

**Boot seed.** The root task's slot `abi::boot::SEED_SLOT` holds a one-page
memory object, read only: 32 bytes from the generator and their quality word.
It is what a root task has before its first call, for whatever it randomises
itself. It is in a page of its own, not in the boot information, because the
root task passes the boot information on to the shell. The root task copies
what it wants and deletes the capability, which frees the page. Nothing in the
tree uses the seed yet: the root task checks it and says what it was given.

## 7. Wall-clock time

**Representation.** Nanoseconds of UTC since 1970-01-01T00:00:00, not counting
leap seconds: Unix time, in a `u64` (good until 2554). `TIME_READ` returns it
with what the monotonic clock read at the same instant, so a program can
convert its own monotonic timestamps without a second call.

**Distinct from the monotonic clock.** `CLOCK` (call 13) is the scheduler's:
it never steps and has no epoch. The wall clock is `boot + monotonic`, where
`boot` is one number: the wall-clock time at which the monotonic clock read
0. So the wall clock never goes back either, until someone sets it. Intervals
and deadlines stay on `CLOCK`.

**Sources.** Read **once, at boot**, and carried forward by the monotonic
clock; the hardware clock is not read again.

| Source | Machine | How |
|---|---|---|
| CMOS clock (ports 0x70, 0x71) | x86-64 | Always read, in the kernel's start, until two readings agree, outside an update (waited for at most 10 ms); BCD or binary, 12 or 24 hours; years are 20xx. *Taken* to keep UTC. Used when the firmware's time is within five minutes of it, or when the firmware gave no time |
| UEFI `GetTime` | x86-64 | Called before `ExitBootServices`, with the TSC beside it; after that the kernel makes no firmware call. A time zone the firmware gives is applied (UTC = local + zone); with none the time shown is taken to be UTC. Used when the CMOS clock is more than five minutes from it, or cannot be read. A time past what the representation holds (July 2554) is no time |
| PL031 named by the device tree | AArch64 | The data register, seconds since 1970, read on the boot tables. Not if its node, or one above it, has a `status` that is not `okay` |

**What "confirmed" means on a PC.** The firmware's time is the CMOS clock's,
read by the firmware. Most firmware, edk2 among it, gives no time zone with
it, which UEFI defines as "the time is interpreted as a local time"; the
kernel has to take it as something and takes it as UTC, as it takes the CMOS
clock. Two readings of one clock, read the same way, always agree, and their
agreeing shows nothing. So the boot log says the clock is `confirmed as UTC
by the firmware's time and zone` only when the firmware gave a zone and its
time, as UTC, is the CMOS clock's. Otherwise it says `taken to be UTC:
unconfirmed (firmware gave no zone)`. A machine that also runs Windows keeps
local time in the clock, and Nacre's clock is then wrong by the zone's
offset, with a log line that says it was not confirmed, until a time service
sets it. Where the firmware gave a zone and the CMOS clock is far from its
time, the firmware's time is used and the log says the CMOS clock does not
agree (`core/src/wallclock.rs`, `pc_boot_time`).

Not sources: UEFI on AArch64 (the kernel boots there as a Linux Image with a
device tree, not as a UEFI application); other device-tree clocks (the
allowlist's only RTC is the PL031); a Raspberry Pi has no clock at all.

A reading before 2024-01-01 (`abi::time::EARLIEST`) is a clock whose battery
died, and is treated as no clock.

**No clock.** `TIME_READ` answers `NOT_READY` until a program sets the time.

**Setting.** `TIME_SET` needs `WRITE`, which the root task holds. It gives it to
the shell (T3 of docs/design-tls.md), in the kernels that have `tls`, for the `date set` command that a person types; nothing
else gets it (`tls` and the file service hold `READ`), and a time service would be given it as well. A time somebody
set is **not** a confirmed one: the file service does not drop history by age on any clock (docs/filesystem-service.md 5). It replaces `boot`, so the clock steps, in
either direction. `TIME_READ`'s info word counts the steps, and says the
source is now `SET`: a reader that sees the count change knows that wall-clock
differences across it mean nothing, and a reader that sees the same count in
two readings knows that no step came between them. That second half can be
relied on: a reading's time and its count are of one moment (section 8).
`TIME_SET` answers `INVALID` for a time before `EARLIEST`, or of 2^63 ns or
more (the year 2262), which the clock could not carry forward. Nothing is written back to the hardware
clock: the PL031 is on the device allowlist and can be given to a driver; the
CMOS clock is not handed out.

**Precision, drift and leap seconds: the policy is to do nothing in the
kernel, and say so.**

- A hardware clock has one-second resolution and is read at an arbitrary
  point in its second, so the wall clock starts up to a second slow. (UEFI
  has a nanosecond field; OVMF leaves it 0.) The kernel does not wait for the
  second to turn, which would cost up to a second of boot.
- From then on it runs at the rate of the cycle counter as the kernel
  calibrated it. That is typically tens of parts per million off, seconds a
  day. Nothing slews or disciplines it. A time service corrects it by
  stepping; a rate adjustment for smooth correction is not built.
- Leap seconds are not known to the kernel. During one, the wall clock runs a
  second ahead of UTC until it is set. A hardware clock showing second 60 is
  read as 59. Smearing, if wanted, is a time service's choice.
- `boot`, as reported, changes when the clock is set: it is the best current
  belief about when the machine started, not a record. The kernel prints the
  first value in its log.

No NTP, no time zones, no calendar.

**How good the time is (6.1, `docs/design-time.md`).** `TIME_SET_FROM` sets
with a source (`SET`, `NETWORK`, `UNPROVEN`, `ZONE`), a bound and the zone the
owner gave, and needs `WRITE` as `TIME_SET` does; with no time it changes the
zone alone and counts no step; not the zone of a `ZONE` time, which was worked
out with it. `TIME_READ` gives every reader the same three:
the bound, grown by 100 parts per million of its age, or 0 for unknown (every
boot reading, and `TIME_SET`); the zone; and the standing of a boot reading, so
that a program can say what the log says (`abi::time::standing`). The kernel
does not apply the zone: the time is UTC as it was given. A zone is a word a
person gave, and nothing checks it.

## 8. Locks and the hot path

None of the five calls takes the world lock. Each looks its capability up in
the caller's table (that table's lock), lets it go, and then:

- `ENTROPY_READ`: the lock of this core's generator state, uncontended by
  construction; the shared entropy lock only to rekey after a reseed, or to do
  the reseed, held for a hash and a block. `Host::fresh_entropy` (the CPU
  instructions) runs with no lock held. After the locks are let go, the stack
  the call used is overwritten (section 3).
- `ENTROPY_ADD`: the shared entropy lock, for one hash update.
- `TIME_READ`: none, unless a setter is in its way four times running.
  The clock's five words (the time at boot, the source with the count of
  steps, the bound, when it was given, and the zone with the standing) are
  read as one by a sequence count: the count is odd while a setter replaces
  them, and a reader that finds it odd, or changed when it has loaded the
  words, loads them again. After four tries it takes the setters' lock once,
  so a read is bounded whatever setters do. No reading pairs the time of one
  step with the count of another (review E7).
- `TIME_SET` and `TIME_SET_FROM`: the clock's own lock, which only setters
  (and a reader as above) take, over a few loads and stores.

The generator's atomic words are ordered where a reader relies on it (the
generation is stored before `SEEDED` is set, with `Release`; a reader loads
the quality word with `Acquire`, then the generation). The rest are changed
under the shared lock, or are counters and the reseed time, where an old
value is allowed.

The entropy locks are unranked leaves: a core's state lock, then the shared
lock, and nothing under either. A capability deleted by another thread between
the lookup and the answer was held when the call was made.

Model-checked with loom (`core/src/loom_services.rs`): two cores taking their
first keys at once never share output; a reseed racing a reader; exactly one
of two cores does a reseed that is due; a read racing the `ENTROPY_ADD` that
seeds is never answered as seeded from a key made before (the review's model
for E1, which fails with the old order); a `TIME_READ` racing two sets
always has the time, count, bound and zone of one step, and the count never goes back;
two `TIME_SET`s at once are both counted.

## 9. Metrics

By the rules of `docs/metrics.md` (one writer a slot, always on), kept beside
the state they count rather than in the `CoreCounters` layout, which they join
when metrics pages exist:

| Level | Counter |
|---|---|
| Core | reads answered; of those, weak; reads refused; keys made from the base key |
| Kernel | reseeds; inputs mixed; bits credited; CPU source failures (after retries) |
| Kernel | wall-clock reads; times set |

The kernel prints them when the last program has ended (`entropy: ...`,
`wall clock: ...`), and the matrix checks them. No histogram: neither call
waits. The system-call counts per thread put the four new calls in the last
bucket, with the numbers that are no call: giving them buckets of their own
changes the counter layout, which is left for the metrics pages.

## 10. Not built

- **Any user of entropy.** Address-space randomisation (the loader's job, in
  `user::spawn`; `docs/review-2026-12-15.md` section 4), stack canaries, hash
  seeds, pointer-authentication keys (Arm; they wait for the kernel to enable
  PAC at all, `ARCHITECTURE.md` section 4), kernel ASLR. The capability and
  the boot seed are what they would use.
- **Drivers that feed the pool**: virtio-rng (DMA, waits for the IOMMU), TPM,
  board generators (the Pi's `bcm2711-rng200`). `ENTROPY_ADD` is their door.
- **A VM generation ID** (ACPI `VMGENID`), so snapshots and clones repeat.
- **Per-core probing** of the CPU instructions, and mixed core types.
- **UEFI on AArch64**: `EFI_RNG_PROTOCOL` and `GetTime` there.
- **Saving a seed across boots.** There is no storage.
- **A health test of the sources** beyond the boot check (no repetition-count
  or adaptive-proportion test as in NIST SP 800-90B).
- **A time service**: NTP, slewing, a rate adjustment, leap seconds, writing
  the hardware clock back, time zones.
- **Waking a waiter when the generator becomes seeded.** A program polls, or
  is started by whoever started the driver.
- **Shell commands** for either; the shell kernel's root task gives neither
  capability to the shell.
- **Budget charging** of the per-core state (32 bytes of key and four
  counters a core), with the rest of `docs/metrics.md`'s tables.

## 11. Not verified

- The ChaCha20 and BLAKE2s implementations pass the RFCs' vectors and vectors
  made with OpenSSL and Python; the review ran them against 43 and 420 more,
  made independently, and read the compiled code of the crate for
  secret-dependent branches and indices (none). They have had no
  constant-time analysis of the linked kernel.
- The construction follows [1] and [2]. The review checked it line by line
  against Linux v6.12 and found the two stated differences of section 5
  sound. Bernstein's design [2] was from the reviewer's memory, not fetched.
- Linux's reseed interval (section 5) and its boot check of `RDRAND` (eight
  samples on each CPU, five changes wanted; Nacre takes four on core 0 and
  wants all different) are now from the source, v6.12, as the review read it.
- Intel's guide [5] was read through its index and through others' citations
  of sections 5.2.1 and 5.3.1, not in full.
- UEFI's `Localtime = UTC - TimeZone` and its meaning of no zone are from
  the specification, 2.10 section 8.3, as the review fetched it. The
  daylight flag needs nothing: the specification has the zone itself changed
  when daylight time starts. Whether a given firmware gives a zone was not
  observed; edk2 is expected to give none.
- Nothing was run on real hardware: the CPU instructions, the firmware
  protocol and the clocks were all QEMU's (and Apple's hypervisor's).
- Whether real firmware's `GetRNG` is any good is the firmware's business;
  OVMF's is `RDRAND` where the CPU has it, else a virtio-rng device if one is
  attached, else absent.
- **The changes made after the review were not run under QEMU by their
  author**: by the owner's rule the matrix runs on hosted runners. What ran
  is in section 12, without the matrix. In particular the boot log's new
  lines, the tree with its seed removed as the root task sees it, the CMOS
  wait bounded by the clock, and the index register left at status D have
  been built and not booted.
- `scripts/check-wipe.py` was run with Apple's build of LLVM's `objdump`
  (21.0), not with the Rust toolchain's `llvm-objdump` that CI installs.
- The stack scrub rests on a function's frame lying where the frame of the
  call before it lay, which holds for the two targets as compiled and is
  what the script measures; nothing in the language promises it.

## 12. Tests

- Host (`core/src/tests/services.rs`, 32 cases): the primitives against
  published vectors, and BLAKE2s against itself however the input is cut;
  refusal when unseeded; credit and its cap; credit in pieces across refused
  reads, weak reads and reseed times (E4); determinism in the inputs; no
  repeated output across cores; key erasure (the stored key is the other half
  of the block that gave the output); one reseed when due; the old base key
  survives a reseed; monobit and chi-square over 64 KiB; the wipes, and a
  search of the stack after a read for the key and the output (E5); a boot
  seed of one value (E6); the library's `fill` loop against a generator
  seeded half way (E2: the test includes `rt/src/entropy/fill.rs` itself);
  the four calls' rights, statuses and results, `ENTROPY_ADD`'s refusals bit
  by bit; the clock following the monotonic clock and stepping when set,
  20 000 sets against two reading threads (E7), the bound on `TIME_SET`;
  firmware times at and past the last a `u64` holds and with every zone
  (E3); which reading a PC uses and what the log may say of it (E8); civil
  dates against Python's and against counting days.
- Device tree (`fdt/tests/seed.rs`): a seed property removed, its bytes
  nowhere in the blob, the rest of the tree reading as before, duplicates,
  every padding, trees cut short; devices by `status`.
- Loom: section 8. Six models, about 25 s.
- The linked image: `scripts/check-wipe.py`, section 3, in CI for both
  release kernels with and without the shell.
- Fuzzing: the system-call fuzzer's processes hold both capabilities with all
  rights, on an unseeded generator and an unset clock, and call the four calls
  with random arguments (`fuzz/fuzz_targets/syscall.rs`); the in-kernel fuzzer
  calls them holding neither.
- Matrix: `random` (`user/src/bin/random.rs`) holds read-only capabilities. It
  reads 4 KiB, checks no block repeats, a monobit count within five standard
  deviations and a chi-square of the byte values between 140 and 420 (mean
  255), reads the time and checks it against the monotonic clock, and checks
  it can neither add to the generator nor set the clock. The root task checks
  its boot seed, adds uncredited input, and sets the clock an hour forward and
  back (or for the first time, where there is none). The script checks, per
  machine, the sources the generator must and must not have, that an unseeded
  one refused, the counters, that the time is the host's to within three
  seconds, that a PC's two readings of its clock agree and the log says
  whether that confirms anything, and that the shell kernel's root task finds
  no seed property in the tree.

The statistical checks catch a broken generator (stuck, constant, repeating).
They cannot show that output is unpredictable; nothing run from outside can.

## 13. Machines in the matrix

As run under QEMU 11.1 with its edk2 firmware (`scripts/test-matrix.py`,
`machines`). The script checks each row.

| Machines | Generator seeded from | Wall clock |
|---|---|---|
| x86-64, no CPU model named (`qemu64`): `q35` with 1 to 64 cores, `pc`, 128 MiB to 16 GiB, release | **Nothing: not seeded.** No `RDRAND` or `RDSEED`, and the firmware then has no generator to offer. Reads are refused; `random` runs on weak output | the CMOS clock, which firmware `GetTime` agrees with; **unconfirmed**, as edk2 is expected to give no zone (the script takes either line) |
| `x86-usb-q35-4-cpumax` | `RDSEED`, `RDRAND`, and the firmware (whose generator is `RDRAND`) | same |
| `x86-usb-q35-4-rng` (a virtio-rng device, which the firmware drives) | the firmware only | same |
| AArch64 `virt`, Cortex-A76 or A53 under emulation, GICv2 and GICv3, 1 to 72 cores, release | the device tree: QEMU writes a 32-byte `rng-seed` and an 8-byte `kaslr-seed`. No FEAT_RNG | PL031 |
| `arm-virt-4-cpumax` | the device tree, `RNDRRS` and `RNDR` | PL031 |
| `arm-hvf-*` (Apple cores under Apple's hypervisor) | the device tree only: the guest is shown no FEAT_RNG | PL031 |
| `arm-raspi4b` | **Nothing: not seeded.** The tree is `scripts/raspi4b.dts`, which has no seed, and a Cortex-A72 has no FEAT_RNG | **None.** The board has no clock; `TIME_READ` is refused until root sets it |

So both ends are exercised on both architectures: a machine with every
source, and one with none that must say so. Neither x86-64 fallback is
exercised: the firmware always answers and the CMOS clock always agrees. The
firmware's time alone was used at first, and on the 16 GiB machine, where the
firmware runs for a minute after it is asked, it came out more than two
seconds from the CMOS clock on a loaded host: the counter's calibration, which
is why the fresher reading is preferred. The shell kernels' root task checks that
the tree it is given has no seed property.

On real hardware (none was tried): Intel CPUs since Broadwell and AMD's since
Zen have `RDSEED`, so a PC of the last ten years is seeded, unless its CPU
is affected by SRBDS, its microcode is old and its firmware gives no seed. A Raspberry Pi 4
has a hardware generator the kernel does not drive; it is seeded only if its
firmware puts a seed in the tree it passes, which recent firmware is said to
do **(unverified)**, and otherwise waits for a driver.

## 14. Sources

1. Jason A. Donenfeld, "Random number generator enhancements for Linux 5.17
   and 5.18", <https://www.zx2c4.com/projects/linux-rng-5.17-5.18/> (read
   2026-12-15: BLAKE2s pool, the two derived keys, per-CPU ChaCha with fast
   key erasure, the early reseed schedule, VM fork handling).
2. D. J. Bernstein, "Fast-key-erasure random-number generators", 2017,
   <https://blog.cr.yp.to/20170723-random.html>.
3. RFC 7693, "The BLAKE2 Cryptographic Hash and Message Authentication Code".
4. RFC 8439, "ChaCha20 and Poly1305 for IETF Protocols".
5. Intel, "Digital Random Number Generator (DRNG) Software Implementation
   Guide", revision 2.2,
   <https://cdrdv2-public.intel.com/864722/drng-software-implementation-guide.pdf>.
6. AMD, "RDSEED Failure on AMD Zen 5 Processors", AMD-SB-7055,
   <https://www.amd.com/en/resources/product-security/bulletin/amd-sb-7055.html>.
7. Arm, "Arm Architecture Reference Manual for A-profile", DDI 0487, RNDR and
   RNDRRS; as quoted by the Linux patch that added them,
   <https://patchwork.kernel.org/patch/11343781/>.
8. UEFI Specification 2.10, sections 8.3 (time services) and 37.5 (random
   number generator protocol); the GUID as in edk2's `MdePkg/Include/Protocol/Rng.h`.

## 15. Changes after the review

`docs/review-entropy-and-queue.md` part 1; the owner's decisions 3, 4 and 5
of `docs/review-2026-12-15.md` section 12g.

| Finding | What was wrong | What is done | Where |
|---|---|---|---|
| E1 | A read that did not allow weak output could be answered as seeded from a key made before seeding | The generation is stored before `SEEDED` is set (`Release`), and a reader loads the quality word first (`Acquire`) | sections 5, 8 |
| E2 | `fill_weak` answered with the quality of its last call | The weakest over the whole buffer | section 6 |
| E3 | A firmware time in 2555 or later overflowed, and the kernel panicked at boot | Checked arithmetic; such a time is no clock | section 7 |
| E4 | Credit short of a seed was thrown away by any reseed, and a refused read could cause one | Credit is kept; nothing is extracted by time before seeding | section 5 |
| E5 | Key material stayed on the kernel stack after every read | Volatile wipes, a stack scrub, and a check of the linked image in CI | section 3 |
| E6 | A boot seed of zeroes was credited in full; the tree's seed was zeroed in place | A seed of one value is refused; the property is removed | section 4 |
| E7 | A `TIME_READ` could pair the new time with the old step count | A sequence count: a reading is one moment's | sections 7, 8 |
| E8 | The log called the CMOS clock confirmed by a firmware time that is the same clock | "confirmed" only when the firmware gave a zone | section 7 |
| Nits | Eleven, the review's section 1.8 | Ten done or answered here; the eighth (that `RDRAND` alone is credited a full seed though Intel's generator is 128 bits strong) is left as section 3 states it: it is a limit of the source, and changing the credit would leave such machines unseeded | sections 3, 4, 6, 7 |

Changes a program can see, none of which moves an argument or a result:
`ENTROPY_ADD` answers `INVALID` for anything but zero in what it does not
take; `TIME_SET` answers `INVALID` from 2^63 ns; a read that reseeds before
the generator is seeded no longer changes the weak keys; the boot log's
wall-clock line says what the time rests on.
