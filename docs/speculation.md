# Speculation and microarchitectural attacks: the policy

Status: **accepted** by the owner, 2026-12-18. Written 2026-12-15 because
the owner decided the policy is written now (docs/review-2026-12-15.md 12a,
decision 7). **Nothing here is built except the Meltdown refusal** (section
2) and the SRBDS check of the random number generator (section 4.4). The owner has decided that there is a table per attack class, that trust
groups are a domain attribute and that there is an SMT policy, and on
2026-12-18 accepted the text below. Unverified claims stay marked.

Hardware facts carry a source ([n], section 11). What I could not check
against vendor or Linux documentation is marked **(unverified)** and collected
in section 9. No cost below was measured on Nacre.

## 1. The rules

1. **Four answers, one per attack class and CPU:**
   - *by construction*: the design leaves nothing to attack, and no code runs
     for it;
   - *by code*: the kernel does something, at boot or on a path, and the cost
     is stated;
   - *refuse*: the kernel detects the CPU at boot and will not do the unsafe
     thing on it;
   - *out of scope*: not defended, and the threat model says so
     (ARCHITECTURE.md section 3).
2. **Two kinds of refusal.** *Refuse to boot* is for a CPU on which the kernel
   cannot protect itself from any program: Meltdown, as built. *Refuse a
   second trust group* is for everything else: the machine runs, with every
   domain in one group, and creating a domain in another group fails. A
   machine whose owner trusts everything on it loses nothing.
3. **The kernel is detected, not configured.** Every decision is taken from
   what each core reports (CPUID, MSRs, ID registers, firmware calls), on every
   core, because cores of one machine differ (performance and efficiency
   cores). The kernel carries model lists only where the hardware has no bit,
   and takes those lists from Linux, citing the file and revision, as the
   Meltdown check does.
4. **Prefer hardware that needs no code on the hot path.** A control set once
   at boot is preferred to work on every kernel entry; work on every entry is
   preferred to a second copy of a mechanism (no retpolines, no return
   thunks, no kernel page-table isolation).
5. **Microcode is the firmware's job.** The kernel does not load microcode. It
   reads the bits that say a fix is present and refuses when they are absent.

## 2. What the code does today

Searched `kernel/` and `core/`, 2026-12-15:

| Exists | Where |
|---|---|
| Meltdown refusal, on every core, panics | `kernel/src/arch/x86_64/mod.rs` `meltdown()`, `kernel/src/arch/aarch64/mod.rs` `meltdown()` |
| No kernel map of RAM | docs/no-direct-map.md |
| SMEP and SMAP (x86-64), PAN (AArch64), where the CPU has them; not required | `arch/*/paging.rs` |
| Floating-point and vector state saved and restored at every switch, never lazily | `arch/x86_64/fpu.rs`; README |
| AArch64: `TPIDR_EL0`, which a program writes without the kernel, is cleared at every entry to a program (not saved; a program is not promised it). A program's access to `SCXTNUM_EL0` traps | `arch/aarch64/user.s`, `arch/aarch64/paging.rs`; `user/src/userreg.rs` |
| x86-64: DS, ES, FS and GS, which a program loads without the kernel, are zero at every entry to a program (read each time, loaded only where one is not zero; not saved) | `arch/x86_64/user.s`; `user/src/userreg.rs` |
| AMD and Hygon without XSaveErPtr (CPUID 8000_0008h EBX bit 2): the x87 instruction and data pointers and opcode, which the CPU restores only with an exception pending, are overwritten before every restore (`FNCLEX`, `EMMS`, `FILD` of a kernel word, as Linux does). A program on such a CPU can then read the kernel's own two addresses there. No machine in CI shows the leak | `arch/x86_64/fpu.rs`; `user/src/userreg.rs` |
| Set on every core, whatever the firmware left. AArch64: at EL0 no counter or timer, performance monitor, debug channel, SVE, SME, `TPIDR2_EL0` or `PSTATE.DAIF`. x86-64: `CR4.FSGSBASE`, `CR4.PKE` and `CR4.PCE` clear. Where the kernel drops from EL2, `MDCR_EL2` traps nothing of EL1 and EL0 | `arch/aarch64/exception.rs`, `arch/aarch64/paging.rs`, `arch/aarch64/macros.s`, `arch/x86_64/fpu.rs`; `user/src/bin/intruder.rs` |
| PCIDs and ASIDs: a switch of address space flushes nothing | `arch/*/paging.rs` |

