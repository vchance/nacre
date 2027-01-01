# TLS for `fetch`

Status: **approved**, 2026-12-28; **built, stages T0 to T3** (2026-12-29; T4 is not part of the plan). Tried with public
sites from QEMU, not on real hardware. The owner decided that an established outside library may be used
for TLS, as the first third-party code in Nacre's programs, with exact versions fixed, and then approved this plan with
the recommended answers of section 14, stages T0 to T3. The exception is for TLS only: the network stack and everything
else stay our own. A trial build backs section 3 and is described in section 12.

## To decide

**What it gives.** `fetch https://host/path file` works, and a download is known to come from the host in the
address, not from whoever sat on the way. Over plain `http://`, `fetch` still saves
what somebody on the way chose to send (`docs/design-shell-net.md`).

**What it does not give.** No privacy for the name of the host (DNS is plain, and the name goes in the clear in the
ClientHello). No revocation checking (section 8). No protection from a CA that Mozilla still trusts. No sure time:
the check of dates is only as good as the clock (section 7).

**How.** One small program, `tls`, started by the shell for each `https` fetch. It holds one network grant for one
address and one port, the random generator and the clock, and an endpoint back to the shell. A bug in the parsing of
certificates reaches that one connection and nothing else. Inside it: rustls 0.23.49 (TLS 1.3 client, unbuffered
interface, no unsafe code) and a cut-down copy of the RustCrypto provider, vendored with the rest, all versions fixed.

**Trial.** It builds for `x86_64-unknown-none`, `aarch64-unknown-none` and `aarch64-unknown-none-softfloat` with the
flags of `user/`, is accepted by our loader, adds 0.49 to 0.76 MB of code on x86-64, and did a handshake with a local
server on the host in **22.6 KB of heap**. It refused five kinds of bad certificate (two of them with RSA as well) and a cut-down answer, and refused
to start without a good random source. No patch of rustls was needed; the provider needed one small change
(section 3.3). The rustls family is 9 crates. With the provider it is **70 crates** (61 that run and 9 that only
build). That is a lot to hold, and section 11 says how.

**What it costs.** About 2 100 lines of our own code and 2 100 of tests and scripts over four stages, and the vendored code (about
310 000 lines of Rust, 19 MB with tests and benches before pruning). Image of `full`: +0.5 to 0.8 MB. A budget of
512 pages (2 MiB) for the helper. **No change of the kernel ABI** (4.5) in any stage.

**Recommendation.** Do T0 to T3 (section 13). TLS 1.3 only. No switch to turn checks off. Refuse when there is no
good random source, no clock, or a clock earlier than the trust roots. No SNTP now. No post-quantum key exchange now.

| # | Question | Recommended |
|---|---|---|
| 1 | Library and provider | **rustls 0.23.49 plus our cut of `rustls-rustcrypto`**, vendored (2, 3) |
| 2 | Where it runs | **A helper program for each connection, started by the shell** (4) |
| 3 | Trust roots | **The Mozilla list as `webpki-roots`, vendored, refreshed by a script**; a line on the screen when it is over a year old (5) |
| 4 | The clock | **Refuse with no clock or one before the roots' date; no SNTP now; add a `date` command** (7) |
| 5 | TLS 1.2 | **No.** It would add 58 KB and a second set of suites (8) |
| 6 | Redirects | **Reported, not followed** at first; `https` to `https` followed since 2026-12-29 (8) |
| 7 | Post-quantum | **No** (3.5) |
| 8 | Outside code | **In the tree, filtered and pruned, `cargo deny` in CI, a written checklist for an update** (11) |
| 9 | Stages | **T0 to T3 now, T4 later** (13) |

## 1. What there is, and what `https` needs of it

| Today | Where |
|---|---|
| `fetch` is HTTP/1.0, 15 s to connect, 20 s of silence, 10 minutes, 16 MiB, status 200 only | `docs/design-shell-net.md` 3, `user/src/bin/shell/network.rs` |
| A URL with `https` is refused with "https is not supported" | `net/src/http.rs`, `UrlError::Secure` |
| The shell holds the only grant, as a badged endpoint; a child grant can be narrowed to one address and port | `docs/design-network.md` 6.1, `user::net::Grant::derive` |
| The kernel's generator says whether it is seeded and refuses unless weak output is asked for | `docs/entropy-and-time.md` 6 |
| The wall clock is read once at boot; it may be unconfirmed, may be local time, or may not exist (Raspberry Pi) | `docs/entropy-and-time.md` 7, 13 |
| Programs are built position independent, with the flags of `kernel/build.rs`, and the loader takes only relative relocations | `docs/design-aslr.md` 2 |
| No third-party runtime code anywhere in the tree | `docs/design-network.md` 5.1; `ARCHITECTURE.md` 14 says dependencies are "few, vendored and audited" |

The kernel saves floating-point and vector registers whenever a program stops (`kernel/src/arch/x86_64/fpu.rs`: XSAVE
where there is one, FXSAVE otherwise; `ARCHITECTURE.md`, "CPUs"), so a program may use vector instructions. A correction
to the brief: the programs are built soft-float on x86-64 (`x86_64-unknown-none` has SSE off), but on AArch64
`kernel/build.rs` builds them for `aarch64-unknown-none`, which is **hard float**. The kernel itself is softfloat.
The trial built all three targets.

## 2. Which library (question 1)

**Why not our own cryptography.** One flaw in a constant-time routine, in padding checks, or in the order of
certificate checks is a flaw in every download, and none of it can be found by testing alone. The libraries below have
years of review, test vectors from outside (Wycheproof and others) and people who fix advisories. We write the glue,
the policy and the tests. We do not write AES, a hash, an elliptic curve, RSA or an X.509 parser.

Facts read on 2026-12-28 unless said otherwise: crate pages and the version lists on crates.io, the RustSec
advisory database (commit of 2026-12-28), the crates' own sources, and the trial.

