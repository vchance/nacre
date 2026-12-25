# Signed boot on x86-64

Status: **proposed** (2026-12-24). Nothing in this note is built. It is item 1
of ARCHITECTURE.md section 12 for x86-64 and part of the gate in section 17,
question 1 (a). AArch64 boards are not covered: what their boot ROMs verify is
a different mechanism.

Written against `c349a61` (`master`). Claims about the code cite `file:line` at
that commit. Claims about firmware or tools that were not checked against a
document, a run or the source are marked **(unverified)**. Line counts are
estimates. "Probe" means the boots of section 9, made for this note.

## 1. Summary

- **One file is signed: `BOOTX64.EFI`.** The kernel, the root task, every
  program, the table of what each is given and the NVMe write gate are all
  inside it, so one Authenticode signature covers them. No loader is added, and
  no cryptography is written in Nacre: the firmware does the check.
- **One input is outside it and matters: `\EFI\BOOT\NACRE.CFG`.** It can name
  devices that may do DMA with no IOMMU. With Secure Boot on, the kernel must
  not read it. Options are compiled into the image instead, as the write gate
  is. This carries out the owner's decision of 2026-12-16 ("signed together",
  `docs/review-2026-12-15.md` 12m.3).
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
| `NACRE.CFG` | `options.rs:91`, used at `iommu.rs:551` | **no** | `trusted-dma=`: on a machine with no DMAR table, a device is handed out with nothing confining its DMA. `hot-plug-ports=`: an endpoint behind a hot-plug slot is handed out. In the two restart-test kernels, also when services are killed (`kmain.rs:394`) |
| `BENCH-RUN.MRK` | `benchreport.rs:389` | no | Bench stick only. Planted: the bench does not run. Removed: it runs again, inside its window |
| Saved reports in firmware variables | `varstore.rs:221` | no | Report and bench sticks only. A CRC, not a signature: false figures in a report |
| Load options (command line) | never read | n/a | nothing |
| The disk: GPT, pool, files | programs, at run time | no | Data, treated as hostile by its parsers; not authenticated |
| ACPI tables, memory map, time, random bytes | the firmware | no | Firmware is trusted (ARCHITECTURE.md section 3) |

(Paths without a directory are in `kernel/src/arch/x86_64/`, `kmain.rs` in
`kernel/src/`.)