Does not exist: any write to `IA32_SPEC_CTRL` or `IA32_PRED_CMD`, VERW, a
return-stack fill, a branch-history clear, SSBD or SSBS handling, any firmware
workaround call, index masking on capability lookups, trust groups, any notion
of sibling threads (x86-64 starts every processor the ACPI MADT lists).
An entropy source exists since ABI 3.1 (docs/entropy-and-time.md) and nothing
uses it yet (section 4.4). Nothing restricts the clock registers: `CR4.TSD` is not set,
so x86-64 programs can read the time-stamp counter; AArch64 programs can read
no counter (`CNTKCTL_EL1`). The same-core IPC fast path switches domains with no
barrier.

## 3. Trust groups

A **trust group** is a set of domains that have agreed, through whoever
created them, not to be protected from each other against the attacks in this
note. Everything else about isolation (capabilities, address spaces, budgets)
is unchanged inside a group.

- Each domain has one group, a number, fixed when the domain is created and
  never changed. A creator may put a new domain in **its own group** or in **a
  new group**; nothing else. So a group only ever grows by its members'
  choice, and no domain can join a group it was not born into.
- Group numbers come from a 64-bit counter and are never reused.
- The root task is in group 0. Which of the two a new domain gets when its
  creator says nothing is question 2 (section 10).
- A thread has its domain's group. The idle loop and the kernel belong to no
  group and are trusted by all.
- Each core records the group that last ran a program on it. A **group
  switch** is the kernel returning to a program whose group differs from that
  record. Barriers (section 4, "at a group switch") run there and nowhere
  else. Inside a group, a switch between domains costs what it costs today.
- A server used by several groups is in a group of its own, so every
  same-core call to it from a client is two group switches. Section 6 says
  what follows from that.
- A donated reservation (docs/realtime.md) does not change a thread's group.
- Reported: `DOMAIN_INFO` gives the group; the boot log gives one line per
  class, as `meltdown:` does today, and whether a second group is allowed.

Protections of the kernel from programs that cost nothing per entry are always
on. Those that cost on every entry (marked † below) are turned on when the
second group is created and stay on.

## 4. The tables

"Entry" is every kernel entry from a program; "exit" every return to one.

### 4.1 x86-64

