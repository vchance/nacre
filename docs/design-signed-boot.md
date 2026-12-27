# Signed boot on x86-64

Status: **accepted** (2026-12-24). Stages S1 to S3 are built: the options rule,
the test and its CI jobs. S4 and S5 are not, and no real key exists. This is
item 1 of ARCHITECTURE.md section 12 for x86-64 and part of the gate in section
17, question 1 (a). AArch64 boards are not covered: what their boot ROMs verify
is a different mechanism.

Written against `c349a61` (`master`). Claims about the code cite `file:line` at
that commit, except in sections 2.4 and 6, which describe what was built after
it. Claims about firmware or tools that were not checked against a document, a
run or the source are marked **(unverified)**. Line counts are estimates.
"Probe" means the boots of section 9, made for the design.

## 1. Summary

- **One file is signed: `BOOTX64.EFI`.** The kernel, the root task, every
  program, the table of what each is given and the NVMe write gate are all
  inside it, so one Authenticode signature covers them. No loader is added, and
  no cryptography is written in Nacre: the firmware does the check.
- **One input is outside it and matters: `\EFI\BOOT\NACRE.CFG`.** It can name
  devices that may do DMA with no IOMMU. With Secure Boot on, the kernel does
  not open it. Options are compiled into the image instead, as the write gate
  is (2.4). This carries out the owner's decision of 2026-12-16 ("signed
  together", `docs/review-2026-12-15.md` 12m.3).
- **Signing tool: `osslsigncode`**, on the Mac and on the runners. The image
  needs no change to be signed.
- **Tests: a script of its own**, with keys made at run time, enrolled by
  writing QEMU's variable store before the boot. The firmware prints
  `Access Denied` for an image it refuses, and the test requires that line.
- **QEMU's secure firmware is already on this Mac** and enforces, with SMM on.
  The firmware the matrix uses today does not enforce, whatever is enrolled.
- **It does not protect** against a person who can enter the firmware setup, an
  old image the owner once signed, changed data on disk, or bad firmware
  (section 8).
- **On a PC that also runs Windows** the statement is weaker: the machine then
  also starts what Microsoft's certificates in `db` allow (section 7).

## 2. What is signed

### 2.1 The bytes the firmware checks

An Authenticode signature holds a hash of the PE file. As edk2 computes it
(`HashPeImage`, [1]):

| Part of the file | Hashed |
|---|---|
| Headers, up to `SizeOfHeaders` | yes, less the two fields below |
| `CheckSum` (4 bytes) | no |
| The certificate table's directory entry (8 bytes) | no |
| Every section's raw data | yes |
| Bytes after the last section | yes, less the certificate table |
| The certificate table at the end of the file | no; it holds the signature |

Neither skipped field matters to Nacre. The kernel reads its own headers when
it maps itself and relocates itself (`kernel/src/arch/x86_64/paging.rs:252`,
`:324`), and it reads the section table, the image size and the relocation
directory, all hashed. Probe: an image whose `CheckSum` was changed after
signing still boots, as this says it should.

The image is accepted if a certificate that signed it, or its hash, is in `db`
and neither is in `dbx` [1].

### 2.2 What is inside the image

| Thing | Where it comes from | Covered |
|---|---|---|
| Kernel | the image | yes |
| Root task and every program | `include_bytes!` (`kernel/src/kmain.rs:45`) | yes |
| What each program is given | code in the root task (ARCHITECTURE.md section 12) | yes |
| NVMe write gate | `option_env!` at build (`nvme/src/gate.rs:177-181`) | yes |

Probe: the flipped byte was in the shell program's text, not the kernel's, and
the firmware refused the image.

### 2.3 What is read afterwards