Probe: a signed image, with Secure Boot on, read and parsed an unsigned
`NACRE.CFG` (it reported the file's one unknown word). The probe had no device
to hand out; that `trusted-dma=` then works is what the matrix's trusted stick
shows. That is the hole to close.

### 2.4 The rule for the options

1. Before the file is opened, the kernel reads the firmware variable
   `SecureBoot`.
2. If it is 1, or cannot be read for any reason but "not found", the file is
   **not opened**. The options are the ones compiled in.
3. If it is 0 or there is no such variable, the file is read as today, and
   replaces the compiled-in options if it is there.
4. The compiled-in options are the text of `NACRE_BOOT_OPTIONS` at build time,
   empty if not set, parsed by the same parser. The kernel prints which source
   it used.

The rule is taken at run time, not from a "signed" build feature, because a
feature can be forgotten when signing and this cannot. It is as strong: someone
who can turn Secure Boot off can run any kernel. A separately signed file would
need signature checking in the kernel, which section 1 avoids.

### 2.5 What an attacker who can write the FAT volume can still do

- Delete or damage the image: the machine does not start Nacre. Refusing is
  what the threat model asks for.
- Put back an older image the owner signed (section 4.3).
- Put there anything else `db` allows (section 7).
- Attack the firmware's FAT and PE parsers, which are trusted.

That attacker may be a Nacre program: `esp` writes that volume
(`user/src/bin/esp.rs`, `docs/fat.md`). With Secure Boot on, a program with
that capability can stop the next boot but not choose its code.

## 3. Signing

### 3.1 The tool

| Tool | This Mac | Ubuntu 24.04 / 26.04 | Notes |
|---|---|---|---|
| **`osslsigncode`** | Homebrew 2.16; **not installed** | universe, 2.8 / 2.13 | signs, verifies, takes PKCS#11 tokens |
| `sbsign`, `sbverify` | not in Homebrew | main, `sbsigntool` 0.9.4 | |
| `pesign` | not in Homebrew | not looked up | |

**Choose `osslsigncode`**: it is the one that both places have, and it can use
a key on a hardware token. On the runner, `sbverify` checks its output, so that
two implementations agree. It has not been run on our image **(unverified)**.
The probe signed with a throwaway script around `openssl`; that shows the image
can be signed and that this firmware accepts it. That script is not for the
repository.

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
as `scripts/laptop-stick.py` does: `shell`, `shell-files`, `shell-net` and the
read-only report stick. Never: `bench` (it lets a program switch off the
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
  related packages. That installing `ovmf` brings it in is likely
  **(unverified)**. `ubuntu-latest` is 26.04 today [3].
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

A new script, `scripts/test-secure-boot.py`, using `make_stick`
(`scripts/test-matrix.py:564`). All but the controls have Secure Boot on, with
the owner's certificate in `db`:

| Case | Expected |
|---|---|
| Signed by the owner | boots; `secure boot: on` |
| Unsigned | refused |
| Signed, then one byte flipped | refused |
| Signed by another key | refused |
| Signed, its hash in `dbx` | refused |
| Signed, with a `NACRE.CFG` naming a `trusted-dma` device | boots; the file is not read; the device is not handed out |
| Signed, with that option compiled in | boots; the device is handed out as `TRUSTED` |
| Control: the unsigned image, no keys enrolled | boots; `secure boot: off` |
| Control: the flipped image, no keys enrolled | boots, showing the flipped letter |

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
4. **The same store does start** the owner's image.

A firmware that does not enforce fails the test, because the refused images
start.

### 6.3 What the kernel reports

One boot line, from `SecureBoot` and `SetupMode` [6], read in `efi_main` before
`options::collect` (`kernel/src/arch/x86_64/efi.rs:330`):

    secure boot: on
    secure boot: off
    secure boot: off (setup mode: no platform key)
    secure boot: unknown (<status>); treated as on

**What it is worth.** It tells an honest owner that the switch is on, and it
drives the rule of 2.4. It is **not evidence** to anyone who doubts the image: a
changed kernel prints whatever it likes, and hostile firmware can answer
whatever it likes. It also does not say *whose* keys are enrolled. Evidence for
someone else needs measured boot. No program is given the state: that would be
a kernel ABI change, and nothing needs it.

### 6.4 Where it runs

One job in `ci.yml`, beside `hardware-report` (`.github/workflows/ci.yml:249`),
on `ubuntu-latest`. Nine boots; each took about 6 s on this Mac under TCG, so
the build is most of the time.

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

## 9. What was run

On this Mac, 2026-12-24: QEMU 11.2.0 with TCG, `q35`, 2 cores, 256 MiB, a USB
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

Not run: `osslsigncode` and `sbsign`; anything on a runner; any real machine.

## 10. Stages and size

| Stage | What | Lines |
|---|---|---|
| S1 | The kernel reads and prints the state; the options rule of 2.4; host tests of the decision | 120 |
| S2 | `scripts/test-secure-boot.py` with the cases of 6.1 and the store builder | 300 |
| S3 | The CI job; `sbverify` as the second opinion | 30 |
| S4 | `scripts/sign-image.py` for the owner: builds a listed kernel, signs, verifies; tested with a throwaway key | 150 |
| S5 | The documents of section 7 | 80 |

S1 to S3 are one pull request: the rule is only shown by the tests. S4 can
wait for the answers below. Local runs of S2 need `osslsigncode` on the Mac;
without it only CI runs them.

## 11. Questions for the owner

1. **Is the options rule right?** With Secure Boot on, `NACRE.CFG` is ignored
   and options are compiled in. It carries out decision 12m.3, but changing an
   option on a signed machine then means building and signing again.
   *Recommend:* yes.
2. **May `osslsigncode` be installed on the Mac** (`brew install osslsigncode`)?
   *Recommend:* yes; otherwise the test runs only in CI.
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
6. UEFI Specification 2.10, section 3.3, globally defined variables.
7. Microsoft Learn, *BitLocker countermeasures*. That adding a certificate
   changes PCR 7 is from forum answers.
8. Microsoft Support, *Windows Secure Boot certificate expiration and CA
   updates*.