| Class | Answer | Mechanism | Cost | Sources |
|---|---|---|---|---|
| **Spectre v1** (bounds-check bypass), program to kernel | By code, limited by construction | Every value a program supplies that indexes a kernel table (capability slot, call number, core, priority) is clamped by a mask before use, in one helper; `lfence` where a mask does not fit. No kernel map of RAM limits what a missed gadget can read to the kernel's own memory, which includes other domains' saved registers. Entry uses an unconditional `swapgs`; a conditional one would need `lfence` | A few instructions a lookup | [1] |
| **Spectre v2** (branch target injection), program to kernel | By code, set once; else refuse a second group | Enhanced IBRS: set `IA32_SPEC_CTRL.IBRS` (MSR 0x48 bit 0) once on CPUs with `IBRS_ALL`; AMD Automatic IBRS (`EFER` bit 21, CPUID 8000_0021 EAX[8]). SMEP required with it. AMD parts with neither are the Zen 1 to 4 of the SRSO row, whose IBPB at entry covers this too. No retpolines and no legacy IBRS (a write on every entry) | None per entry | [1][2][3] |
| **Spectre v2**, between groups on one core | By code, at a group switch; else refuse | IBPB: write `IA32_PRED_CMD` (MSR 0x49) bit 0. On Intel it covers return predictions. On AMD before Zen 4 it does not (`IBPB_RET` absent), so the return stack is also filled, 32 entries. Intel CPUs affected by indirect target selection need the 2025 microcode for IBPB to hold | The largest single cost here; no vendor figure. Linux developers report process-switch time about doubling on one Intel part **(unverified as a number)** | [2][4][5][6] |
| **Spectre v2**, between sibling threads | By construction of the SMT policy (section 5) | No STIBP. Intel's enhanced IBRS also covers siblings; AMD's Automatic IBRS does not protect user mode, which the SMT policy makes moot | None | [1][2][7] |
| **Spectre v4** (speculative store bypass) | By construction between domains; by code on request within one | It works inside one address space, and the kernel runs no program-supplied code (no eBPF). A domain that runs untrusted code inside itself (a Wasm runtime, a JIT) may ask for SSBD as a domain attribute: `IA32_SPEC_CTRL` bit 2, switched with the thread. AMD parts where SSBD is not in that MSR: the attribute is refused | One MSR write at a switch into or out of such a domain; slower loads inside it | [2][7] |
| **Branch history injection** | By code, set once; else by code at entry † | `BHI_NO`: nothing. Else `BHI_DIS_S` (`IA32_SPEC_CTRL` bit 10, CPUID.7.2.EDX[4]). Else Intel's clearing sequence at entry: 5 by 5 loops before Alder Lake, 12 by 7 from Alder Lake on. After an IBPB at a group switch the sequence is run too, since history can survive the barrier | Set once: none per entry. Sequence: tens of taken branches an entry **(unverified in ns)** | [1][8] |
| **Meltdown** (rogue data cache load) | **Refuse to boot (built)** | `RDCL_NO`, or AMD or Hygon, or an Intel CPU that does not speculate; else panic. No page-table isolation | None | [2], code |
| **L1TF** | By construction | The kernel is no hypervisor. On bare metal the attack needs a not-present entry that points at cached memory; every CPU the Meltdown refusal accepts is outside Linux's affected list (AMD; `RDCL_NO`; family below 6; the in-order Atoms **(unverified that the kernel's five models are the named families)**). Rule kept anyway: a not-present entry is all zeroes | None | [9] |
| **MDS, TAA, MMIO stale data, RFDS** (Intel), **TSA** (AMD) | By code at exit †; refuse a second group without the microcode | One mechanism: VERW before every return to a program, on cores that report the class and the fix (`MD_CLEAR`; `FB_CLEAR`; `RFDS_CLEAR`, bit 28; AMD's bit **(unverified)**). Not affected when the core says so (`MDS_NO` bit 5, `TAA_NO` bit 8, `RFDS_NO` bit 27, the three MMIO bits 13 to 15). TAA where `TSX_CTRL` exists: turn TSX off instead. MDS, TAA and MMIO cross sibling threads and VERW does not stop that: SMT off (section 5). RFDS is on efficiency cores, which have no SMT. Narrowing VERW from every exit to group switches is an optimisation to take only with review | VERW an exit; no figure in the Linux or Intel pages read **(unverified)** | [10][11][12][13][14][15] |
| **SRBDS** (RDRAND and RDSEED values read from another core) | By code (built, section 4.4) | On affected CPUs require `SRBDS_CTRL` (CPUID.7.0.EDX[9]) and see that the microcode's serialisation is on; without it, `RDRAND` and `RDSEED` are mixed in and credited nothing | Slower RDRAND | [16] |
| **Retbleed** | Intel: by construction of the v2 answer. AMD: by code at entry †, or refuse | Intel's form is on Skylake-generation parts without enhanced IBRS, which the v2 row already refuses for a second group. AMD's is on families 0x15 to 0x17 (Zen 1 and 2): see the next row | As the next row | [4][5][17] |
| **SRSO / Inception** (AMD families 0x17 and 0x19, Zen 1 to 4) | By code at entry †; refuse a second group without the microcode. Question 3 | IBPB at every entry, with the microcode that makes IBPB cover it; before Zen 4 also the return-stack fill. Linux's cheaper default, "safe RET", rewrites every kernel return through a thunk and needs a compiler option the Rust toolchain has only as unstable **(unverified)**; not taken (rule 4) | An IBPB on every system call and interrupt. This ends the 150 ns null call on these CPUs | [5][6][4] |
| **GDS / Downfall** | By code, set once; else by code | Not affected with `GDS_NO`. With `GDS_CTRL`: the microcode's mitigation is on by default; leave `GDS_MITG_DIS` clear and set `GDS_MITG_LOCK`. With neither: leave AVX off in `XCR0`, which is what Linux does when told to force the mitigation | Slower gather instructions; without microcode, no AVX for programs | [18] |
| **Zenbleed** (Zen 2) | Refuse a second group unless fixed | A vector register's upper half can leak across processes. AMD fixed it in microcode; the kernel-side switch Linux uses, and how to detect the fix, are **(unverified)** | Not known | [19] |
| **Lazy FP state** | By construction (built) | State is saved and restored eagerly | Paid already | [20], code |
| **SMT**, anything shared by sibling threads | Section 5 | | | |
| **Cache and timer channels** | Same core at a group switch: not flushed. Cross-core: out of scope | No L1D flush at a group switch (Linux offers one per task, only on cores without SMT; no evidence yet that Nacre needs it). Clock registers stay readable: a program with two threads can build a timer anyway. A domain that must not leak by timing uses constant-time code | None | [21] |
| **Rowhammer** | Out of scope | The kernel cannot detect vulnerable DRAM. DDR4's in-DRAM target row refresh has been defeated by published access patterns; DDR5 added per-row activation counting in 2024, whose strength is disputed in research **(both from papers' abstracts, not vendor documents)**. ECC is recommended, not required | None | [22] |
| **Firmware and SMM** | Out of scope (trusted) | SMM and UEFI can read and write all memory. The kernel makes no firmware call after boot on x86-64, so it never runs firmware code with a program's predictor state | None | code |
| Guest-to-host classes (VMSCAPE, the guest halves of L1TF and ITS) | By construction | No virtual machines | None | [6][9] |