| Input | Read at | Covered | What someone who can write it gets |
|---|---|---|---|
| `NACRE.CFG` | `options.rs:91`, used at `iommu.rs:551` | **no**; closed by 2.4 | `trusted-dma=`: on a machine with no DMAR table, or for a device that no remapping unit of the table covers (`iommu/src/rule.rs:423`), the device is handed out with nothing confining its DMA. `hot-plug-ports=`: an endpoint behind a hot-plug slot is handed out. In the two restart-test kernels, also when services are killed (`kmain.rs:394`). `shared-groups=off` only narrows, and compiled in it stands whatever a file says |
| `BENCH-RUN.MRK` | `benchreport.rs:389` | no | Bench stick only. Planted: the bench does not run. Removed: it runs again, inside its window |
| Saved reports in firmware variables | `varstore.rs:221` | no | Report and bench sticks only. A CRC, not a signature: a false report is written to the stick (below) |
| Names of report files already there | `usbfile.rs`, `write_file` | no | Report sticks only: which number a new file gets, or that none is written |
| `BootCurrent`, `BootNext`, `Boot####` | `varstore.rs:383` | no | Bench stick only: which entry it asks the firmware to start next. The firmware checks that image like any other |
| `EFI/BOOT/BOOTX64.EFI`, read back | `user/src/bin/esp.rs` | no | The `block` test kernel's `esp` compares it and writes it back; nothing in it is run |
| Load options (command line) | never read | n/a | nothing: no code looks at them |
| The disk: GPT, pool, files | programs, at run time | no | Data, treated as hostile by its parsers; not authenticated |
| ACPI tables, memory map, time, random bytes | the firmware | no | Firmware is trusted (ARCHITECTURE.md section 3) |

Only `NACRE.CFG` widens what a running program may do. The next worst is **a
false `NVMEREPORT-<rev>.TXT`**, by either road (the stick or the variables): the
owner builds a write stick's window from that file. It does not open the drive
by itself: the write build reads both partition tables on the drive and serves
it read-only unless the window is the one Nacre partition
(`docs/laptop-write-setup.md` section 4). Signing cannot close this, since the
report is made after signing.

(Paths without a directory are in `kernel/src/arch/x86_64/`, `kmain.rs` in
`kernel/src/`.)