| | rustls 0.23.49 + `rustls-webpki` 0.103.17 | `rustls-rustcrypto` 0.1.0-pre.0 (provider) | `embedded-tls` 0.19.0 | `graviola` 0.4.6 | `ring` 0.17.14 as the provider |
|---|---|---|---|---|---|
| Is | TLS 1.2 and 1.3 state machine, with its own certificate checker | the crypto for rustls from RustCrypto crates, 1 699 lines | TLS 1.3 client, own certificate code | Crypto for rustls from formally proven assembly (s2n-bignum) | BoringSSL-derived C and assembly |
| Released | 2026-12-11 (rustls), 2026-11-29 (webpki) | 2026-11-09, 2 releases ever | 2026-06-01 | 2026-12-04 | 2025-03-11 |
| Licence | rustls `Apache-2.0 OR ISC OR MIT`; webpki `ISC`; `rustls-pki-types` `MIT OR Apache-2.0`; `untrusted` `ISC`; `subtle` `BSD-3-Clause`; `zeroize`, `once_cell`, `hashbrown` MIT or Apache-2.0; `foldhash` `Zlib` | `MIT OR Apache-2.0` | `Apache-2.0`, plus the RustCrypto crates (`p256`, `aes-gcm`, ... 0.10 and 0.13 generation) | `Apache-2.0 OR ISC OR MIT-0` | `Apache-2.0 AND ISC`, and the older OpenSSL and BoringSSL terms in its source |
| Crates it brings (our target build) | 9 | 61 more with the provider as it is: the provider and 60 under it (the trial: 70 in all, 9 of them only at build time) | not built; its manifest lists about 20 normal dependencies | 2 (`cfg-if`, `getrandom`) | about 5 (`cc` and its helpers at build time) |
| `unsafe`, assembly | rustls: `#![forbid(unsafe_code)]`. webpki: no `unsafe` token in `src/` (counted) | none of its own (1 token); the crates under it have many (section 3.4) | few; depends on the crates under it | assembly and intrinsics throughout | C and assembly, 107 files, 230 `unsafe` tokens (counted) |
| Audited | Cure53, May to June 2020, for CNCF: rustls, webpki and ring; findings minor, and the summary says there was "not much to improve" ([report](https://cure53.de/pentest-report_rustls.pdf), [summary](https://jbp.io/2020/06/14/rustls-audit/)). **That is the old `webpki` and an old rustls**, not today's code. I found no newer report | No. Its README says "DO NOT USE THIS IN PRODUCTION" | No audit found | No audit found; README: "very new, so exercise due caution" | Part of the 2020 Cure53 audit |
| Verifies certificates | Yes: chain to a trust anchor, dates, name (SAN only, no CN), key usage, basic constraints, name constraints, a path-length limit of 6 intermediates and a budget on signature checks. Tested in the trial (section 12) | (is the provider) | Its own code in `src/pki.rs`: **skips the date check when the clock returns nothing** (`if let Some(now)`), one trusted CA and not a store, and I found no check of basic constraints, key usage or name constraints in it (grep, not a review). The default verifier, `NoVerify`, accepts everything | (provider) | (provider) |
| Alive | 19 releases in 12 months; 119 in all; 0.24 in development | 1 release in 12 months | 2 in 12 months | 8 in 12 months | Security-only maintenance by the rustls team ([RUSTSEC-2025-0007](https://rustsec.org/advisories/RUSTSEC-2025-0007), withdrawn after that was agreed) |
| RustSec | rustls 7, webpki 6 (below) | none filed | none filed | none filed | 0.17.12 fixed a panic (RUSTSEC-2025-0009) |
| Builds for our targets | **Yes** (3) | **Yes, with a flag and a patch** (3.3) | not tried | **No**: "`std` is required by `graviola` because it does not declare `#![no_std]`"; and it needs AVX2, ADX, BMI2 (x86-64) or `aes`, `sha2`, `pmull` (AArch64), which the default QEMU CPU and the Pi 4 lack | **No**: the C part needs a C library's headers (`assert.h not found`) for a bare target |

**The advisories that touch rustls and webpki** (from the database, all fixed by the versions pinned here):

| Advisory | What | Fixed | Matters here |
|---|---|---|---|
| RUSTSEC-2026-0285 | TLS 1.3 handshake messages accepted across a key change | rustls 0.23.45 | Yes: any 1.3 client |
| RUSTSEC-2026-0346 | `Debug` of client session values shows secrets | 0.23.46 | We never print them; `Debug` of a session is banned in `tls` |
| RUSTSEC-2026-0347 | Data sent to the outer server after an ECH rejection | 0.23.46 | No ECH |
| RUSTSEC-2026-0348 | Brotli certificate decompression allocates up to 1 GiB before authentication | 0.23.46 | **No: the feature is not built.** A feature we leave out is a bug we do not have |
| RUSTSEC-2026-0349 | An unauthenticated ServerHello downgrades later connections to classical key exchange | 0.23.46 | No post-quantum group, no stored key share |
| RUSTSEC-2024-0336, -0399 | A loop in `complete_io`; a panic in `Acceptor::accept` | 0.23.5, 0.23.18 | Not used (unbuffered client) |
| webpki RUSTSEC-2026-0098, -0099 | Name constraints for URIs and wildcard names accepted wrongly | 0.103.12 | Yes: path checking |
| webpki RUSTSEC-2026-0382 | Distrusted intermediates (emSign) accepted | 0.103.16 | Yes |
| webpki RUSTSEC-2026-0049, -0104 | CRL matching and a panic in CRL parsing | 0.103.10, 0.103.13 | No CRLs are used, but the parser is compiled in |
| webpki RUSTSEC-2023-0053 | CPU use in path building | 0.101.4 | The budget in 0.103 |

That is thirteen advisories in two crates in about three years, ten of them in 2026. It says the code is read and
fixed. It also says we will have to update, often. Section 11.

**Recommendation: rustls 0.23.x, `default-features = false`, features `hashbrown` only.** No `std`, no `tls12`, no
`logging`, no `brotli`, no `aws_lc_rs`, no `ring`. Use the unbuffered interface: no I/O inside the library, so it is
driven by our own loop, with our own deadlines. Pin `=0.23.49` and take the next 0.23 patch release after
reading it. Do not move to 0.24 until it is released and read.

**Alternatives.**

- *embedded-tls*: smaller, but its certificate checker is its own and thinner, as the table shows; one trusted CA
  cannot be a root store; one cipher suite family. It would mean writing the missing checks ourselves, which is
  writing security code. No.
- *Our own TLS on top of a crypto crate*: rejected for the reason above, and TLS 1.3 is about 4 000 lines of state
  machine that rustls already has and has had audited.
- *A C library (mbedTLS, wolfSSL, BearSSL)*: C in the trusted part, a C toolchain in the kernel build, and nothing is
  gained. No.

## 3. The crypto provider (question 2)

### 3.1 What is needed

TLS 1.3 client only, so: AES-128-GCM and AES-256-GCM, ChaCha20-Poly1305; SHA-256 and SHA-384, HMAC, HKDF; key
exchange X25519 and secp256r1 (RFC 8446 section 9.1 says a compliant server must accept P-256, so it is the fallback
that always works); **verification only** of ECDSA P-256 and P-384, and RSA PKCS#1 v1.5 and PSS (RSA keys are still the
larger part of the Mozilla list, and TLS 1.3 asks RSA servers for PSS). No signing, no Ed25519, no client
certificates, no QUIC, no TLS 1.2.

### 3.2 The choice

| Option | Result |
|---|---|
| `rustls-rustcrypto` as released | Builds with a flag (below). 1.07 MB of code on x86-64. Pre-release, "do not use in production", draws random bytes from `getrandom` in the key exchange and **panics** if that fails (`UnwrapErr`, `kx.rs`) |
| **Our cut of it, vendored** (recommended) | The trial's copy: 1 256 lines left of 1 699, a part of them (not counted) TLS 1.2 code that a feature keeps off; **0.76 MB on x86-64**; no signing, no Ed25519, no QUIC; random bytes only through our own function, and a refusal is an error and not a panic. It stays the RustCrypto code underneath |
| `graviola` | Does not build, and would exclude the test machines (above) |
| `ring` | Does not build without a C library; a C and assembly code base; rejected |
| `aws-lc-rs` | C and assembly (BoringSSL's descendant); needs a C toolchain; the only provider with post-quantum groups. Rejected for the same reasons as `ring` |

### 3.3 What the trial needed

- **Flags:** none beyond those of `user/`. With the released `rustls-rustcrypto` one more was needed:
  `--cfg getrandom_backend="custom"` and a function `__getrandom_v03_custom` in the program, since `getrandom` 0.4
  has no backend for a bare target. The cut does not use `getrandom` at all.
- **Patches to the provider (the cut):** `SecureRandom` and the key exchanges draw bytes from one function the
  program installs (`set_entropy`) that returns "not seeded" as an error; X25519 takes a 32-byte seed from it
  (`StaticSecret::from`), and P-256 takes a `rand_core` face of it; `load_private_key` always fails; the signing,
  Ed25519 and QUIC modules are gone. Each is a deletion or a few lines. Nothing in rustls was patched.
- **Features:** `x25519-dalek` needs `static_secrets` for the seed to be ours; `rsa` and `ecdsa` are used with
  `default-features = false` and only what verification needs.

### 3.4 Constant time on our targets

- **AES-NI cannot be used by the stock crates here, and the fallback is constant time.** `cpufeatures` 0.3.2, which
  `aes`, `polyval`, `sha2` and `curve25519-dalek` ask, has its runtime test **return false on `target_os = "none"`**
  (`src/x86.rs`, `__unless_target_features!(@runtime ...)`; on AArch64 the same, `src/aarch64.rs`, "runtime CPU
  feature detection is unavailable"). So on our targets all of them take the software path. In the trial's x86-64
  program there is no `aesenc`, `pclmulqdq`, `sha256rnds2` or `xmm` instruction at all. (The AArch64 program does
  contain `aese` and `aesmc` instructions, 435 of them, but they are the crate's hardware path, which the test above
  never selects.)
- The software paths are written to be constant time: `aes` is bitsliced ("a constant-time pure Rust
  implementation", `aes` 0.9.4 `lib.rs`); `polyval` multiplies as BearSSL does ("in constant time", `field_element.rs`);
  ChaCha20 is add, rotate and xor; SHA-2 has no table of secrets. P-256, P-384 and X25519 use `crypto-bigint` and
  `curve25519-dalek` with a constant-time design. **`crypto-bigint` before 0.7.6 had timing flaws that depended on
  the compiler and CPU (RUSTSEC-2026-0387); the trial has 0.7.12.** That advisory is why this is not settled by
  reading the source: nobody has checked the instructions our compiler makes. Not done; a test to add is in section 9 (T1), and the gap is in section 15.
- **Can AES-NI be turned on?** On x86-64, yes, in two ways. (a) `-C target-feature=+aes,+pclmulqdq,+sse2`: then every
  machine must have them, and the default QEMU CPU (`qemu64`) does not, which would break most of the test matrix.
  (b) A small patch so that `cpufeatures` runs its CPUID test also on `none`: CPUID is not privileged, and the kernel
  saves the vector state. It is a vendored patch to a crate we do not otherwise touch. On AArch64 no: reading the
  feature registers is not allowed at EL0, and the kernel does not tell programs (it would need a boot-information
  field; **not** an ABI change, but not free either). **Recommendation: software only now.** Speed is enough: on
  the host (an Apple core, so far faster than QEMU's emulation of a PC) the software AES-GCM took 0.23 s for 16 MiB
  (70 MiB/s) and ChaCha20-Poly1305 0.10 s (153 MiB/s); the host's own AES instructions took 0.02 s (862 MiB/s).
  Under QEMU without KVM the numbers will be many times worse. **Not measured**; the ten-minute limit of `fetch` is
  the bound. Worth a measurement in T2 before anyone adds the patch.
- The key exchange and the handshake secrets are ephemeral. Leaking a bit of one ephemeral key through timing from a
  program on the same machine is a small risk for a public download. It is not nothing, and `docs/speculation.md`
  does not make it go away.

### 3.5 Post-quantum key exchange (X25519MLKEM768)

Not needed now, and not useful for what `fetch` does. It protects the **confidentiality** of recorded traffic against
a future quantum computer. `fetch` sends a path and a host name and receives a file the server gives to anybody; there
is nothing to record that is secret. Certificates and signatures stay classical either way. Costs: an ML-KEM crate
(no pure-Rust provider in the rustls family has one except `graviola`, which does not build here), about 300 lines to
connect it as a key exchange group, a ClientHello 1.2 KB larger, and the downgrade cases RUSTSEC-2026-0349 shows.
Reconsider when `fetch` carries a password or a token, or when the RustCrypto provider has it.

## 4. Where it runs (question 3)

**Recommendation: a program for each connection, started by the shell, holding that one connection.**

```
 shell (fetch)  --- request, deadlines, Ctrl-C --->  tls  (one connection)  --- TCP bytes --->  net  --->  server
 files, console   <--- plaintext, or a refusal ---   roots, clock, random          a grant for one address and port
```

**What the shell does for `fetch https://...`**

1. Parses the URL (the parser exists), looks the name up (as it does now), and keeps the address.
2. Derives a child grant from its own: role `connect`, remote prefix `address/32`, ports `port..port`, `sockets` 1,
   and nothing else (`Grant::derive`).
3. Starts `tls` (the image is one the shell holds, like `demo`), with: the child grant's endpoint; a capability to
   the random generator (`READ`) and the clock (`READ`); a budget; the notification of Ctrl-C; and an endpoint of its
   own with the shell, over which the plaintext and the refusals pass in the shape of the other sessions (the `ring`
   crate and a pool the shell owns). The shell hands over the host name, the port and the request bytes.
4. Reads the answer exactly as it reads one from `net` now. Our HTTP parser (`net/src/http.rs`) stays in the shell;
   it already takes hostile input.

**What `tls` holds.** The grant for one address and port, with one socket. Entropy and clock, read only. Its own
budget. The channel to the shell. **It holds no file, no console, no other grant, no image, no device.** It does not
write to the terminal. It cannot reach any address but the one.

**What it learns.** The host name, the request, the file's bytes. It stores nothing: no session tickets (resumption
off), no cache.

**If a bug in certificate parsing is used.** The attacker is a server, and already controls the bytes of that one
answer. In `tls` it can: send what it likes to the shell (it could anyway), and say a certificate was fine (a false
verdict: it was already on the way, so this is no worse than no TLS). It cannot read or change files, reach another
host, or learn what the shell is doing. The shell does not trust the helper for anything the server could not
already say.

**When it dies** (a fault, the budget, Ctrl-C): the shell sees the end of the program (the domain ends; the channel
closes). The network service sees the session's memory go (the unmap notice,
`docs/design-network.md` 6.5) and resets the connection within one wake. The shell says "the TLS helper ended; nothing
was saved", removes the half-written file by the existing path (`Incoming::abandon`), and the next command is
unaffected. It is **not** restarted, as there is nothing to restart: no state.

**How `fetch` learns that a certificate failed.** The first thing `tls` sends is a status: connected, or a refusal
with a **number from a fixed list** and up to two words of detail (times). The shell prints its own text for the
number. Nothing the server sent is printed, as `docs/design-shell-net.md` has it: the host name printed is the one
the user typed. Examples:

```
fetch: https://example.org/x refused: the certificate expired on 2026-11-02 (the clock says 2026-12-28, from the CMOS)
fetch: https://example.org/x refused: the certificate is for another name
fetch: https://example.org/x refused: no known authority signed the certificate
fetch: https://example.org/x refused: no good random source on this machine
fetch: https://example.org/x refused: the clock is earlier than this system's list of authorities (set it)
fetch: https://example.org/x: the connection ended with no close_notify; 65 555 bytes came and were not kept
```

The list: `NoRandom`, `NoClock`, `ClockTooEarly`, `Expired`, `NotYetValid`, `WrongName`, `UnknownAuthority`,
`BadSignature`, `BadCertificate`, `NoTls13`, `PeerAlert(n)`, `ProtocolError`, `Truncated`, `TooLarge`, `Timeout`,
`Interrupted`. In the trial rustls told apart expired, not yet valid, wrong name, unknown issuer and bad signature.

**Alternatives.**

| | For | Against |
|---|---|---|
| Inside the shell | Nothing to start | A flaw reaches the shell's files, stick and terminal. **No** |
| Inside `net` | One less program | `net` sees every client's traffic, and the most trusted network code would hold 70 crates. **No** |
| One `tls` service for all connections | One start | Many servers' secrets and parsers in one address space; a flaw in one connection reaches the others. **No** |
| A separate `fetch` program | The parser leaves the shell too | A larger change, and `fetch` stays a command. Possible later |

**Cost in places.** The shell starts programs already (its limit is 2 programs at a time in `full`:
`docs/design-one-kernel.md` 4.3); `tls` counts as one. Domains: the 13 of 16 already counts the shell's 2. Images: 18 of 24
(`abi::boot::MAX_IMAGES`), `tls` makes 19. The shell needs one place for the image and one for the random
generator; its free places are measured in `docs/design-one-kernel.md` 4.1 (12 free, 3 at the fewest). **To be
measured in T2.** Budget for `tls`: image about 200 pages, heap 22.6 KB at a handshake plus buffers, stack: the
handshake with an RSA chain ran in a 16 KiB thread on the host, the smallest macOS gives (**not measured on the
targets**). Recommend **512 pages** and a first stack of 8 pages, then measure.

## 5. Trust roots (question 4)

- **Which:** Mozilla's list as the `webpki-roots` crate gives it (1.0.12, 2026-11-10): **112 trust anchors, about
  50 KB** of data in the program (counted in its source; as `TrustAnchor` values, not whole certificates). Chosen
  because it is the list rustls and webpki are tested with, it is a compile-time constant, and it keeps Mozilla's
  distrust dates and name constraints (`mozilla_applied_constraints`). Not the machine's: nothing here has a store.
- **Where it is kept:** in the `tls` program's image. Not on the disk, not given by the shell: a program that cannot
  be told other roots cannot be tricked into them. The shell cannot change them. The user cannot add a root without
  rebuilding the image, which is stated in the manual. (A private CA for a lab is a later feature, T4, through a
  build setting and never a file, and only in an image that says so on its first line.)
- **Updated:** by a script run by a person (`scripts/update-roots`), which fetches the crate version named on its
  command line, checks its checksum against the registry's, and writes the new copy into `third_party/`. It is a
  normal update of outside code (section 11) with one extra: the date of the list (`ROOTS_DATE`, the release date of
  the crate) is written next to it. Mozilla and the CA/B Forum remove roots a few times a year: the 2026 advisories
  RUSTSEC-2026-0381 (`webpki-roots` before 1.0.10) and RUSTSEC-2026-0382 (webpki) are both about distrusted
  intermediates still accepted. **An image over a year old has a stale list.** The `tls` program prints, once, "the
  list of authorities in this image is from 2025-12-01" when `ROOTS_DATE` is more than a year before the clock. It
  does not refuse by age (decision for the owner, section 14).
- **Size:** 50 KB of image, 112 entries.
- **Licence:** the crate's data is under CDLA-Permissive-2.0 (crates.io metadata and its `LICENSE`; the data is a
  derived work of the CCADB data under the CCADB usage terms). That is permissive; it asks for the licence text to
  go with the data. The image's notices file carries it (section 11).

## 6. Randomness (question 6)

TLS needs random bytes for the ClientHello, the key exchange and nothing else on the client. If they are guessable the
connection is not secure, and nothing shows it. So `tls` **never asks for weak output** (`ALLOW_WEAK` is not in its
code, and `grep` for it is a CI check). It asks `ENTROPY_READ` for each draw and takes "not seeded" as an error, which
rustls turns into a refusal before one byte is sent. In the trial, with the function returning "no", the handshake
ended with `FailedToGetRandomBytes` after 0.0 ms and an empty connection.

What the user sees: `fetch: https://... refused: no good random source on this machine`. `http://` is not affected.

On which machines (`docs/entropy-and-time.md` 13):

| Machine | Random | `https` |
|---|---|---|
| x86-64 QEMU with no CPU model (`qemu64`): the whole default matrix, `q35` and `pc` | **Not seeded** | **Refused.** This is the boot that tests the refusal |
| `x86-usb-q35-4-cpumax` (RDSEED, RDRAND) | Seeded | Works. Boots that need a good connection use it |
| `x86-usb-q35-4-rng` (a virtio-rng the firmware drives) | Seeded | Works |
| AArch64 `virt`, Cortex-A76 or A53, and the HVF machines | Seeded from the device tree | Works (once `full` exists there; it is x86-64 only today) |
| `arm-raspi4b` | **Not seeded**, and no clock | Refused, for both reasons |
| The x86 test laptop | Seeded: Intel CPUs since Broadwell have RDSEED (`docs/entropy-and-time.md` 13) | Should work. Untried |

So the https boots in the matrix must run on a machine that has a seed. That is a change to the test script, not to
the design.

## 7. Time (question 5)

A certificate says "valid from, valid until". The check is only as good as the clock, and ours:

- is read once at boot from the hardware clock and carried by the monotonic clock;
- is **taken** to be UTC; a PC that also runs Windows keeps local time there, and then it is wrong by the zone's
  offset (up to 14 hours), and the log says "unconfirmed" (`docs/entropy-and-time.md` 7). The `TIME_READ` info word
  carries the source (firmware, CMOS, PL031, set) and a count of steps, **not** whether it was confirmed; that stays
  in the boot log;
- may not exist (Raspberry Pi) or be set by nobody.

**What `tls` does, without ever skipping the check:**

1. No clock (`NOT_READY`): refuse, `NoClock`. Say how to set it.
2. A clock earlier than `ROOTS_DATE` (the date of the list in the image, never earlier than `abi::time::EARLIEST`,
   2024-01-01): refuse, `ClockTooEarly`. Such a clock is a dead battery or a default; every certificate would look
   "not yet valid" or, worse, an old expired one would look valid. This rule is not a guess: no honest clock can
   be earlier than the data in the image.
3. Otherwise the check runs with the clock as read, in rustls (`TimeProvider`), and the answer is the answer.
4. A failure of dates says **the date it saw and where it came from**: "the clock says 2026-12-28 10:00, from the CMOS,
   not confirmed as UTC". That is what the user needs to see that the clock, not the server, is wrong.

What stays wrong: a clock a few hours off in the safe direction (late) accepts a certificate that expired a few
hours ago; in the unsafe-looking direction (early) it refuses a certificate issued that morning. Neither is a
practical attack: the first needs an attacker with a certificate that expired in the last day and its key; the second
fails closed. Said here so that nobody believes the date check is stronger than the clock.

**SNTP: not now.** It is a second protocol, a second parser of hostile input, and a time source that is itself
unauthenticated (anybody on the way can answer, which is the problem TLS is there to solve). Where it would help: a
Pi that has no clock at all. The cheaper way is a **`date` command** that shows the clock, its source and how often it
was set, and a `date set <time>` that sets it (the shell did not hold the right to set it in T2; the root task did, and gave it in T3: see "T3 as built"). If the owner wants SNTP later it is a separate small design with its own trust
statement (several servers, a limit on the step, only before the first `https` of a boot). I do not recommend it
until the Pi 4 is a target for `full`.

## 8. Rules (question 7)

| Rule | Which |
|---|---|
| Versions | **TLS 1.3 only.** `tls12` is not built (it adds 58 KB: 813 396 against 755 668 bytes of code in the trial, and the older handshake with its renegotiation and CBC history). A server that offers only 1.2 gets `NoTls13`: "this server does not speak TLS 1.3". How common that is I did not check (**unverified**); the first complaint is the sign to build the feature |
| Suites | AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305. Key exchange X25519 and P-256. Signatures: ECDSA P-256 and P-384, RSA PSS and PKCS#1 v1.5 (the latter only as a certificate signature). No SHA-1 anywhere, no RSA key exchange, no static keys |
| No switch to turn verification off | `tls` has no option for it, no command-line, no environment, no file. The roots are in the image. rustls has a `dangerous()` interface; no crate of ours may name it: a CI step greps the tree for `dangerous` and `NoVerify` outside `third_party/`. The tests use a **test image** with a test root list, built with a feature only the test kernels turn on, and the kernel's `build.rs` checks, as it does for the write build of `nvme` (`check_what_writes`), that the ordinary image holds none of the test root's marker text |
| Name check | The host name of the URL is the name asked for and the name sent as SNI. webpki checks it against the DNS names in the certificate's subject alternative names; the common name is **not** used. A URL with an IP address works only if the certificate has that address as an address entry |
| Chain | webpki's: at most 6 intermediates, a budget on signature checks and on name-constraint comparisons (so a hostile chain cannot burn CPU: RUSTSEC-2023-0053), key usage and basic constraints, dates, name constraints, and the distrust list in `webpki-roots` |
| Revocation | **Not done.** No OCSP: rustls reads a stapled response and logs it "unvalidated" (`webpki/server_verifier.rs`), it does not use it. No CRL: webpki can check one, but nothing here would fetch or keep it. A certificate that was revoked and has not yet expired is accepted. Mitigations: short certificate lifetimes where servers use them, and the list refresh of section 5. This is the same position as most small clients, and it is a limit |
| Redirects | **`https` to `https` is followed** since 2026-12-29 ("Redirects as built"): at most 5, each hop a new connection with the whole of the checks. Never from `https` to `http`. A fetch that began with `http://` follows nothing and is told where the file is |
| Sizes | One handshake message at most 65 535 bytes (rustls's own limit); the whole handshake at most 20 s (the same silence limit as now, and 15 s to connect); a record at most 16 KiB of plaintext; the content at most 16 MiB; the 10 minutes in all. A server that sends one-byte records is stopped by those limits, not by counting records |
| Truncation | The end of the TCP connection **without** a `close_notify` is the error `Truncated`, not the end of the file. The trial caught this: its first version took the end for success and said "OK" to a cut answer (65 555 bytes of 100 000). With a `Content-Length` that is already complete, the shell may accept the early end; with none, it may not |
| Other | No client certificates. No resumption, no 0-RTT, no session tickets kept. ALPN `http/1.1`. No certificate compression. No ECH. No logging of keys or of `Debug` of a session. One exception: for NTS key establishment only (`Config::for_key_establishment`) the exporter secret is handed, in memory, to `nacre-nts`, which takes no other and wipes it |

## 9. Tests (question 8)

Nothing here needs the public internet.

**Host (`cargo host-test`):**

- **A test server** for the host and for QEMU: a small program under `tests/` using rustls with the ring provider
  as a *dev-dependency of the host test only* (it is not in any image), or the system's OpenSSL; it makes its own
  PKI with fixed times, as the trial's harness did. It serves a body of a given size, can cut at any point, and can
  send what it is told.
- **Bad certificates**, each a test that must end in the named refusal. The trial did these on the host with a
  real handshake: expired; not yet valid (a clock 100 days early); wrong name; unknown root; a changed byte inside the
  certificate's signature; for RSA: wrong name and a changed signature; a server that closes after the ClientHello;
  a garbage record; the data cut at half with no `close_notify` (the case that was wrong first). To add: a chain
  with an intermediate that is not a CA; a leaf used as a CA; a name constraint; a wildcard that spans labels;
  a certificate with the right name only in the common name; an end certificate that is also the root; a chain of 8.
- **Known answers.** The provider's parts against outside vectors: Wycheproof (AES-GCM, ChaCha20-Poly1305, ECDSA
  P-256/P-384, RSA PKCS#1 and PSS, X25519 and ECDH) and the RFC 8448 trace of a TLS 1.3 handshake, run through our
  provider so that a mistake in the cut is seen. The vectors are checked into `tests/vectors/` as data, with their
  source and licence.
- **The wrapper.** A test that no path calls `ALLOW_WEAK`; a refusal for each of the list of section 4; the
  protocol between shell and `tls` with the hostile-peer tests of `ring` (`docs/ipc.md`).
- **Constant time** (new, T1): a timing test of P-256 and X25519 on the host for the cut, as a smoke test, and a look
  at the disassembly of the AArch64 and x86-64 programs for a conditional branch on a secret in the field code
  (section 3.4). I do not know a cheap way to make the second complete. Said so.

**Fuzzing.** `fuzz/` gets: `tls_chain` (arbitrary bytes as an end certificate and intermediates, a fixed name and
clock, into webpki's verifier; it must not panic and must stop in a bounded number of steps); `tls_records` (arbitrary
bytes as the server's side of a connection into the client, with a test provider whose AEAD is the identity so that
the fuzzer reaches the handshake parsers instead of dying at the tag; the identity provider exists only in the fuzz
build and the build fails if it is in an image); `tls_wire` (the shell and `tls` channel). Seeds from the host test
server's transcripts. Upstream rustls and webpki have fuzz targets of their own (**not checked** whether they run
continuously).

**The power of a hostile server**, written as tests: it can send endless data (stopped at 16 MiB); be silent
(20 s); send a 64 KiB handshake message (accepted, bounded) or a larger one (refused); a chain that is long or
costly (budget); one-byte records (the time limits); an alert flood; a key update flood (the time limits; rustls
answers each); tickets (ignored); a certificate for the wrong name (refused); and anything at all after our request
(the file, as `fetch` handles any answer today). It cannot reach the terminal, the files, or another host.

**QEMU boots** (new boots on the x86 `full` kernel; no change to the matrix's machines except the seed):

| Boot | Machine | What it checks |
|---|---|---|
| `x86-full-shell-tls` | `-cpu max` (seeded), a clock set with `-rtc base=` | A server on the host, with the test PKI. Files of several sizes over `https` arrive whole, compared on the host with what was sent. The same server serves: an expired certificate (the clock set far ahead instead of a second certificate, and also one real expired one), a wrong name, an unknown root, a cut answer. Each must leave the existing file unchanged |
| `x86-full-shell-tls-noseed` | the default `qemu64` | `https` is refused with "no good random source"; `http` works |
| `x86-full-shell-tls-noclock` | `-rtc base=` before `ROOTS_DATE` | `https` refused with `ClockTooEarly` |
| `x86-full-tls-crash` | a test kernel | `tls` is ended (the seed's mechanism): the shell says so, the file is removed, the next fetch works |
| `x86-full-shell-tls-hostile` | seeded | A server that is silent after the handshake, one that never answers the ClientHello, one that sends a 100 MB body, Ctrl-C in a handshake and in a body, a chain of four P-384 certificates and a 60 529-byte certificate message (T3, as built) |
| `x86-full-shell-tls-speed` | seeded | 4 MiB over `http://`, AES-128-GCM and ChaCha20-Poly1305, timed; the record layer's own speed; the stack and heap lines (T3). Takes no part in the gate: it prints numbers, it fails only on a wrong byte |

The daily boots (the long matrix) get the first two and the crash boot. The PR gate runs the host tests and the one
boot a change touches (`feedback_long_ci_daily_only`).

## 10. The test image

The test image's root list and the test clock are for the test kernels only. If a test feature is on, the program
prints a line that says so when it starts, and `build.rs` fails an ordinary kernel whose `tls` holds the test root's
marker. That is the same device `check_what_writes` uses.

A program of the shell holds no right to the kernel's log (ABI 6.0), so the helper's lines (the marker, the stack and heap
it used, "crashing on purpose") go to a console. `run tls` is lent the shell's console like any program. The fetching
helper is lent none, **except in the test image**: the shell's feature `tls-test-console`, which only the kernel's
`full-tls-test` turns on, lends it the console, and `build.rs` fails a kernel whose shell holds the marker
`NACRE-SHELL-LENDS-A-CONSOLE-TO-TLS` and is not that one (or the other way round). The matrix fails a test image that
says nothing of its stack and heap (`tls_stack_problems`): a guard that reads no figure passes nothing.

## 11. How outside code is held (question 9)

This is the first. `ARCHITECTURE.md` 14 says "few, vendored and audited". Here that means:

- **In the tree, not fetched at build.** Under `third_party/`, only the 70 crates the `tls` image is built from,
  filtered to the target (`cargo vendor` of the whole lock file took 93 crates and 123 MB in the trial, with Windows
  crates and others we do not use; the 70 are 19 MB with tests and benches, which are pruned). A checksum file for
  each crate (`cargo vendor` writes it) and `[source]` replaced so the build never goes to the network. A build with
  the network off must work; CI does it.
- **Exact versions.** `=` in the manifests, `Cargo.lock` committed and used with `--locked`. The provider cut is
  ours (`nacre-tls-provider`), with a header that names the upstream version and lists each change.
- **`cargo deny`** (new in CI, as a check on every pull request and daily): advisories against a copy of the RustSec
  database (a **daily** check also fetches the newest, so an advisory against a pinned crate turns the daily red
  even if no one touched it); licences from an allowlist (`Apache-2.0`, `MIT`, `ISC`, `BSD-3-Clause`, `Zlib`,
  `Unicode-3.0`, `CDLA-Permissive-2.0`; anything else needs a line in `deny.toml` and a reason); bans (`ring`,
  `aws-lc-sys`, `openssl`, `native-tls`, `cc` as a build dependency, any crate with a build step that runs a C
  compiler, `getrandom` since the cut does not use it); sources (only the vendored directory, no git dependencies).
  I did not run `cargo deny`; the advisory check of this note was done by reading the database directly.
- **Which programs may use it.** Only `tls`, by an optional feature of `user` that only `full` turns on, as
  `usb-write` is. Every other program, and the kernel, builds exactly as now. `check_what_writes`' sibling in
  `kernel/build.rs` fails the build if any other program's image holds the roots' marker or a rustls string.
- **Notices.** A `THIRD-PARTY-NOTICES` file, made by a script from the licences of the vendored crates, with the
  texts of the BSD-3-Clause, ISC, Zlib and CDLA ones (they ask for it), shipped in the image's documentation and
  checked in CI against the list of crates.
- **What is read at an update:** a written checklist in `docs/third-party.md`, and the pull request that updates must
  answer each line.
  1. The advisories since the last update, for every crate in the tree.
  2. The diff of `third_party/` for the crates that changed (for rustls and webpki, the release notes and the
     diff of `src/`; for the others, the diff).
  3. New crates, new features, a changed `build.rs`, new `unsafe`, new inline assembly, a new `extern`. A new crate
     is a decision; the number is in the pull request.
  4. The licence of each changed crate against the allowlist.
  5. The size of the `tls` program, before and after.
  6. The host tests, the known-answer vectors, the fuzz corpus run for 10 minutes, the boots `-tls`, `-tls-noseed`.
  7. For `webpki-roots`: the list of removed and added anchors, read, and the date.
- **When.** At least every release of rustls or webpki (they came 35 times in the last year), and at once for an
  advisory that touches the tree, within a week for anything that reaches certificate checking.
- **`cargo vet`** (Mozilla's audit records) would let us record our reading per crate. It is more than one person
  keeps up for 70 crates. Not recommended now; the checklist and the diff are the review.
- **What it does not give.** A vendored crate is as good as the version vendored; nobody here has read 310 000 lines.
  What we keep small is what runs: the program's reach (section 4), the features left out (section 2), and the
  provider's own 1 256 lines (about 900 when TLS 1.2 is cut out).

**How few crates.** 70 today (61 that run). Of those, 9 only run at build time: `autocfg`, `paste`, `proc-macro2`,
`quote`, `syn`, `unicode-ident`, `rustc_version`, `semver`, `curve25519-dalek-derive`. Cuts that are possible, in
the order I would take them:

| Cut | Crates | Cost |
|---|---|---|
| Leave X25519 out; P-256 only (RFC 8446 makes P-256 mandatory) | `x25519-dalek`, `curve25519-dalek`, `curve25519-dalek-derive`, and any helper only they need (not checked which): 3 to 6 crates, about 23 KB, 37 000 lines | Servers that prefer X25519 get a P-256 share (they accept it); the handshake is slower. Measure first |
| Our own RSA verification on `crypto-bigint` instead of the `rsa` crate | `rsa`, `crypto-primes`, `pkcs1`, and maybe a few more: 3 or more crates, 17 KB, 16 600 lines | About 250 lines of padding code we must get right. That is the cryptography we said we would not write. **No** |
| Patch `ecdsa` so it does not pull `rfc6979` (signing only) | 1 crate | An edit to vendored code for one crate. Not worth it |

With the first cut only, about 64 crates. I did not try these cuts. I would not chase the count; the cost of a crate is the line count we read, not the count of
crates, and the biggest are `crypto-bigint` (47 000 lines) and `hashbrown` (22 000).

## 12. The trial

Made in a scratch folder (not in the tree; the code is described here and not committed). One crate, `tlsclient`
(no_std, 150 lines): `config()` builds a `ClientConfig` with `builder_with_details` (rustls's `no_std` entry, which
needs a `TimeProvider` and a `CryptoProvider` from us), the TLS 1.3 version only, a root store of one certificate;
`get()` drives `UnbufferedClientConnection::process_tls_records` with a trait `Io { read, write_all }`, sends a request
and reads until `close_notify`. A bare program (`_start`, a bump heap, `panic = abort`) calls it; built with
`user/user.ld` and the PIE flags of `kernel/build.rs`:

```
-Crelocation-model=pic -Clink-arg=-pie -Clink-arg=--no-dynamic-linker -Clink-arg=--apply-dynamic-relocs
profile.release: panic = "abort", lto = true, overflow-checks = true     (as the repository's)
rustc 1.97.1 (2026-07-14), cargo 1.97.1
rustls =0.23.49 { default-features = false, features = ["hashbrown"] }
```

**Builds** (loadable code, rodata; `text`+`rodata` of the ELF's allocated sections, the 1 MiB test heap left out;
`bare` without the call was 2 bytes of code):

| Target | Provider as released | **Our cut** | Cut, `opt-level = "s"` | Cut with TLS 1.2 |
|---|---|---|---|---|
| `x86_64-unknown-none` | 1 072 708 + 39 689 | **755 668 + 34 089** | 492 196 + 32 617 | 813 396 + 38 849 |
| `aarch64-unknown-none` (what `user/` builds) | 923 448 + 32 775 | **636 896 + 27 119** | not built | not built |
| `aarch64-unknown-none-softfloat` | 873 484 + 31 415 | **606 256 + 26 375** | 437 268 + 26 161 | not built |

- **Our loader takes them.** `loader::parse` with `Limits::NACRE`, as `check_loads` does: both the x86-64 and the
  AArch64 image: "position independent: true", 427 and 423 relocations, all `R_X86_64_RELATIVE` or
  `R_AARCH64_RELATIVE`, none left unapplied in the bytes.
- **The profile** is the repository's (`opt-level` 3 by default). `opt-level = "s"` takes a third off.
- **What the `full` image grows by:** the program's loadable size, once, about 0.5 MB (size-optimised) to 0.8 MB
  (as the repository builds). I could not measure the image itself: there is no release build on this machine and a
  `full` build was not to be started. With the 512 pages (2 MiB) of budget the sum of section 4.3 of
  `docs/design-one-kernel.md` goes from 20 736 to 21 248 pages (81 to 83 MiB); the boots have 256 MiB.
- **Flags and patches needed:** none for rustls. For the provider as released: `--cfg getrandom_backend="custom"`
  and one function. For the cut: the edits of 3.3. `rustls` needs `hashbrown` for `no_std`; `once_cell` with `race`.
- **It does not work by itself with:** `ring` (no C library headers for a bare target: `assert.h` not found), and
  `graviola` ("`std` is required by `graviola`").

**Handshakes on the host** against a local rustls server with the ring provider, on the loopback, 127.0.0.1, each in
its own run, with the client's heap counted by a counting allocator on the client's thread
(`host-run3`, output below). The client library is the same source as the bare build; the host's AES is the host's
unless said:

```
good                               OK                         peak heap 22 574 B (config alone 7 084 B)  allocs 156   4.7 ms
RSA good (2048)                    OK                         peak heap 27 256 B (config alone 7 289 B)  allocs 248  11.0 ms
expired certificate                InvalidCertificate(ExpiredContext{..})                  
not yet valid (clock 100 d early)  InvalidCertificate(NotValidYetContext{..})
wrong name                         InvalidCertificate(NotValidForNameContext{..})
unknown root                       InvalidCertificate(UnknownIssuer)
bad signature on the certificate   InvalidCertificate(BadSignature)           (ECDSA and RSA)
closes after the ClientHello       Io
garbage record                     InvalidMessage(HandshakePayloadTooLarge)
data cut short, no close_notify    Truncated        (65 555 bytes had come)
random refused                     FailedToGetRandomBytes   (0.0 ms, nothing sent)
1 MiB answer: OK      16 MiB answer: OK      beyond the output buffer, under 100 KB of heap
```

**Heap of one handshake: 22.6 KB** with an ECDSA P-256 chain, 27.3 KB with RSA-2048, of which 7 KB is the
configuration (a root store of one root, the provider). A real chain has three certificates of 1 to 2 KB; I did not
try a public server (nothing in this work goes to the internet), so **add a few KB, not measured**. The 112 anchors
of the real root list are borrowed data and a vector of 112 entries (about 8 KB, estimated).

**Speed on the host** (software crypto switched on with `--cfg aes_backend="soft" --cfg polyval_backend="soft"
--cfg chacha20_backend="soft" --cfg sha2_backend="soft"`, which is what the bare targets get): 16 MiB took 0.23 s for
AES-128-GCM and 0.10 s for ChaCha20-Poly1305; with the host's AES instructions 0.02 s. Server and client in one
process, one core of an Apple CPU.

**Stack:** a handshake of each kind ran in a thread of the smallest stack the host gives (16 KiB; requests for less
are rounded up, so I cannot say less). **Not measured on the targets.**

## 13. Stages (question 10)

Each can be merged alone and leaves the tree working. Lines are our own code and tests, rough.

| Stage | What | Code + tests | ABI | Boots | Needs |
|---|---|---|---|---|---|
| **T0** | Vendoring and holding: `third_party/` (filtered, pruned), `.cargo` source replacement, `deny.toml`, the CI steps, `THIRD-PARTY-NOTICES`, `docs/third-party.md` with the checklist, `scripts/update-roots`. The tree has the crates and nothing uses them yet | 250 + 100 (scripts and checks); vendored 310 000 lines | none | none | The owner's yes to the section 11 shape |
| **T1** | `nacre-tls` (no_std, host-testable; one crate with the policy: the config, the refusal list, the clock rules, the limits, the driving loop) and `nacre-tls-provider` (the cut, with our edits); the test server; the host tests of section 9; the fuzz targets; the known-answer vectors | 900 + 1 500; the provider's 900 are the cut of upstream | none | none | T0 |
| **T2** | The `tls` program and the shell (its HTTP layer must refuse an answer with no status line and no body: `nacre-tls` refuses data or a close before the request, but cannot tell an early close from an empty answer after it): `fetch https://`, the helper's channel, the refusals printed, the image into `full`, the entropy capability to the shell, the test image and its marker check; `x86-full-shell-tls`, `-noseed`, `-noclock`, `-crash` | 700 + 400 | **none**: the calls used (derive a grant, give capabilities in a spawn, `ENTROPY_READ`, `TIME_READ`) exist | 4 new | T1 |
| **T3** | `date` and `date set`; the roots-age line; the hostile boots; the speed measurement under QEMU and the decision on the AES-NI patch; the stack and budget measured and set | 250 + 150 | none | 1 new | T2 |
| T4 (later, only if wanted) | TLS 1.2 (+58 KB); X25519 out; a private CA by build setting; SNTP in its own design (following `https` redirects was in this row and is built) | 100 to 400 each | none | | |

**ABI:** none of these needs a change of 4.5. Two things would, and neither is in the plan: telling programs the
AArch64 CPU features (for hardware AES there, a boot-information field or a call), and a call to set the clock from a
program other than the one root gives the right to (`TIME_SET` already exists with the `WRITE` right; the root task
can give it). If the owner wants either, it is a separate yes.

### T1 as built (2026-12-28)

`tls/` (workspace of its own: `nacre-tls`, `nacre-tls-provider`, `link`), `tls-host/` (test server, host tests; a
workspace of its own on crates.io, its lock file checked against `tls/Cargo.lock` by `scripts/check-tls.py`, its
compiler the same as `tls/`'s), the fuzz targets `tls_chain`, `tls_records` and `tls_session` in `fuzz/`, the
known-answer files in `tls/vectors/` (every case) and `tls/nacre-tls-provider/kat/` (the selection in every
image), `scripts/{check-tls,make-vectors,mutate-tls}.py`. Where it differs from the text above:

- `tls_wire` (the shell's channel) is T2's (see "T2 as built").
- The provider's statics are made with `Box::leak` once per provider, from a `Fill` function the program gives; no
  `unsafe`, no global to set.
- Without `std`, rustls does not say which webpki error a bad chain is: a leaf used as an authority, a path length,
  a depth, a name constraint are all `Refusal::BadChain`.
- Two features, `test-roots` and `test-provider`, exist for tests; `scripts/check-tls.py` proves where they are named,
  that `cargo tree -e features` of the program does not have them, and that a call to each `with_test_*` function
  does not compile in the program's build. The shipped configuration has no switch.
- RSA keys outside 2048 to 8192 bits (the `rsa` crate itself takes 1024 to 8192), an all-zero X25519 secret and a
  P-256 key share that is not one uncompressed point are refused (upstream accepts them); AES-GCM's confidentiality
  limit is 2^24 records.
- The known-answer runner is `nacre_tls::known_answers::{run_embedded, run}`; T2 calls `run_embedded` in a boot. Each
  file has fixed counts of accepted, refused and skipped cases. `ECDSA_P256_SHA384` has no published case.
- **The input buffer is 97.5 KiB** (six records), not the two records first built: rustls joins the records of a
  handshake message in the buffer, and the design's 65 535 bytes (section 8) need five of them. A fixed cost: the
  steady state of a transfer is 111 KB above the start in the host test, a handshake with a message of 65 535 bytes
  238 KB (the figures of section 12, 22.6 KB of heap, were for small chains and did not count the input buffer, which
  the trial held as a stack array). Both are inside the 512 pages (2 MiB) of budget for `tls`.
- `get` ends a connection politely, best effort and inside the limits: a close_notify after an answer, the queued alert
  after a refusal. Data that comes before the request was sent, and a close before it, are refusals.
- Mutation checking: `scripts/mutate-tls.py` (48 mutants; three survive on purpose and are listed in the script with
  the reason; the result is in the T1 report).
- **Not done:** a test of the timing of the secret-dependent operations (no timing harness was built; CUT.md says which
  are not constant time), and a look at the disassembly of the AES, ChaCha20, X25519, P-256 and RSA code for
  secret-dependent branches and table reads (build-check scans for vector instructions and nothing else). Both
  were done in T3, as far as they go (see "T3 as built").
- The resumption mutant survives because a `no_std` rustls has no session store; the client does not resume and a
  test says so.

### T2 as built (2026-12-28)

`tlswire/` (crate `nacre-tlswire`: the channel's numbers, the job page, the refusal codes and the words the shell prints for
them; host tests in `tlswire/tests/wire.rs`), `tls/program/` (package `nacre-tls-program`, the program `tls`; it replaces
`tls/link`, which is gone), `tls-host/pki/` (the test authority and the tool that issues the test certificates, with the
authority's key in the open: it is trusted by the test image only), the shell's `fetch https://` (`user/src/bin/shell/network.rs`),
the image in `full` and in the kernel with the shell (`kernel/build.rs`, `kernel/src/kmain.rs`), the feature `full-tls-test`,
and the boots. Where it differs from the text above:

- **The channel.** Not the `ring` protocol of other sessions: the shell lends `tls` a pool of 5 pages (page 0 the job, a
  magic and lengths the program checks; pages 1 to 4 plaintext) and an endpoint. `tls` calls it with `Data{len}` (the shell copies
  the bytes out of the pool once, in pieces, into the file, and answers `More` or `Stop`), `End(refusal)` or `Done{bytes}`. The
  shell treats every number from `tls` as hostile: a length over the pool, a label it does not know, a second `End`, are
  "the TLS helper said something that makes no sense; nothing was saved". There is no "connected" message: the first
  message is data or an end (TLS cannot say "connected" before the first plaintext is there).
- **The grant.** The shell derives it from its own for one fetch: role `connect`, remote address `addr/32`, remote ports
  `port..port`, one socket. `tls` holds it, a copy of the generator (READ) and of the clock (READ), its own budget (512 pages),
  the channel and nothing else (no file, no console, no device). The shell has three slots more than before: the
  image of `tls`, and READ copies of the generator and the clock that the root task gives it (`link::shell::ENTROPY`,
  `CLOCK`, flags `WITH_ENTROPY` and `WITH_TLS`; since 2027-01-01 the generator's copy is the shell's in every kernel, for the programs it starts, see `design-posix.md` 4.2). Places beside the shell: 43 now, as before; the lowest figure over the boot fell from 33 to 31, by two and not three: the low point is not the shell's start but the moment when root makes the two copies (the originals are deleted at once), and the image of `tls` is a slot that root held already, so what it added is the two copies. (That reading is from the code, not from a trace of the slots.)
- **More refusals.** The codes are the design's 16 and `Closed`, `Connection` (with what the network service said: the
  server refused, no answer, the service did not allow it) and `Usage`; `BadCertificate` carries which fault.
- **The stack.** The design said 8 pages, then measure. A known-answer run (`run tls`) needed more than 16 pages; the first
  stack is 32 pages (128 KiB) for both. Measured by the program itself (`tls: stack used N of M bytes, heap mapped K bytes`):
  a fetch used 20 to 33.5 KB of stack (the largest: a handshake and 1.5 MB of data) and the known-answer run 69.5 KB (x86-64) and 71.7 KB (AArch64); the heap mapped was 192 KiB for a fetch and 64 KiB for the known answers.
- **Budget and image.** The image (x86-64) is 1 405 120 bytes in the file, 1 251 361 loaded (306 pages: code 937 KB, rodata 287 KB): more than the 0.5 to 0.8 MB that section 12 said, because `user` and the network client are in it too. Budget
  512 pages = image 306 + stack 32 + heap 48 + the session's pool 16 and the shell's 5, with about 100 pages to spare (it is the budget that went unused, not a limit that was reached). (`full` is 1.4 MB bigger, the kernel with the shell too.)
- **`run tls`** is the known-answer run (`run_embedded`: 273 cases, 144 accepted, 108 refused, 21 skipped), in the kernel with the
  shell on both architectures (`x86-shell-tls-answers`, `arm-shell-tls-answers`) and in the boots of `full`.
- **The network service does not start without a seed**, so on the default `qemu64` there is no network at all, not "https
  refused and http works" as the table of section 6 said. `x86-full-shell-tls-noseed` therefore checks "the network is gone" and `run tls`;
  `NoRandom` stays a defence in depth (the generator's quality is read at each draw) that the host tests cover.
- **The shell's HTTP layer** accepts `https://` (port 443 by default, `Host` without the port when it is the default); a
  redirect of `https` is followed ("Redirects as built"; until 2026-12-29 it was only printed). Over `http://` it is still only
  printed: "the server answered with status 302; it points to <address>, which is not followed: type it to fetch it", for an `https`
  address or a path of at most 200 bytes of visible ASCII. An answer with no bytes or no status line is refused
  (`Short` or `Malformed`), as `http://` did already for the first.
- **The build.** `kernel/build.rs` runs the `cargo` that `tls/rust-toolchain.toml` selects (the environment of the outer cargo
  removed), `--locked --offline --release`, into `target/tls-program` (the test image: `target/tls-program-test`), and copies the
  program into the kernel. A machine without that toolchain gets a message that says what to install. The marker check:
  the test image's marker text and the test authority's certificate are in the program of `full-tls-test` and in no other kernel
  (`kernel/build.rs`), and `make_stick` in the matrix says the same of every kernel it writes to a stick.
- **`tls` takes `nacre-rt`, not `user`.** A first build took all of `user` (drivers, `font`, `loom` by way of `ring` and `nacre-klog`), which put
  25 crates of ours in `tls/Cargo.lock` and failed cargo-deny. `rt/` (package `nacre-rt`) holds what a program needs to run and nothing of the
  drivers: the entry point and system calls, the heap, printing, the stack and time and entropy calls, and the network client with its slot
  layout (`link::net`). `user` re-exports it (`pub use nacre_rt::*`), so no program of the system changed. For this, three
  things moved: the package `ring` is `nacre-ring` (the library is still `ring`; a package called `ring` is the banned one), its
  loom models are `ringloom/` (so `ring` names no `loom`), and the SHA-256 that `aslr` needs is `sha256/` (it was in `nacre-nvme`). `tls/Cargo.lock` has
  six crates of ours more than before (`abi`, `loader`, `nacre-net`, `nacre-ring`, `nacre-rt`, `nacre-tlswire`) and no `loom`, no `font`, no patch.
  `scripts/third-party.py verify` looks at each of them: no build script, no build-dependency, no outside dependency, `publish = false`.
- **No build script in `tls/`.** The linker script of the system's programs is given to the one program's link by `cargo rustc ... -- -Clink-arg=-T...`
  in `kernel/build.rs`.
- **The build's environment is a list, and what is left is set over.** `kernel/build.rs` runs cargo with `PATH`, `HOME`, `CARGO_HOME`,
  `RUSTUP_HOME` and `TMPDIR` and nothing else of the caller's (and rustup's auto-install off), so that a `CARGO_TARGET_*_RUSTFLAGS`, a
  `CARGO_PROFILE_*`, a `RUSTC_WRAPPER` or a `RUSTFLAGS` cannot change the cryptography (with them the reviewer's AVX2 build kept 11 000 vector
  instructions into later builds). What a configuration file could still say is set over it with variables, which cargo reads before any file:
  `CARGO_ENCODED_RUSTFLAGS` is the flags (the list `TLS_FLAGS`, which the build compares with `tls/.cargo/config.toml`), `RUSTC` is the compiler
  that rustup names for `tls/` and `RUSTC_WRAPPER` is empty (`RUSTC_WORKSPACE_WRAPPER` is not set, even empty: it gives the workspace's crates another `-C metadata` and so another file; only `[build] rustc-workspace-wrapper` can set it, and that is refused), and `CARGO_PROFILE_RELEASE_PANIC`, `_LTO` and
  `_OVERFLOW_CHECKS` are what `tls/Cargo.toml` says of the release profile (compared too). What no variable can set over (`patch`, `source`,
  `paths`, `include`, `env`, `unstable`, the other keys of the release profile, a linker) is kept out by refusing the file: every configuration
  file above `tls/` and in `CARGO_HOME` but `tls/.cargo/config.toml` must hold only `[alias]`, `[term]`, `[net]`, `[http]`, `[cargo-new]`,
  `[future-incompat-report]`, `[build] jobs`, `target-dir` and `rustc-wrapper` (this build gives its own folder and an empty wrapper), `[registry]`, `[registries]`, `runner` and `rustflags` of a target, and the dev, test and bench profiles, in a form read line
  by line (a bare key, a value of one line); a dotted or quoted key, an inline table or a list over several lines is refused, because it is not
  read with certainty. The folder's `.git` decides nothing, so a tree made by `git archive` builds. `cargo -V` and `rustc -V` are compared with
  the file's version exactly (`1.97.1 (`, not `1.97.10`). The configuration files are read by their real path (a symlinked checkout has the files of the folders cargo finds). `scripts/third-party.py` has the same list (`KEEP_ENV`) and the same refusal, read with a
  TOML parser, builds the program as plain cargo does and as `kernel/build.rs` does and requires the two files to be the same (`build-check`), and trusts by path only the repository's own files (this checkout's root config and, in a worktree, the main checkout's). The kernel
  build does not scan the program for vector code (it would need a disassembler); `third-party.py build-check` does, in CI.
- **The crates of ours that `tls` is made with are a list.** `scripts/third-party.py verify` has the seven (`nacre-rt`, `nacre-net`,
  `nacre-tlswire`, `nacre-ring`, `nacre-sha256`, `abi`, `loader`) at their folders and refuses another path, a `[lib]` with more than a name,
  `test` and `bench` (a `path`, `proc-macro`), a build script or any table but the few they have, in them and in the members of `tls/`.
- **A name's final dot** (`example.com.`) is the name's own and is not part of what is used: the URL's host is `example.com`, which is what the
  resolver, the certificate's check, the server name sent and the `Host` line all get (`nacre_net::http::name`).
- **The test server** has two modes more (`empty`, `nostatus`; the boot `x86-full-shell-tls` serves each; the modes for redirects
  are under "Redirects as built"); the boots are in `scripts/test-matrix.py`
  (`tls_machine`, `run_tls`): `x86-full-shell-tls`, `-noseed`, `-noclock`, `x86-full-tls-crash` (the test image faults when the request
  is for `/crash.test`, after the first of the answer), and the two known-answer boots.
- **Done in T3:** the `tls_wire` fuzz target and the `-hostile` boot (below).

### T3 as built (2026-12-28)

- **`date` and `date set`** (`console/src/date.rs` parses, `user/src/bin/shell/date.rs` runs). `date` prints the clock as `YYYY-MM-DD HH:MM:SS UTC`, where
  it came from (firmware, the CMOS clock, the PL031, or set by hand) and how often the system set it; for a clock that was not set by hand it says that the
  firmware's clock is often the local time, not UTC (the case on Windows machines). `date set 2027-03-01 12:00:00` (or `2027-03-01T12:00`, seconds and a
  final `Z` optional, always UTC) sets it.
  **Who may.** Only the shell, at its own console: the root task gives it its copy of the clock with `READ | WRITE` (it had `READ`), the kernel's own
  `WRITE` right on the clock being the authority (`TIME_SET`: no ABI change). `tls` still gets a copy with `READ` only, and nothing that the shell lends
  carries `WRITE`; no program the shell runs, no file, no network answer reaches `date set`.
  **The floor.** Nothing earlier than 2024-01-01 00:00:00 UTC (`abi::time::EARLIEST`, the lowest the kernel takes and the lowest `ROOTS_PUBLISHED` can be: the floor of section 7) is taken: the shell says so in words
  before it asks, and the kernel refuses it too (`INVALID`). The upper limit is the year 2261 (2^63 nanoseconds). There is no other check: a date in
  the future is taken, and then certificates that are not yet valid are accepted as valid; `date set` says so ("certificate dates are checked against this
  time"). A time between 2024-01-01 and `ROOTS_PUBLISHED` is taken by `date set` and then makes `https` refuse with `ClockTooEarly` (the rule of section 7, item 2, is `tls`'s; the boot sets 2025-06-01 to see it): `date set` does not duplicate it, so that a clock can still be set to what it really is.
  **In every kernel with a shell** (2026-12-31). The shell's clock is its own argument bit, `WITH_CLOCK`, and no longer comes with the
  generator: a machine without a network, or whose card is not driven, sees and sets its time. `date` also says "not confirmed": the
  kernel's standing of the boot reading is not in what `TIME_READ` answers. The line about certificates is said only where `https` is.
- **Review of T3, M1: `date set` and the file history.** The file service read a clock whose source is `SET` as confirmed, which was written for a
  time service that does not exist; with `date set` one wrong year typed would thin the history by age (the reviewer's host test: a year 40 ahead,
  101 commits to 33 in ten passes, one after thirty) and the date put back did not restore it. Fixed in the program: `nacre_files::service::Clock::from_wall`
  makes every reading unconfirmed and there is no way to confirm; with the default policy (aged tiers) `RETAIN` and the periodic pass both refuse on an unconfirmed clock (`apply_retention`, `fs/src/history.rs:405-412`), so nothing is dropped by age or by `RETAIN`; there is no separate rule for a full disk (it answers `NoSpace`, it drops nothing); only the explicit drop of a named commit stays. **What reaches whom (found
  while testing the fix):** the file service that serves the disk (`ROLE_DISK_SERVICE`, `ROLE_DISK_RANGE`, the supervised starts) is given **no clock** at all (root gives
  `wiring::CLOCK` only to the RAM service of its own test, `files()` at `root.rs:1400`, READ); there `time::now` fails, the stamps of commits are `None` and the
  pass is refused as it was. So on a disk today age thins nothing, with or without this fix, and the reviewer's case is real for the engine, for the test
  service (whose clock the root task sets at every boot, forward an hour and back, so it saw `SET` in every boot) and for **the day a clock is wired to the disk service**, when
  the old mapping would have turned deletion on. "Nothing is thinned by age" is the state of the disk before and after; it is a change only for the RAM test service.
  Tests: `a_clock_set_by_hand_years_ahead_drops_nothing` (history written under the right date, then 30 + 30 service passes with a clock 40 years
  ahead and then back; with the mapping edited to confirmed it fails, shown by running it so; the control, a confirmed clock, loses more than half) and the boot
  `x86-full-shell-tls-history` (three boots of one disk: 24 files; `date set` 2067 and 150 s, the date put back, 70 s and one more fetch so that a drop would be
  checkpointed; a restart and 130 s; the commits counted on the host with `nacre-fs info`). Until 2026-12-31 the boot had no teeth against
  the mapping, the disk's service having no clock. It has one now (`docs/design-time.md` stage 3): the commits carry their times, and the boot
  also checks that they say `time=hw` before the date is typed and `time=hand` after.
  The other readers of the clock, its source and its steps: `tls` (the dates of certificates: meant), `random` (a check at boot that the steps count is 0, which
  `date set` cannot reach: it runs before the shell), the boot's `entropy_and_time` (sets the clock itself), the boot identifier of a RAM pool (made from the wall time).
  **Stamps.** A commit carries the wall time as read, right or wrong, where the service has a clock (the disk's and the RAM test service), and its note says what the clock rested on (`docs/filesystem-format.md` 5.3): commits written during a wrong date have a wrong stamp for good, and the
  newest stamp is what a *confirmed* clock must not be behind before age may drop anything (`clock_refused`). With no confirmation that
  rule is dormant; the day a time service confirms a clock, a commit stamped 2067 would hold age-thinning off until 2067. Left as it is (a stamp is what was read,
  and an honest one is worth keeping on a machine with no other clock); whoever builds confirmation must meet it.
- **The roots-age line.** When the clock is more than 365 days after `ROOTS_PUBLISHED`, `tls` sends the shell a `Stale` note (wire label `NOTE`, one number: the publish date;
  the program has no console of its own) before the handshake, and the shell prints, once per boot, `fetch: note: the list of authorities in this image is from
  2026-11-10 (more than a year before the clock)`. No fetch is refused for its age. A second note in one fetch is a protocol fault.
- **The hostile boot** `x86-full-shell-tls-hostile` (seeded `-cpu max`, the clock of the `tls` boot): a server silent after the handshake ("the server was
  silent too long", 20 s), one that never answers the ClientHello ("the handshake took too long"), one that sends an endless body ("it is larger than 16 MiB":
  stopped at the limit, the 100 MB are not read), Ctrl-C in the middle of a handshake and in the middle of a slow body ("interrupted"), each fetched over a
  file that is there: the file is as it was (compared on the host with `nacre-fs`), no `.incoming-` file is left; then a chain of four P-384 certificates and a
  certificate message of 60 529 bytes (the most the limits take; the PKI makes them as kinds `deep` and `fat`), and a plain fetch still work. The `tls` boot also has `date`, a refused
  `date set`, a set clock, and a check that the roots-age line is printed once.
- **Speed under QEMU** (`x86-full-shell-tls-speed`, TCG, `-cpu max`, on an Apple-silicon host, so the whole machine is emulated): the same 4 MiB file in one
  fetch, timed by the host's watch from the command to `fetched`: `http://` 8.3 s (496 KiB/s), `https` with AES-128-GCM 6.8 s (600 KiB/s), with ChaCha20-Poly1305
  6.7 s (609 KiB/s); the program's own watch says 6.0 s. The `https` fetches are not slower than `http`; under QEMU's emulation the cryptography is not the bottleneck of a fetch, and that is all
  this shows. Caveats: the two fetches come from two different server programs (a Python one for `http://`, the Rust test server for `https`), so `https` being faster is
  the servers and not the protocol; the record-layer figures below are the speed of **encrypting**, which is what the test image measures, and a fetch **decrypts** (the same
  order of work, not measured); and the network path (the NIC, the stack, the copy to the shell) is in every figure. The record layer alone (the test image runs it after each `run tls`, 4 MiB in records of 16 000 bytes, no
  network): AES-128-GCM 105 ms (38 MiB/s), AES-256-GCM 123 ms (33 MiB/s), ChaCha20-Poly1305 53 ms (75 MiB/s): the crypto is 2% of a fetch. One run each; the
  ratios between the three were the same in two runs, the absolute figures vary with the host's load.
  **The AES-NI patch: do not write it.** It would speed 38 MiB/s up to the host's speed on a real machine, in a fetch that spends 2% in AES even when emulated; on
  hardware a fetch over a network is limited by the network. The patch (a vendored `cpufeatures`, 3.4 (b)) costs a second fork of a crate and the proof that no
  vector register is used outside it (the build-check scans for exactly that now). Not measured: real hardware (the laptop was not used), KVM.
- **Stack and budget.** `STACK_PAGES` stays 32 (128 KiB). Measured with the program's own line at the end of each fetch and known-answer run: 11.6 to 36.8 KB for
  fetches (the largest: the chain of four P-384 certificates and the 60 529-byte message, 36.8 KB; a plain fetch 33.4 KB), 69.6 KB for the known answers (which run
  every verification algorithm, RSA up to 8192 bits included: the largest of all the code the program has) on x86-64, 71.7 KB on AArch64. That is 55% of the stack at most, and
  the boot checks that no line of any boot says more than 75%. Heap mapped: 192 KiB (48 pages) for a fetch, **448 KiB (112 pages) for the 60 529-byte
  certificate message**, 64 KiB for the known answers. The budget: 512 pages = image 306 + stack 32 + heap 112 at most + pools 16 and 5 = 471, **41 pages (8%) to spare** in
  the worst chain measured; the 100 pages of spare said in T2 was for the plain fetch. It stays 512, and the statement that holds (after S1, found in two reviews) is this: **rustls allocates for each entry of a message
  (a certificate, a name, an extension) before anything is checked, and its own limit of 65 535 bytes per message lets a hostile server make 1.2 to 1.3 MiB of heap of one; so
  nothing reaches rustls that is larger than a sound server sends, by kind, and the heap of a connection stays at 104 to 106 KiB above its start (on the host, measured: 1 KiB = 1 024 bytes) in every hostile case measured
  (memory.rs), 111 KiB for a normal `CertificateRequest`, 232 KiB for the fattest chain alone, and 250 KiB for that chain together with a `CertificateRequest` at its limit; in the guest the fattest chain maps 448 KiB (112 pages).** The figures for the guest
  with both together are **not measured in a guest**: they come from a model of the guest's heap (`rt/src/heap.rs`, 153 pages) run by the reviewer, which gives at most 448 KiB mapped and 164 KiB left in every mix tried at the limit of 8 KiB, and all 612 KiB mapped at 16 KiB with names of 3 bytes, which is why the limit is 8. The limits, and why a sound server stays below each:
  - *In the clear, for the whole connection* (`nacre-tls`, `driver.rs`, `Clear`): every byte that comes from `io.read` is judged once, before rustls sees it, with no key state: the
    5-byte record headers are followed and, in each record of outer type 22, the handshake framing across records. Each message must be a `ServerHello` (type 2; a `HelloRetryRequest`
    is one) of at most **2 048 bytes** with its header, and there are at most **2 messages** in the clear (a retry request and a server hello). A sound ServerHello is 90 to 130 bytes
    (random, the session id sent back, a key share of 32 or 65 bytes, the version), a retry request adds a cookie of a few hundred at most. In TLS 1.3 every other handshake message is in a
    record of outer type 23, so a message of another type in a record of type 22 is a hostile server (or TLS 1.2, which rustls refuses anyway). Other record types (alerts, change cipher
    spec, data) are for rustls, which is why an alert or a retry request first does not get the rest past it: the check is on every record, not on the first. A record that claims more than 16 384 + 256
    bytes is refused here as too large (`Size::Record`): rustls refuses a record from its header only from 16 384 + 2 048, and before the first key it does not look again, so records of 16 641 to 18 431 bytes
    would pass unjudged (the fourth review). At the first byte over the rule the bytes before it go to rustls and the rest does not: the record is cut there
    (its length is rewritten, or its header is taken out when nothing of it is in), so a TLS 1.2 `ServerHello` followed by its `Certificate` in the same flight is still answered by rustls as `NoTls13`; the
    driver's own refusal waits until rustls wants more input. Peaks on the host (debug), above the start, with the messages the test server really sends (TLS 1.2 layout, which is how rustls reads them before a version is agreed):
    without the check a `Certificate` of 21 600 empty entries in the clear 1 256 KiB (1 285 681 bytes), a `CertificateRequest` of 21 000 one-byte names 1 272 KiB (1 302 090 bytes), the same after an alert or a
    retry request, and in records of 16 641 to 18 431 bytes; 4 096 empty messages in one record 343 KiB (351 153 bytes); with it 104 KiB (106 228 bytes; 105 KiB after a retry request). Refusals: "protocol: a handshake message in the clear that is not a ServerHello",
    `TooLarge(Message)` for a ServerHello over its size, "more handshake messages in the clear than a server sends".
  - *After it* (`aead/chain.rs`, in the decrypter, on the plaintext, whatever the record cuts): the size of the body by kind: `CertificateRequest` **8 KiB** (none, or a list of a few authorities of
    about 100 bytes; one of 40 names of 100 bytes, 4.3 KiB, works, and so does one of 2 700 names of 3 bytes on the wire (8 150 bytes) together with the fattest chain in one connection: the server sends its
    CertificateRequest and then its Certificate in TLS 1.3. **A server that lists a whole public root store (about 15 KiB) is refused**: rare on public sites, and the price of the heap that is left), `EncryptedExtensions` **4 KiB** (under 100 bytes in practice: ALPN, groups, server name), `CertificateVerify` **2 KiB**
    (a signature of 64 bytes to 1 KiB for RSA-8192), `Finished` **64** (32 or 48), `NewSessionTicket` **8 KiB** (200 to 1 000, a stateless one up to 2 000), `KeyUpdate` **16** (1),
    any other kind **256** (rustls refuses them). `Certificate` keeps rustls' 65 535, since the fat chains (60 529 bytes) are a measured case, with **at most ten certificates in all, the leaf
    included** (the leaf, up to six intermediates, a root some send, one more), and **in each entry at most 8 extensions and 16 KiB of extensions** (a sound entry has none, or an OCSP staple of 1 to 5 KiB and a few
    SCTs; one of 13 000 extensions inside 64 KiB is an allocation each). A message over its limit is refused at its fourth byte, before rustls has it: `TooLarge(Message)`; a chain over the number, `TooLarge(Chain)`. **No message of a TLS 1.3 server
    has an empty body** (a Finished has the hash, a KeyUpdate a byte), so an empty one is refused too. **At most 32 messages begin in one record**: a whole handshake flight has five, and rustls keeps 40 bytes
    for each message of a record, so without this a record filled with one-byte messages left 68 KiB of the guest's heap in the handshake, and used up all of it when a server with an accepted certificate sent it
    afterwards (the same model). The limits are a risk that a server with something larger is refused: most are four times or more what is seen, but `CertificateVerify` is twice the largest signature and
    `CertificateRequest` is below a whole root store, as said above. They are constants in one file.
  The hostile boot has such a chain (the leaf and 10 500 entries of one byte; kind `many`) and a server that answers in the clear with a `Certificate` (`clear-certificate`): refused, nothing saved, the file as it was, the next fetch works. Host tests (`memory.rs`
  with an upper limit of 192 KiB above the start (384 KiB for the combined case) and a mutant for each limit in `scripts/mutate-tls.py`; `provider.rs` with counts of 0 to 10 500 certificates and sizes of every kind at, over and under the limit, cut into records of random
  sizes, one byte long ones among them, and noise). What was not run: a chain at the very limit of every dimension together, a real
  server's chain (one with more than 10 certificates, the leaf included, would be refused), the program running out of its budget (the design says that the shell sees the domain end).
- **Fuzz:** `tls_wire` (`fuzz/fuzz_targets/tls_wire.rs`): `Message::unpack` and `pack` agree on anything, `Refused` always says something plain, `JobRead::read` and
  `Job::write` agree; in the nightly list. 34 million runs in 60 s, nothing found by the fuzzer; a million made-up cases of the same checks run in `tlswire/tests/smoke.rs` on
  every host test run, and **that found one fault in T2's code**: a job whose name was not UTF-8 passed `JobRead::read` (the check of the characters ran on `name()`, which is
  empty for such a name) and read as an empty name. It could not be reached (the shell checks the name first, and the pool page is the shell's), and `tls` would have failed to
  connect to ``; now refused in `read`, with a test.
- **Constant time, as far as it shows.** `tls-host/tests/tests/timing.rs`: X25519 and P-256 key exchange with private keys of repeated `0x01` and `0x7e` bytes, 40 interleaved
  batches of 20, the fastest of each compared: ratio 1.001 and 0.990 on the Mac host; the test passes when a run lands in 0.8 to 1.25, repeated up to three times
  (a loaded machine makes a bad run, and one is not a finding). The same harness runs a **deliberately leaky control** (work for each set bit of the key) and must see it:
  ratio 6.06, required above 3. So: no dependence of the size of that control, in those two groups, on that machine. It does not show constant time: a few percent are under
  the noise of a shared machine, a leak of a cycle a bit is far under it, and it measures the host's build, not the guest's.
  `scripts/ct-scan.py` (with a `--self-test` on lines of both disassemblers: it first missed `divl`/`divq` and a space after the comma of an index) counts, per crypto crate in the x86-64
  program, the conditional jumps, the divisions and the indexed loads, and with `--detail` lists every division of the program. **There are 13 divisions in the program, none in a crate that
  handles a secret** (`curve25519_dalek`, `p256`, `primeorder`, `crypto_bigint`, `aes`, `chacha20`, `poly1305`, `sha2`, `polyval`: 0): 4 in `rsa::pow_mod_params_vartime_exp_bits`
  (the name says it: the public exponent of a *verification*; the program holds no RSA private key, and the values are the server's public key, signature and message), 2 in `nacre_rt`'s allocator
  (size classes), 4 in rustls' `write traffic`, 2 in `ExpectFinished` and 1 in a sort (lengths, counts and times). Each pair is the compiler's `divq` with a `divl` fast path for operands
  that fit 32 bits, so there are six or seven divisions, not 13. The x86 division takes a time that depends on its operands; none here has a secret operand. The counts of conditional jumps
  (`curve25519_dalek` 143 in 10 functions, `p256` 115 in 27, `crypto_bigint` 763) and of indexed loads (`aes` 402) are for looking at after a change: a count cannot tell whether a jump or an index is
  on a secret (they are mostly lengths and loop counters; the software AES is the fixsliced form, which has no table indexed by the key or the data, which I did not confirm in the disassembly),
  and inlining puts one crate's code in another's function. No baseline: nothing passes or fails. It was run on x86-64 only. Neither this nor the timing test is a proof; section 3.4's reasons for the choice stand.

**Total**: about 2 100 lines of code and 2 150 of tests and scripts of our own over T0 to T3, plus the vendored tree.

### Public sites (2026-12-29)

Until this date `fetch https://` had spoken only to our own test servers. `scripts/fetch-public-sites.py` (run by hand, **not
in CI**) boots `full` on QEMU's user network and fetches public addresses; the guest trusts its real list of authorities and
reads the host's clock. One run, from one network:

| Address | What the shell said | What the site sends (seen from the host with `openssl s_client`) |
|---|---|---|
| `example.com/` | fetched 577 bytes | ECDSA, SSL.com, 4 certificates, `Certificate` 3 688 bytes |
| `www.google.com/robots.txt` | fetched 12 526 bytes | Google Trust Services, 3, 3 790 |
| `www.google.com/` | refused: no `close_notify`, 90 401 bytes not kept | no length and no `close_notify`: nobody can tell whether it is whole |
| `letsencrypt.org/robots.txt` | fetched 14 bytes | Let's Encrypt, ECDSA P-256 leaf under P-384, 4, 3 648 |
| `github.com/robots.txt` | fetched 30 190 bytes | Let's Encrypt, 4, 3 416; no IPv6 address |
| `www.cloudflare.com/robots.txt` | fetched 1 099 bytes | Google Trust Services, 3, 2 568; head of 3 781 bytes |
| `aws.amazon.com/robots.txt` | fetched 13 929 bytes | Amazon, RSA 2048, 3, 3 941 |
| `www.microsoft.com/robots.txt` | fetched 6 351 bytes | Microsoft under DigiCert, RSA 4096, 3, 5 902; a CNAME chain |
| `en.wikipedia.org/robots.txt` | fetched 28 297 bytes | Let's Encrypt, 4, 4 140 |
| `www.kernel.org/finger_banner` | fetched 712 bytes | GlobalSign, RSA, 3, 4 966 |
| `www.rfc-editor.org/rfc/rfc2606.txt` | fetched 8 008 bytes | Google Trust Services, 3, 2 502; no length, ended with `close_notify` |
| `mozilla.org/` | status 301, points to `https://www.mozilla.org/` | a redirect |
| `nginx.org/robots.txt` | refused: this server does not speak TLS 1.3 | answers a TLS 1.3 offer with `protocol_version` |
| `expired`, `wrong.host`, `self-signed`, `untrusted-root` `.badssl.com` | each refused: this server does not speak TLS 1.3 | `handshake_failure` to a TLS 1.3 offer: **these say nothing about the certificate checks** |
| `example.com/`, `github.com/robots.txt` with `--rtc 2035-01-01T00:00:00` | refused: the certificate has expired (after the roots-age line) | the date check against real chains |

- **No handshake failed for a fault of ours**, and no limit was near. The nearest is the number of certificates: 4 of 10. The
  others: `Certificate` 5 902 of 65 535 bytes, `CertificateVerify` 264 of 2 048, `NewSessionTicket` 290 of 8 192,
  `ServerHello` 122 of 2 048, `EncryptedExtensions` 39 of 4 096, at most 4 messages of a flight (limit 32 in one record); no
  site asked for a client certificate (`CertificateRequest`, limit 8 KiB).
- **A page with no `Content-Length` from a server that does not send `close_notify` is refused**, although `curl` saves it.
  That is the rule of section 8 ("Truncation") and stays: the alternative is to take a cut file for a whole one.
- **What was changed.** The request said `User-Agent: nacre`, which names this system to every server: it is `fetch` now.
  The request is `GET`, `Host`, `User-Agent: fetch`, `Accept-Encoding: identity`, `Connection: close`; the ClientHello has
  the server name, ALPN `http/1.1` and nothing of the machine; the DHCP request (seen by the local network only) has the
  card's address and no name. A redirect to a path now says the whole address; one to `http` or to something that cannot be
  shown says that the file has moved, where before only the status was printed.
- **Since changed:** redirects are followed and long addresses taken (below); the `mozilla.org` row is of before. A second
  run for them, one address each, on the same day:

| Address | What the shell said | On the host |
|---|---|---|
| `mozilla.org/` | status 301, on to `www.mozilla.org`; fetched 48 533 bytes | |
| `github.com/jqlang/jq/releases/download/jq-1.7.1/sha256sum.txt` | status 302, on to `release-assets.githubusercontent.com`; fetched 2 129 bytes (the `Location` is 910 bytes) | the same SHA-256 as `curl -L` gets: `f1f692fe…8635da4` |
- **What this does not show:** real network cards or hardware; other networks (middleboxes, captive portals, a proxy that
  re-signs); IPv6, which the system does not have; a server that asks for P-256 (all of these took X25519; P-256 is covered
  by the host tests); a large file; other sites, or these on another day.

### Redirects as built (2026-12-29)

`fetch https://` follows 301, 302, 303, 307 and 308. A download of a release from github.com is a redirect to another
host whose signed address is 500 to 1 000 bytes; before this it could not be fetched.

- **Each hop is a fetch from the start** (`follow` and `fetch_secure`, `user/src/bin/shell/network.rs`): the name is looked
  up again, a grant for that one address and port is derived and revoked before the next, a new `tls` with a new budget
  checks the certificate for the new host name against the clock. No right is wider than for one fetch. One line is printed
  for each hop, with the new host (and port, if not 443) and nothing else of the address.
- **What is taken** (`Chain::follow`, `net/src/http.rs`, tested on the host): `https://...`; `//host/path`, which is `https`
  to that host; `/path`, at the same host and port. An address with a query and no path (`https://host?q`) gets the path `/`.
  A fragment is dropped. Refused, in words: `http` (never followed from
  `https`), any other scheme, `user@` or `user:password@`, an address relative to the path (`page`, `../page`, `?query`),
  anything with a byte that is not visible ASCII, a host or port that `parse_url` would not take, two `Location` headers,
  none, one over 2 048 bytes. So a `Location` cannot add a line to the next request (that request is the six lines it always
  is) and nothing of it but a checked host name reaches the terminal. A refusal at a later hop names the host and not the path.
- **Nothing else goes to the next host:** no cookie (none is kept), no `Referer`, nothing of the address before. The request
  is made from the new address alone.
- **How many and how long:** 5 redirects; the sixth is refused, and so is an address that was asked before (compared in one
  form: lower-case scheme and host, no default port). The 10 minutes of a fetch are now one limit for the whole chain,
  names, connections and handshakes included, beside each hop's own limits (15 s to connect, 20 s of silence). It is checked
  between steps and while `tls` runs: a name's lookup has its own 12 s and is not cut short, so a chain can end that much late.
- **The file** is begun by the first content of an answer of status 200, so no redirect makes or changes one; the name is the
  one typed.
- **Lengths:** `MAX_PATH` is 2 048 (was 256) and so is `MAX_LOCATION`. A presigned address of object storage is 500 to
  1 000 bytes, up to about 2 000 with a session token in it, and 2 048 is the length that old clients and servers have long
  taken; a longer one is refused and not cut. A header line that is looked at still has to be 256 bytes or less, but for
  `Location`. The job `tls` is handed takes a request of 2 560 bytes (was 1 024), still within its one page.
- **A typed address is not longer:** the shell's line is 256 bytes, so `fetch <url> <file>` takes a URL of at most 248 (with a
  file name of one byte). Longer addresses come only from a redirect.
- **Memory:** an answer's state is about 4.4 KB (a line of 2 112 and a `Location` of 2 048) and a request 2.4 KB, on the
  shell's first stack of 64 KiB; the address being followed is on the heap. The deepest the shell's stack was in the redirect boot, five hops and a 2 048-byte address among them: 19 424 bytes (measured once with a temporary line, `user::stack::used`; not checked by the boot).
- **A fetch that began with `http://` follows nothing**, as before: it is told an `https` address or a path of at most 200
  bytes, to type.
- **The local network:** once any address of the chain, the first one's included, was public, a later hop whose host
  **resolves** to an address that is not public is refused before there is a grant for it: "the site points into the local
  network; type that address yourself to fetch it". Not public: everything that is not a global unicast address (`NOT_PUBLIC`,
  `net/src/http.rs`: 10/8, 172.16/12, 192.168/16, 100.64/10, 127/8, 169.254/16, the test and benchmark blocks, multicast,
  reserved) and the subnet of the DHCP lease. A chain that was never outside goes where it says, and public to public on any
  port. The state is in `Chain`, and `Helper::start` takes only what `Chain::admit` gave. Covered by the host tests; no boot
  shows the refusal, as the emulated network has no public address to begin at.
- **Choice to know of:** the server chooses the next host and port. A public site can make this machine open a connection to
  any public address and port; a chain that began inside the local network can be sent anywhere.
- **Tests:** `net/tests/http.rs` (joining, hostile values, the count, the circle, the time limit, any bytes); the boot
  `x86-full-shell-tls-redirect` (the test server's modes `to`, `hops`, `expect`); `x86-full-shell-net` (an `http` answer
  that points to `https` is not followed). Not in a boot: the 10 minutes, and a name looked up at a hop (the boots have no
  name server; the public sites do).

## 14. Decisions for the owner

Approved on 2026-12-28 as recommended here. T4 is not part of that.

Recommended answers in the table at the top. In more words:

1. **Library and provider.** rustls 0.23.49 and our cut of `rustls-rustcrypto`, both vendored. The risk you take: the
   provider rests on the RustCrypto crates, of which I found an audit only for AES-GCM and ChaCha20-Poly1305 (NCC
   Group, 2020, on the crates of that time); the elliptic-curve, RSA and big-integer crates have none that I found,
   and `crypto-bigint` had a timing advisory in October. The alternatives that are better audited are C code and do
   not build here. If that risk is too large, the honest alternative is not to do `https` yet.
2. **A helper for each connection** (not inside the shell, `net` or one service).
3. **TLS 1.3 only.** Say yes or no to 1.2 after the first server that needs it; it is a flag and 58 KB.
4. **Stale roots:** a line at one year, no refusal. Or refuse at some age you name. A refusal makes an old image
   unable to fetch anything, and that is also a kind of safety.
5. **Clock:** refuse when none or too early, never skip. A `date` command now; SNTP not until a machine needs it.
   Do you want `date set` to exist at all (it lets the user move the clock, which also moves certificate checks)?
6. **Random:** refuse always; the default QEMU boots will therefore refuse `https`, and the `https` boots run on
   `-cpu max`. Say yes to that.
7. **Redirects:** reported and not followed; `https` target printed. Or follow `https` to `https` in T4. (Asked for and built on 2026-12-29.)
8. **Post-quantum:** no.
9. **Outside code:** in the tree, filtered and pruned, `cargo deny`, the checklist, a daily advisory check, no
   `cargo vet`. This is the first third-party code in a program; `ARCHITECTURE.md` 14 gets one sentence that names
   `tls` as the one place.
10. **Image and budget:** +0.5 to 0.8 MB of image, 512 pages of budget, image count 19 of 24.
11. **Stages T0 to T3 now.**

## 15. What I could not verify

- **Nothing ran on a target.** No QEMU boot, no real machine (the brief). The trial proved: it compiles, it links with
  our script, our loader accepts it, and the same source works on the host. Not proved: that it runs under our
  kernel, its stack depth there, its speed under emulation.
- **Constant time of the compiled code** on x86-64 and AArch64 (3.4).
- **Audits of the RustCrypto crates other than the AEADs'.** None found; not proof that none exists. The
  `curve25519-dalek` audit I recall (Quarkslab, 2019) I did not check.
- **Whether rustls and webpki are fuzzed continuously upstream** (OSS-Fuzz).
- **How many servers lack TLS 1.3, or lack P-256 key exchange.** RFC 8446 says they must have the latter.
- **A real server's chain** (size, heap). Only the local test PKI was used, by design.
- **P-384 chains, RSA-4096, an RSA root with an ECDSA leaf**: not run (the fork's P-384 code is built but untested here).
- **`embedded-tls` was read, not built.** Its dependency count is from its manifest.
- **The current size of the `full` image**; the effect is the program's own size.
- **AArch64 hard-float with `opt-level = "s"`** and the TLS 1.2 build on AArch64.
- **Licences** are the SPDX strings in the crates' metadata (cargo metadata), not each `LICENSE` file, except
  `webpki-roots`, whose licence I read. The number of 61 and 9 comes from `cargo tree` for `x86_64-unknown-none`;
  AArch64's tree is the same crates (not counted separately).
- **`cargo deny` and `cargo vet`** were not run. The RustSec check was made by reading the database's files for the
  names in the tree.
- **The owner's decision** named in the status line is taken as it was passed to me.

## 16. Sources

All read 2026-12-28.

- crates.io pages and version lists for `rustls` 0.23.49, `rustls-webpki` 0.103.17, `rustls-pki-types` 1.16.0,
  `webpki-roots` 1.0.12, `rustls-rustcrypto` 0.1.0-pre.0, `embedded-tls` 0.19.0, `graviola` 0.4.6, `ring` 0.17.14,
  and the RustCrypto crates of the trial; the crates' own sources from `static.crates.io`.
- RustSec advisory database, <https://github.com/rustsec/advisory-db>, the commit of 2026-12-28.
- Cure53, "Pentest report rustls", 2020, <https://cure53.de/pentest-report_rustls.pdf>; J. Birr-Pixton's summary,
  <https://jbp.io/2020/06/14/rustls-audit/>.
- NCC Group, "Public report: RustCrypto AES-GCM and ChaCha20+Poly1305 implementation review", February 2020,
  <https://www.nccgroup.com/research/public-report-rustcrypto-aesgcm-and-chacha20pluspoly1305-implementation-review/>.
- rustls README, <https://github.com/rustls/rustls> (TLS 1.2 and 1.3; post-quantum with the aws-lc-rs provider).
- RFC 8446 section 9.1, <https://www.rfc-editor.org/rfc/rfc8446>.
- `cpufeatures` 0.3.2 `src/x86.rs` and `src/aarch64.rs`; `aes` 0.9.4 and `polyval` 0.7.3 sources.
- In this tree: `docs/design-network.md`, `docs/design-shell-net.md`, `docs/entropy-and-time.md`,
  `docs/design-aslr.md`, `docs/design-one-kernel.md`, `kernel/build.rs`, `user/src/bin/shell/network.rs`,
  `user/src/net.rs`, `user/src/heap.rs`, `user/src/spawn.rs`.