### 4.2 AArch64

| Class | Answer | Mechanism | Cost | Sources |
|---|---|---|---|---|
| **Spectre v1** | By code, limited by construction | As x86-64; `csdb` after the clamp where needed **(barrier's use from memory, unverified)** | A few instructions a lookup | |
| **Spectre v2**, program to kernel and between groups | By construction of the CPU; else by code through firmware; else refuse a second group | Unaffected when `ID_AA64PFR0_EL1.CSV2` (bits 59:56) is not 0, or the core is on Linux's list (Cortex-A35, A53, A55, Brahma B53, TSV110, Kryo Silver). With CSV2, targets trained in one context are not used in another **(the exact definition of "context" in the Arm manual was not read)**; each domain already has its own ASID. Otherwise `SMCCC_ARCH_WORKAROUND_1` at entry and at a group switch. No such firmware call (a Pi 4 started through a spin table has no SMCCC firmware **(unverified)**): refuse | Firmware call: 386 to 1 276 ns measured by the firmware's authors on a Cortex-A57 | [23][24] |
| **Spectre v4** | By code, free where the CPU has it | The kernel runs with speculative store bypass off: `SCTLR_EL1.DSSBS` clear, so `PSTATE.SSBS` is 0 at every entry. A domain may ask for the same (the attribute of 4.1): `PSTATE.SSBS` is part of the saved state, so switching it costs nothing. Cores without SSBS and not on Linux's safe list: `SMCCC_ARCH_WORKAROUND_2`, or the attribute is refused | None at a switch; slower loads where on | [23] |
| **Spectre-BHB** (branch history injection) | By construction of the CPU; else by code at entry † | Nothing with CSV2 at 3, or with ECBHB. Else the `CLRBHB` instruction where present. Else a loop of k taken branches at entry, k from Linux's list by core: 8 (Cortex-A57, A72), 24 (A76, A77, Neoverse N1), 32 (A78, X1, X2, A710, Neoverse N2, V1), 38 (A715, A720), 132 (X3, Neoverse V2). Else `SMCCC_ARCH_WORKAROUND_3`. A core that is none of these and not on the safe list: refuse a second group | k branches an entry **(unverified in ns)** | [23][25] |
| **Meltdown** (variant 3) | **Refuse to boot (built)** | `CSV3` (bits 63:60) set, or a core on Linux's `kpti_safe_list` plus three; else panic. Cortex-A75 is refused | None | [26], code |
| **L1TF, MDS, TAA, RFDS, GDS, SRBDS, Retbleed, SRSO, Zenbleed** | By construction | x86 only, by the documents read. No Arm equivalent is known to me **(unverified: absence)** | None | |
| **SMT** | Section 5 | The boards in use have no SMT; some Arm cores do **(unverified which)** | | |
| **Cache and timer channels; Rowhammer; firmware (EL3, EL2)** | As x86-64 | The kernel does call firmware after boot (PSCI through `smc` or `hvc`); firmware's protection of itself is firmware's job. Where the CPU has it, `PSTATE.DIT` is kept per thread so a program's constant-time code stays so **(DIT's meaning read from the register description only)** | None | [26] |

### 4.3 What is not a speculation mitigation

Pointer authentication and BTI (Arm), CET shadow stacks and indirect branch
tracking (x86-64), and MTE (Arm) defend against corrupted pointers and
control flow, not against speculation [27][28][29]. None is used by the
kernel today and none is counted on in the tables. Pointer authentication and
BTI in the kernel wait for a stable Rust option (ARCHITECTURE.md section 4).
MTE remains a debugging aid.

### 4.4 What needs entropy, and what has it

The kernel has a random number generator and an entropy capability since ABI
2.2 (docs/entropy-and-time.md). That note is the design; this is what of this
note it touches.