Probe: a signed image, with Secure Boot on, read and parsed an unsigned
`NACRE.CFG` (it reported the file's one unknown word). The probe had no device
to hand out; that `trusted-dma=` then works is what the matrix's trusted stick
shows. That was the hole; 2.4 closes it.

### 2.4 The rule for the options

Built (S1). Decided by the owner, 2026-12-24: with Secure Boot on, or its state
unreadable, `NACRE.CFG` is ignored and the options come only from the image; with
it off, the file is read as before.

Before the file is looked for, the kernel reads four variables of the firmware's
(`EFI_GLOBAL_VARIABLE`): `SecureBoot`, `SetupMode`, `AuditMode`, `DeployedMode`.
UEFI gives each as one byte, 0 or 1, with the attributes boot-service and runtime
access and no other [6]. An answer that is anything else is *malformed*. The
decision is a pure function (`core/src/secureboot.rs`, `State::of`):

| `SecureBoot` | The other three | State | The file |
|---|---|---|---|
| 1 | any | on | not opened |
| 0 | any | off (they say why: setup mode, audit mode, or switched off) | read |
| not found | all not found | off: this firmware has none | read |
| not found | any one there, malformed or failing | **unreadable** | not opened |
| malformed: size, attributes, or another value | any | **unreadable** | not opened |
| any other status, or no runtime services table | any | **unreadable** | not opened |

**Why "not found" is off.** The specification does not say what a missing
`SecureBoot` means. The reference firmware does: its verifier reads the same
variable, and lets every image run in exactly two cases, `SecureBoot` not found,
or 0 with exactly those attributes [1]. The rule's "off" is those two cases, the
first made narrower. So wherever edk2's verifier is used, off means that nothing
was checked. Linux reads "not found" as disabled too [9]. That other makers'
verifiers behave the same is **unverified**.

**Why an attacker cannot use it.** To have the file read on a machine that
enforces, they must make `SecureBoot` vanish or be 0 before the kernel runs.

- The FAT volume cannot do that: the variable is the firmware's, made at each
  start and read-only [10].
- Before the kernel runs, only code that `db` allows has run. Code that could
  change the firmware's variables regardless is code the owner trusted, or a
  firmware flaw (section 8).
- If nothing was checked, the attacker needs no options file: they can replace
  the kernel.
- A variable of that name *stored* by an earlier program, on a firmware that has
  none of its own, is non-volatile, so its attributes are wrong: unreadable.
  The worst it does is to have the file ignored.

**Audit mode** counts as off: the firmware then logs a bad signature and starts
the image all the same. **`SecureBoot` 1 with `SetupMode` 1** (the platform key
was removed since the start) counts as on.

**The options in the image** are the text of `NACRE_BOOT_OPTIONS` at build time,
at most 1,024 bytes, read by the same parser. Where the file may be read and is
there, it stands in place of them, even if it is empty. One word is the
exception: `shared-groups=off` compiled in stays in force whatever the file
says (`docs/design-shared-groups.md` 6.5), since it only narrows.
`scripts/laptop-stick.py` drops that variable, so that nothing left in a shell
gets into a stick.

The kernel prints, on every x86-64 boot, `secure boot: <state>`, and then, where
it applies:

    options: NACRE.CFG ignored, not opened: Secure Boot is on
    options: NACRE.CFG ignored, not opened: Secure Boot cannot be read
    options: 24 bytes from the image
    options: 25 bytes from NACRE.CFG

It cannot say whether there was a file, since it does not look.

The rule is taken at run time, not from a "signed" build feature, because a
feature can be forgotten when signing and this cannot. A separately signed file
would need signature checking in the kernel, which section 1 avoids.

### 2.5 What an attacker who can write the FAT volume can still do

- Delete or damage the image: the machine does not start Nacre. Refusing is
  what the threat model asks for.
- Put back an older image the owner signed (section 4.3).
- Put there anything else `db` allows (section 7).
- Attack the firmware's FAT and PE parsers, which are trusted.

That attacker may be a Nacre program: `esp` writes that volume
(`user/src/bin/esp.rs`, `docs/fat.md`). With Secure Boot on, a program with
that capability can stop the next boot, or choose among the images `db` allows,
old ones included (section 7), but cannot start code of its own.

## 3. Signing

### 3.1 The tool

| Tool | This Mac | Ubuntu 24.04 / 26.04 | Notes |
|---|---|---|---|
| **`osslsigncode`** | Homebrew 2.16; installed 2026-12-24 | universe, 2.8 / 2.13 | signs, verifies, takes PKCS#11 tokens |
| `sbsign`, `sbverify` | not in Homebrew | main, `sbsigntool` 0.9.4 | |
| `pesign` | not in Homebrew | not looked up | |

**Choose `osslsigncode`**: it is the one that both places have, and it can use
a key on a hardware token. On the runner, `sbverify` checks its output, so that
two implementations agree; it accepts our image. The probe signed with a throwaway script around `openssl`; the
test (section 6) uses `osslsigncode`, and OVMF accepts what it makes.

### 3.2 The image

Read from a release `shell` kernel built at `c349a61`:

| Property | Value | Enough |
|---|---|---|
| Format, subsystem | PE32+, EFI application | yes |
| Section and file alignment | 4096 and 512 | yes |
| Data directories | 16, so there is a certificate entry | yes |
| Certificate table | none | the signer adds it |
| `CheckSum` | 0 | yes; not hashed, and OVMF does not ask |
| Bytes after the last section | none | yes |
| Size | 1,520,640, a multiple of 8 | yes |
| `NX_COMPAT` | set | stricter firmware may want it |

So `kernel/build.rs` and the link do not change.

## 4. Keys

### 4.1 The three stores

- **PK**, the platform key: who may change KEK.
- **KEK**: who may change `db` and `dbx`.
- **`db`**: which certificates and hashes may start. **`dbx`**: which may not.

Tests make a PK, a KEK, an "owner" certificate for `db` and an "other"
certificate that is nowhere: RSA-2048, SHA-256, by `openssl` in a new temporary
directory outside the repository, removed at the end.

### 4.2 A real owner's key

Not made by this work, by any script in the repository or by an agent. The
proposal, for the owner to carry out:

- PK and KEK private keys are made and kept offline. They are needed only to
  change the stores.
- The `db` key is on a hardware token, or in an encrypted file that is not on
  the build machine's disk.
- The signing script takes a PKCS#11 URI or a path outside the repository. It
  refuses a path inside the repository, and never makes a key.
- CI never has the key. It signs only with throwaway keys, so a signed release
  is made by the owner, on the owner's machine, from a named revision.

**What may be signed** is a list in the script, which builds the image itself,
as `scripts/laptop-stick.py` does: `shell` and the read-only report stick. (The
list had `shell-files` and `shell-net`, which are gone; `full`, which holds what
they had and more, is not on it without the owner's word.) Never: `bench` (it lets a program switch off the
accounting that makes unmapping safe, `kernel/Cargo.toml`), the restart and
fault tests. **A signed zeroing or write stick is a tool for whoever holds it**:
it starts on any machine with the key, though its gate still names one drive's
serial number and window. Not signed unless the owner decides so (question 4).

### 4.3 Old and revoked images

Secure Boot has no idea of "older". Every image signed with a key in `db`
starts, for ever. The two remedies:

- **One bad image:** its hash goes into `dbx`. Probe: the firmware then refuses
  an image whose signature is good.
- **All images before a date:** sign with a new certificate, and take the old
  one out of `db`. **Recommended as the normal way**: one step, and `dbx` space
  is small.

An expired certificate is no remedy. Probe: OVMF started an image signed with a
certificate that expired in 2021. Other firmware may differ **(unverified)**.

Left out: a version counter that refuses older images. An old image does not
have the check, so it cannot live in the image; it belongs with the two image
slots (ARCHITECTURE.md section 12 item 3) or a TPM (item 4).

## 5. Firmware for the tests

### 5.1 Which build

| Place | File | Secure Boot |
|---|---|---|
| This Mac, QEMU 11.2.0 | `edk2-x86_64-code.fd` (used today) | **not enforced** |
| This Mac, QEMU 11.2.0 | `edk2-x86_64-secure-code.fd` | enforced; needs SMM |
| Ubuntu 24.04, 26.04 | `/usr/share/OVMF/OVMF_CODE_4M.secboot.fd` | needs SMM [2] |

- Probe: today's firmware, given a store with all keys enrolled, started an
  unsigned image. So the matrix's `firmware()` (`scripts/test-matrix.py:459`)
  must not be used here. The new test finds its own firmware, and **fails** if
  there is none; it never skips.
- On 26.04 the files are in `ovmf-generic`, which the `ovmf` page lists among
  related packages. Installing `ovmf` brings it in (seen in the first run). `ubuntu-latest` is 26.04 today [3].
- Homebrew's firmware description names a variable store,
  `edk2-i386-vars.fd`, that is not installed. It is not needed:
  `empty_variables()` (`scripts/test-laptop-stick.py:61`) makes an empty one,
  and the probe used it.

### 5.2 SMM

Needed. These builds check for it [4]. QEMU's options:

    -machine q35,smm=on
    -global driver=cfi.pflash01,property=secure,value=on
    -global ICH9-LPC.disable_s3=1

SMM is also what stops the running system from rewriting the variable store
behind the firmware's back; without it Secure Boot in a VM is decoration [4].
It works under TCG, on this Mac too. Probe: with `smm=off` the firmware printed
nothing in 25 seconds. SMM under KVM on the runners was not tried, and is not
needed.

### 5.3 Enrolling without a menu

**Write the keys into the variable store file before the boot.** The store is a
flash image: a header, then one record for each variable. The test adds `PK`,
`KEK`, `db`, optionally `dbx`, and `SecureBootEnable` to `empty_variables()`, in
about 40 lines of Python with no cryptography. The probe did exactly this, and
the firmware came up enforcing at the first boot.

Not chosen:

- `virt-fw-vars` (`python3-virt-firmware`): does the same, but is not in
  Homebrew.
- Ubuntu's `snakeoil` store: its key is public and fixed, and the Mac has none.
- A program that enrols from inside the VM: one more thing to build and boot.

This format is edk2's own. It is used for tests only, never for a real machine.

## 6. Tests and the kernel's report

### 6.1 The cases

`scripts/test-secure-boot.py`, 18 boots of the shell kernel. "Keys" means that
the owner's certificate is in `db` and Secure Boot is on.

| Case | Firmware, store | Expected |
|---|---|---|
| `signed` | secure, keys | boots; `secure boot: on` |
| `other-forbidden`: signed, another image's hash in `dbx` | secure, keys | boots |
| `unsigned`, `altered` (one bit), `stranger` (another key), `forbidden` (hash in `dbx`) | secure, keys | refused |
| `no-keys-` `unsigned`, `altered`, `stranger`, `signed` | secure, empty | boots: the refused images' own bytes |
| `file`: signed, `NACRE.CFG` names the test device | secure, keys | boots; file ignored; device not handed out |
| `image`: signed, the option compiled in | secure, keys | boots; device `TRUSTED` |
| `no-keys-file` | secure, empty | boots; the file is read; device `TRUSTED` |
| `no-keys-file-over-image` | secure, empty | the file stands in place of the compiled-in option |
| `not-enforced`: unsigned | today's, keys | boots, **and the check for a refusal objects** |
| `no-support-file` | today's, empty | `off (this firmware has none)`; the file is read |
| `planted-off`, `planted-setup`: a stored `SecureBoot` 0, or `SetupMode` 1 | today's | unreadable; file ignored |

The private keys are made in a temporary directory with owner-only permission,
outside the repository, and are deleted when the images are signed, before the
first boot. A failure or SIGINT, SIGTERM or SIGHUP deletes them too, also one that
arrives during the deletion. SIGKILL in
those few seconds would leave them behind; they are throwaway keys that no
machine trusts.

That the file is *not opened* is shown as far as QEMU can see: its trace of the
stick's reads must hold none of the file's sector, which is kept far from the
kernel's, and must hold one in `no-keys-file`. An open without a read would not
show; the code returns before it asks for the file system.

### 6.2 That the firmware refused it

An image that does not boot proves nothing by itself. "Refused" needs all of:

1. **The firmware says so.** OVMF prints on the serial line, without a debug
   build [5]:

        BdsDxe: failed to load Boot0002 "UEFI QEMU ..." from ...: Access Denied -- rejected probably by Secure Boot

   The test requires `failed to load` and `Access Denied` on one line, for the
   stick's boot option. "Probably" is edk2's word: the message is made from the
   status alone. Points 3 and 4 remove the doubt.
2. **It never started:** no `BdsDxe: starting` and no `hello from nacre`.
3. **The same bytes do boot** when no keys are enrolled. The flipped byte is a
   letter the shell prints (`Nacre shell` for `nacre shell`), so the control
   shows the changed image itself running.
4. **The same store does start** the owner's image. The store of `forbidden` holds one
   record more, the image's hash in `dbx`; `other-forbidden` has another hash there and
   the image starts.

A firmware that does not enforce fails the test, because the refused images
start. `not-enforced` shows that on every run.

### 6.3 What the kernel reports

`secure boot: <state>` on every x86-64 boot, and what became of the options
(2.4).

**What it is worth.** It tells an honest owner that the switch is on, and it
drives the rule of 2.4. It is **not evidence** to anyone who doubts the image: a
changed kernel prints whatever it likes, and hostile firmware can answer
whatever it likes. It also does not say *whose* keys are enrolled. Evidence for
someone else needs measured boot. No program is given the state: that would be
a kernel ABI change, and nothing needs it.

### 6.4 Where it runs

A job on `ubuntu-latest` in `daily.yml`, and the same in `ci.yml`. On this Mac
the 18 boots take two minutes and the build ten seconds. On a runner the first run
took 4 minutes 15 seconds in all (Ubuntu 26.04). If it grows beyond that,
the copy in `ci.yml` goes: pull-request checks stay short. The jobs also check
each signature with `sbverify`. They use no secret and upload only serial logs.

## 7. The laptop, Windows and BitLocker

Text only. Nothing here is to be done as part of this track.

**What `db` holds decides what the claim means:**

| | Stores | Nacre | Windows | The claim |
|---|---|---|---|---|
| A | the maker's, plus the owner's certificate in `db` | starts | starts | Weak: anything signed under Microsoft's certificates in `db` starts too, such as a Linux loader that then runs what it likes, if the third-party one is there |
| B | the owner's PK and KEK; `db` has the owner's certificate and Microsoft's for Windows only | starts | starts | Only the owner's images and Windows' boot loader |
| C | the owner's only | starts | **does not** | What this track's goal says |

- **Changing PK, KEK or `db` can make BitLocker ask for the recovery key.** By
  default it relies on the TPM's PCR 7, which measures the Secure Boot state
  [7]. So: recovery key at hand first, and BitLocker suspended for the change
  (Microsoft's own procedure for this was not found: **unverified**).
- Once enrolled, Nacre needs no Secure Boot change per boot. Today every
  session turns it off and on again (`docs/hardware.md`, "Then", steps 3 and 6).
- **B and C can break the machine's start** if a part of it has an option ROM
  signed under Microsoft's third-party certificate. Whether this laptop does is
  not known. Nor is whether its setup can enrol an owner's certificate, or
  restore the maker's keys. All three must be known first.
- Microsoft's 2011 certificates ran out in June and October 2026, with 2023 ones
  in their place [8]. A `db` for B needs whichever signs the installed
  Windows' boot loader, probably both, and an owner's KEK alone cuts the machine
  off from Microsoft's `db` and `dbx` updates.
- **A firmware setup password is part of the design.** Without one, whoever is
  at the keyboard turns Secure Boot off.

When it is built, `docs/hardware.md`, `README.md` ("Boot a PC from USB") and
ARCHITECTURE.md sections 3 and 12 change. Until an owner's key is enrolled
somewhere, the "built today" row says: tested under QEMU only.

## 8. What it does not protect against

- **Someone at the machine** who can enter the firmware setup, reset it or
  rewrite the flash chip.
- **Hostile or buggy firmware and SMM**, and flaws in the firmware's own check.
- **An old signed image** (4.3).
- **A stolen signing key**, or a changed compiler or build machine: the
  signature says who signed, not what the source was.
- **Changed or read data on disk.** Files and the pool are not authenticated or
  encrypted.
- **Anything after the start.** A kernel bug is as useful as before.
- **A swapped machine or a false screen.** Nothing proves to the owner, or to
  another machine, what is running; that needs measured boot.
- **Availability:** whoever can write the volume can stop the boot.
- **AArch64.**

The threat model's "must hold" says the machine runs *the image the owner
installed*. This gives *an image the owner signed and has not revoked*.

## 9. What was run for the design

Before anything was built, on this Mac, 2026-12-24: QEMU 11.2.0 with TCG, `q35`, 2 cores, 256 MiB, a USB
stick image, a release `shell` kernel at `c349a61`, throwaway keys since deleted.

| Boot | Firmware | Keys enrolled | Result |
|---|---|---|---|
| Signed | secure | yes | shell prompt, 6 s |
| Unsigned | secure | yes | `failed to load ... Access Denied` |
| One byte flipped | secure | yes | the same |
| Signed by another key | secure | yes | the same |
| Good signature, hash in `dbx` | secure | yes | the same |
| One byte flipped | secure | no | boots, prints `Nacre shell` |
| Certificate expired in 2021 | secure | yes (that one) | boots |
| `CheckSum` changed after signing | secure | yes | boots |
| Signed, unsigned `NACRE.CFG` beside it | secure | yes | boots, and the file is read |
| Unsigned | today's | yes | boots: not enforced |
| Signed | secure, `smm=off` | yes | no output in 25 s |

Not run then: `osslsigncode` and `sbsign`; anything on a runner; any real
machine.

## 10. Stages and size

| Stage | What | State |
|---|---|---|
| S1 | The state and the options rule of 2.4, with host tests over every answer | built |
| S2 | `scripts/test-secure-boot.py` | built |
| S3 | The CI jobs, with `sbverify` as the second opinion | built; passed on a runner |
| S4 | `scripts/sign-image.py` for the owner: builds a listed kernel, signs, verifies; about 150 lines | waits for questions 3 and 4 |
| S5 | The documents of section 7 | with the first real key |

## 11. Questions for the owner

1. **Decided, 2026-12-24: the options rule.** With Secure Boot on, or its state
   unreadable, `NACRE.CFG` is ignored and options come only from the image; with
   it off, as before. Changing an option on a signed machine then means building
   and signing again.
2. **Decided, 2026-12-24: `osslsigncode` on the Mac.** Installed with Homebrew
   (2.16).
3. **Where will the real `db` key live?** A hardware token, or an encrypted file
   kept offline. *Recommend:* a token, with PK and KEK offline. Nothing before
   S4 depends on it.
4. **May write, zeroing and bench sticks ever be signed with the real key?**
   *Recommend:* no; they stay a Secure Boot off job.
5. **Which machine is the first to enrol a key, and with A, B or C?**
   *Recommend:* not the laptop. A spare PC without Windows, with C. If it must be
   the laptop, B, after section 7's three unknowns are answered.
6. **Is "old signed images still start" acceptable for this item?**
   *Recommend:* yes, with a new signing certificate as the remedy, and rollback
   taken up with the two image slots.

## 12. Sources

Read 2026-12-24.

1. edk2, `SecurityPkg/Library/DxeImageVerificationLib/DxeImageVerificationLib.c`
   (`master`): `HashPeImage`, `DxeImageVerificationHandler`.
2. Ubuntu package file lists: `ovmf` (noble), `ovmf-generic` (resolute). The
   need for SMM is from Debian's `ovmf.README.Debian`, seen in search excerpts
   only.
3. `actions/runner-images`, `README.md`.
4. edk2, `OvmfPkg/README`: `SMM_REQUIRE`, Secure Boot.
5. edk2, `OvmfPkg/Library/PlatformBmPrintScLib/StatusCodeHandler.c`.
6. UEFI Specification 2.10, section 3.3, globally defined variables, and 8.2,
   `GetVariable`.
7. Microsoft Learn, *BitLocker countermeasures*. That adding a certificate
   changes PCR 7 is from forum answers.
8. Microsoft Support, *Windows Secure Boot certificate expiration and CA
   updates*.
9. Linux, `include/linux/efi.h` (`master`): `efi_get_secureboot_mode`.
10. edk2, `MdeModulePkg/Library/VarCheckUefiLib/VarCheckUefiLibNullClass.c`
    (`SecureBoot` and `SetupMode` read-only, one byte) and
    `SecurityPkg/Library/AuthVariableLib/AuthService.c` (written without the
    non-volatile attribute).