| Use | State |
|---|---|
| Address-space randomisation of programs | Built for image, stack, heap and the base of the mapping windows (`docs/design-aslr.md`, "As built"); the distances between one program's windows are fixed, and the root task is not randomised. It hinders an attacker who must guess addresses; it is no speculation barrier |
| Randomisation of the kernel's own addresses | Not built. Less to gain with no kernel map of RAM |
| Pointer-authentication keys (Arm) | Not built: the kernel does not enable pointer authentication (section 4.3). The five keys of each domain would come from the generator, and must not be made while it is unseeded |
| Stack canaries, hash seeds | Not built; programs can draw their own |
| **SRBDS** (section 4.1) | **Built** (2026-12-29; `kernel/src/arch/x86_64/random.rs`, the list in `core/src/entropy.rs`). On an Intel CPU that Linux 6.12 marks `SRBDS` or `MMIO_SBDS`, without `SRBDS_CTRL`, what `RDSEED` and `RDRAND` give is mixed in and credited nothing: the machine is seeded only if the firmware gave a seed, else it says `NOT SEEDED`, and the **network service does not start** (it needs a seeded generator), so there is no `ping`, `lookup` or `fetch` of any kind. With `SRBDS_CTRL`, each core clears `RNGDS_MITG_DIS` before it uses them. Stricter than Linux in one point: a CPU whose transactional memory is off is not spared. Looser in another: under a hypervisor that shows the bit, the bit is believed, the register left alone and full credit given, where Linux says "unknown". The flags are core 0's: the other cores are taken to have the same microcode. **Most of the CPUs of 2020's list never get this far**: those without `RDCL_NO` are refused at boot (Meltdown), which leaves late steppings of models 0x8e and 0x9e and the CPUs of 2022's list (Ice Lake laptops, Comet Lake, Lakefield, Elkhart and Jasper Lake). The firmware's own seed may come from `RDRAND` too; it is drawn before any program runs, and is trusted as before. No machine here shows the refusal: QEMU's emulation cannot be an Intel CPU with `RDCL_NO` |
| The CPU's own random instructions, run by a program | Not restricted, and cannot be |

## 5. SMT

Sibling threads of one core share predictors and buffers that no barrier at a
group switch can clean, because the sibling runs at the same time [1][10].
Linux's own statement is that turning SMT off is the only complete answer and
that its core scheduling "can mitigate some (not all)" cross-thread attacks:
it does not protect a sibling in the kernel from one in a program [30].

Policy:

1. **SMT is off unless asked for.** At boot the kernel starts one thread of
   each core and leaves the siblings parked. On x86-64 it finds siblings from
   CPUID topology; on AArch64 from the device tree and `MPIDR_EL1`
   **(the bit, unverified)**.
2. **`smt=group`, a boot setting, later:** siblings are started, and a core is
   shared only within one trust group: when one sibling is to run group G, the
   other runs G, the kernel on G's behalf, or idles. This needs the two
   siblings to switch group together (an interrupt to the sibling and a
   wait), so it is built only after reservations, whose admission test must
   then count a core once, not twice.
3. **Forced off, whatever the setting,** on a core that reports MDS, TAA or
   MMIO stale data: those leak kernel data to a sibling, and sharing by group
   does not help [10][11][30].
4. With one trust group in the whole machine, SMT may be on with no rule:
   `smt=on`.

## 6. The IPC targets, with the barrier included

ARCHITECTURE.md section 15 and docs/ipc.md 2.1 set 150 ns for a null call and
500 ns for a same-core call and reply. Those now read as follows. E is what
entry and exit add on this CPU (the † rows); B is one group switch.

| Path | Within one group | Between two groups |
|---|---|---|
| Null system call, round trip | ≤ 150 ns + E | the same |
| Same-core `CALL` + `REPLY_RECEIVE`, 4 words | ≤ 500 ns + 2E | ≤ 500 ns + 2E + 2B |
| Cross-core ring, both sides polling | unchanged | unchanged: predictors and the buffers above are per core [2] |

| CPU, as detected | E | B |
|---|---|---|
| Set-once controls only (Intel with enhanced IBRS and `BHI_DIS_S` or `BHI_NO`, no VERW class; AMD with Automatic IBRS and no SRSO; Arm with CSV2 and ECBHB or CSV2 at 3) | 0 | x86-64: an IBPB. Arm: 0 |
| The same, needing a history-clearing loop (Arm Cortex-A72, A76 and the like; Intel without `BHI_DIS_S`) | the loop | x86-64: an IBPB and the loop. Arm: 0 |
| Intel with a VERW class (efficiency cores with RFDS, among others) | a VERW | an IBPB |
| AMD Zen 1 to 4 (SRSO) | an IBPB | nothing more: the entry already paid |

Budgets for E and B, as targets to be replaced by measurements on the first
machine of each row: loop or VERW ≤ 50 ns; IBPB ≤ 2 µs. **Both are guesses**:
no vendor publishes them.

What follows for the design:

- The 500 ns target holds on the first row within a group, and nowhere across
  groups on x86-64. A same-core call between groups is a microsecond-class
  operation there.
- So a server used by several groups should not be called on its clients'
  core. It runs on its own core and is reached through rings (no switch a
  message, and no barrier at all), or it has a passive thread per group.
  docs/ipc.md 4.11 already lists "no trust-group boundary" as a fast-path
  condition; with this note the condition has a meaning.
- Donation moves a passive server onto its caller's core (docs/ipc.md 4.6).
  For a server shared between groups that is a group switch each way. The
  reservation design has to charge B to the caller.
- On Arm cores with CSV2 the between-groups column costs the same as the
  within-group one. If that holds on real hardware, Arm is the better machine
  for many small groups.

## 7. What the kernel must detect at boot, and refuse

On every core, before the first program runs. One line per class in the boot
log; a refusal names the bit that is missing.

**x86-64.** Vendor, family, model. CPUID.7.0.EDX: bit 9 `SRBDS_CTRL`, 10
`MD_CLEAR`, 26 IBRS and IBPB, 27 STIBP, 29 `IA32_ARCH_CAPABILITIES` present,
31 SSBD [2][16]. CPUID.7.2.EDX bit 4 `BHI_CTRL` [8]. `IA32_ARCH_CAPABILITIES`
(MSR 0x10A): bit 0 `RDCL_NO`, 1 `IBRS_ALL`, 2 `RSBA`, 4 `SSB_NO`, 5 `MDS_NO`,
7 `TSX_CTRL`, 8 `TAA_NO`, 13 to 15 the MMIO bits, 17 `FB_CLEAR`, 20 `BHI_NO`,
27 `RFDS_NO`, 28 `RFDS_CLEAR`, and `GDS_CTRL` and `GDS_NO` **(bit numbers
unverified)** [2][8][12][14][18]. AMD: CPUID 8000_0008 EBX bit 12 IBPB, 15
STIBP; `IBPB_RET`; 8000_0021 EAX bit 8 Automatic IBRS; the SRSO and TSA bits
**(numbers unverified)** [3][4][5]. SMEP, SMAP. Sibling topology.

**AArch64.** `MIDR_EL1`. `ID_AA64PFR0_EL1`: CSV3, CSV2 [26]. SSBS, ECBHB and
`CLRBHB` in the ID registers Linux reads them from **(which registers,
unverified)** [23]. The SMCCC version and `ARCH_FEATURES` for workarounds 1, 2
and 3 [23][24]. PAN. Whether the core has a sibling.

| Found | Result |
|---|---|
| Meltdown not excluded | Refuse to boot (as built) |
| No SMEP (x86-64) or no PAN (AArch64) | Refuse a second group. Today both are optional |
| x86-64: no IBPB; or neither enhanced IBRS nor Automatic IBRS, unless IBPB at entry is in use (question 3) | Refuse a second group |
| A VERW class reported without its fix bit; SRSO without the microcode; GDS with neither bit and AVX wanted; Zenbleed unfixed | Refuse a second group (GDS: or run without AVX) |
| Arm: not CSV2, not on the safe list, and no workaround 1; or Spectre-BHB with no loop count, instruction or workaround 3 for the core | Refuse a second group |
| A core unlike the others in any answer | Take the worst answer for the machine |
| A vendor or core the lists do not know and the bits do not settle | Refuse a second group |
| Under a hypervisor | Bits are what the host shows; the host is trusted (ARCHITECTURE.md section 3). Report it |

A boot setting `groups=unsafe` lets the owner create groups anyway, reported
at boot and in `DOMAIN_INFO`, for development on a machine that would refuse.

## 8. How the Meltdown refusal fits, and the order of work

The refusal that exists is the first row of each table and the model for the
rest: detected on every core, from the CPU's own report or a list taken from
Linux with its revision, answered by refusing instead of carrying a second
mechanism. Three things about it change under this policy:

- It stays *refuse to boot*, the only class that does: with shared page
  tables and no isolation, any program reads kernel memory, whatever the
  groups.
- It no longer stands for "this CPU is safe". The x86-64 check accepts AMD and
  `RDCL_NO` parts that are open to SRSO, Retbleed, Zenbleed, MDS on some
  `RDCL_NO` parts **(per model, unverified)**, GDS and RFDS. That was the
  review's finding 6. The boot line should say `meltdown:` and nothing wider.
- It turns out to cover L1TF too (4.1), which the review had marked
  unverified: Linux exempts `RDCL_NO` and AMD parts from L1TF [9].

Order (nothing here is scheduled; ARCHITECTURE.md section 16 item 6):

1. Detection and the boot report: all of section 7, no behaviour change.
2. Trust group as a domain attribute, the per-core record, `DOMAIN_INFO`;
   refusal of a second group where section 7 says so.
3. Set-once controls: enhanced or Automatic IBRS, `BHI_DIS_S`, the GDS lock,
   TSX off, SMEP and PAN required for a second group. SMT off by default.
4. The index clamp for Spectre v1, with the fuzzer checking no table access
   bypasses the helper.
5. The barrier at a group switch (IBPB, return-stack fill, history clear),
   and the fast-path condition. Measure E and B; replace the guesses in
   section 6.
6. The † work at entry and exit: VERW, the history loop, IBPB at entry.
7. The SSBD attribute. `smt=group`.

## 9. Not verified

Marked above; gathered here so the list is checked before code is written.

- AMD's and Arm's own pages did not load (AMD bulletins timed out; Arm's
  security pages returned no text). AMD facts are from Linux's documentation
  and source and from search summaries of AMD's bulletins; Arm facts are from
  Linux's `proton-pack.c`, the Trusted Firmware-A advisories and a mirror of
  the register description.
- Every cost in nanoseconds or cycles: IBPB, VERW, the history-clearing
  loops, the slowdown of gather instructions under the GDS fix.
- Bit numbers: `GDS_CTRL`, `GDS_NO`, `IBPB_RET`, the SRSO bits, the TSA bits
  and AMD's VERW bit; which ID registers hold SSBS, ECBHB and `CLRBHB`; the
  SMT bit of `MPIDR_EL1`.
- Which CPU models are affected by GDS, TSA, MDS-with-`RDCL_NO` and Zenbleed's
  fix. The kernel should not need them (rule 3), except Zenbleed.
- That the kernel's five in-order Atom models are the families Linux exempts
  from L1TF, and that an all-zero not-present entry is enough there.
- The Arm definition of CSV2's "context", and so whether distinct ASIDs are
  all that a group switch needs on Arm. This carries the "B = 0 on Arm" claim
  of section 6 and must be read in the Arm manual before it is relied on.
- Whether a Pi 4 or Pi 5 as booted offers the SMCCC workaround calls, and what
  their cores report for CSV2.
- The state of the Rust options for retpolines, return thunks, branch
  protection and CET.
- Rowhammer statements: from research papers' abstracts.
- That no data-sampling class exists on Arm: absence of evidence in what was
  read, no more.
- The argument in 4.1 that VERW could be narrowed to group switches.

## 10. Questions for the owner

Numbered across the documents; question 1 is in ARCHITECTURE.md section 17.

2. **Which group does a new domain get when its creator says nothing?**
   (a) A new group: every domain is protected from every other unless its
   creator says they trust each other. Safe by default; on x86-64 every switch
   between two ordinary programs on one core then pays the barrier.
   (b) Its creator's group: one group for the machine until someone asks for
   isolation. Fast by default; a creator that forgets leaves a sandbox
   unprotected.
   (c) No default: `DOMAIN_CREATE` must say.
   **Recommend (c)**, with the `user` library's spawn defaulting to a new
   group and its "run a helper of mine" call to the creator's. The kernel
   then never guesses, the unsafe choice is always written down in the
   caller, and the library, which is the stable interface, can change its
   default without a kernel change.

3. **AMD Zen 1 to 4, where the only fix without compiler support is an IBPB
   on every kernel entry.** These are common PCs.
   (a) Pay it: a second group is allowed, and every system call on that
   machine costs an IBPB from then on.
   (b) Refuse a second group on them until the Rust toolchain can build
   return thunks, then do what Linux does.
   (c) Take the unstable compiler option now and carry return thunks.
   **Recommend (a)**: it is one mechanism the kernel needs anyway, it is
   correct today, and its cost falls only on machines that both are affected
   and run more than one group. Revisit as (c) when the option is stable.
   (b) leaves the most common home hardware unable to isolate anything.

## 11. Sources

Read 2026-12-15 through a fetch tool that returns a summary of the page, not
the page; quoted bit numbers and lists are as the summaries gave them. "Linux"
is the documentation at docs.kernel.org or the master branch.

1. Linux, Spectre side channels:
   <https://docs.kernel.org/admin-guide/hw-vuln/spectre.html>
2. Intel, Speculative Execution Side Channel Mitigations:
   <https://www.intel.com/content/www/us/en/developer/articles/technical/software-security-guidance/technical-documentation/speculative-execution-side-channel-mitigations.html>
3. AMD Automatic IBRS, as described in the Linux patch that added it (search
   summary): <https://lore.kernel.org/lkml/20221205233235.622491-7-kim.phillips@amd.com/>
4. Linux, RSB-related mitigations:
   <https://docs.kernel.org/admin-guide/hw-vuln/rsb.html>
5. Linux, Speculative Return Stack Overflow:
   <https://docs.kernel.org/admin-guide/hw-vuln/srso.html>
6. Linux, Indirect Target Selection and VMSCAPE:
   <https://docs.kernel.org/admin-guide/hw-vuln/indirect-target-selection.html>,
   <https://docs.kernel.org/admin-guide/hw-vuln/vmscape.html>
7. Linux `arch/x86/kernel/cpu/bugs.c` (first 100 000 characters), and the
   speculation control interface:
   <https://docs.kernel.org/userspace-api/spec_ctrl.html>
8. Intel, Branch History Injection:
   <https://www.intel.com/content/www/us/en/developer/articles/technical/software-security-guidance/technical-documentation/branch-history-injection.html>
9. Linux, L1TF: <https://docs.kernel.org/admin-guide/hw-vuln/l1tf.html>
10. Linux, MDS: <https://docs.kernel.org/admin-guide/hw-vuln/mds.html>
11. Linux, TAA:
    <https://docs.kernel.org/admin-guide/hw-vuln/tsx_async_abort.html>
12. Linux, Processor MMIO stale data:
    <https://docs.kernel.org/admin-guide/hw-vuln/processor_mmio_stale_data.html>
13. Linux, MDS mitigation internals (VERW):
    <https://docs.kernel.org/arch/x86/mds.html>
14. Linux, Register File Data Sampling:
    <https://docs.kernel.org/admin-guide/hw-vuln/reg-file-data-sampling.html>
15. TSA: Linux's `tsa=` handling in [7]; AMD's guidance was not readable
    (<https://www.amd.com/content/dam/amd/en/documents/resources/bulletin/technical-guidance-for-mitigating-transient-scheduler-attacks.pdf>,
    search summary only).
16. Linux, SRBDS:
    <https://docs.kernel.org/admin-guide/hw-vuln/special-register-buffer-data-sampling.html>
17. Linux, kernel parameters, `retbleed=`:
    <https://docs.kernel.org/admin-guide/kernel-parameters.html>
18. Linux, Gather Data Sampling:
    <https://docs.kernel.org/admin-guide/hw-vuln/gather_data_sampling.html>
19. AMD-SB-7008, Cross-Process Information Leak (search summary; the page
    timed out):
    <https://www.amd.com/en/resources/product-security/bulletin/amd-sb-7008.html>
20. Intel-SA-00145, Lazy FP state restore (search summary):
    <https://intel.com/content/www/us/en/security-center/advisory/intel-sa-00145.html>
21. Linux, speculation control, `PR_SPEC_L1D_FLUSH`: as [7].
22. Rowhammer: <https://arxiv.org/abs/2406.19094>,
    <https://arxiv.org/abs/2501.18861> (search summaries of abstracts).
23. Linux `arch/arm64/kernel/proton-pack.c`:
    <https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/kernel/proton-pack.c>
24. Trusted Firmware-A advisory TFV-6:
    <https://tf-a.docs.trustedfirmware.org/en/latest/security_advisories/security-advisory-tfv-6.html>
25. Trusted Firmware-A advisory TFV-9 (Spectre-BHB):
    <https://tf-a.docs.trustedfirmware.org/en/latest/security_advisories/security-advisory-tfv-9.html>
26. `ID_AA64PFR0_EL1`, a mirror of Arm's register description:
    <https://df.lth.se/~getz/ARM/SysReg/AArch64-id_aa64pfr0_el1.html>
27. Linux, pointer authentication on arm64:
    <https://docs.kernel.org/arch/arm64/pointer-authentication.html>
28. Linux, CET shadow stack:
    <https://docs.kernel.org/arch/x86/shstk.html>
29. Linux, Memory Tagging Extension:
    <https://docs.kernel.org/arch/arm64/memory-tagging-extension.html>
30. Linux, core scheduling:
    <https://docs.kernel.org/admin-guide/hw-vuln/core-scheduling.html>
