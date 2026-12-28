# What was cut from rustls-rustcrypto, and what was changed

`nacre-tls-provider` is `rustls-rustcrypto` 0.1.0-pre.0 (RustCrypto Developers, MIT OR
Apache-2.0; crates.io archive SHA-256 `c2856ab1…7daa`), cut down to what a TLS 1.3 *client* that
verifies certificates needs. The first commit of this directory (`tls: rustls-rustcrypto 0.1.0-pre.0 as
upstream has it`) is the crate as the archive has it; the second is the cut. `git diff <first>
<second> -- tls/nacre-tls-provider` is the whole difference and is meant to be read:
the deletions are whole files, and what is left of each file keeps upstream's names and order.

## Cut, and why

| Upstream | Now | Why |
| --- | --- | --- |
| `src/sign.rs`, `src/sign/*` (private keys: ECDSA, RSA, Ed25519 signing; the key provider) | gone; `NoKeys` (`KeyProvider` that always fails) | A client without client certificates signs nothing. The less secret-key code, the less can be wrong in it. |
| `src/verify/eddsa.rs`, Ed25519 | gone | Not offered by a TLS 1.3 server we care about; every algorithm we do not need is code we would have to test and keep. |
| `src/quic.rs` | gone | No QUIC. |
| TLS 1.2 suites and the whole of the 1.2-only code in `aead/*`, `kx` | gone | TLS 1.3 only (design 3). A client that cannot speak 1.2 cannot be downgraded to it. |
| secp384r1 key exchange | gone | X25519 and secp256r1 are enough (design 3). |
| `src/misc.rs` (`paste`-based macros) and the `paste` crate | gone; the macros are written out | `paste` is unmaintained (RUSTSEC-2024-0436). The generic `Alg<D>` types in `hash.rs` and `hmac.rs` and the explicit names in `aead/gcm.rs` and `verify/*` say what the macros made. |
| `tests/`, `tests-external/`, `examples-external/`, `validation/` | gone | They need `std`, the network, or private keys. Ours are in `tls-host/` and the known-answer files. |
| the features `std`, `alloc`, `tls12`, `logging`, `zeroize` of `Cargo.toml` and every `cfg` on them | gone | `no_std` with `alloc`, always; wiping is always on (below). A feature is a switch, and the workspace has none here. |
| `getrandom` (`SysRng`) as the source of random numbers, and the `getrandom` dependency | gone (`deny.toml` bans it) | Upstream asks the OS and, in the key exchange, `unwrap`s a failure (a panic). Entropy comes through one function the program gives (`Fill`), below. |

## Changed, and why

- **Entropy** (`lib.rs`, `kx.rs`). Upstream asks `getrandom::SysRng` and, in the key exchange, panics when it fails. Here `provider(fill: Fill)` takes one function, `fn(&mut [u8]) -> bool`; a `false` becomes
  an error (`NoEntropy`, then rustls' `FailedToGetRandomBytes`, which `nacre-tls` turns into
  `Refusal::NoRandom` **before a byte is sent**). Nothing is ever filled with something weaker. The statics
  rustls wants (`&'static dyn SecureRandom`) are made with `Box::leak`, once per `provider()` call, so
  there is no global to set and no `unsafe`; the program makes one provider.
- **X25519 all-zero shared secret** (`kx.rs`): refused (RFC 7748 §6.1 says to). Upstream accepts it.
- **AES-GCM** (`aead/gcm.rs`): upstream's `extract_keys` for AES-128-GCM returns the AES-256 variant
  (`extract_keys` is for secret extraction, which `nacre-tls` turns off, so this was not on our path; found while
  writing the macros out). `confidentiality_limit` of AES-GCM is `1 << 24` records (RFC 8446 §5.5), where upstream has
  `u64::MAX`, so that rustls updates the keys before the limit.
- **No panics** (`aead.rs`, `hmac.rs`, `verify/*`): the places where upstream calls `unreachable!` or `unwrap`
  on a path data can reach (`DecryptBufferAdapter::extend_from_slice`, key construction) return an error instead; the one `unwrap` left (an HMAC key of any
  length) cannot fail and says so. The crate warns on `unwrap`, `expect`, `panic` and indexing, and
  `#![forbid(unsafe_code)]`.
- **RSA** (`verify/rsa.rs`): a public key must have a modulus of 2048 to 8192 bits. The `rsa` crate itself
  takes only 1024 to 8192 bits when it reads a key, so the lower bound (2048, what `ring` takes and CAs
  issue) is ours and the upper bound is the crate's as well; ours repeats it, and no test can tell the two
  apart (`scripts/mutate-tls.py` lists the mutant that takes ours out as one that survives, on purpose).
  Upstream checks nothing of its own.
- **P-256 key shares** (`kx.rs`): only an uncompressed point (65 bytes starting 0x04, RFC 8446 4.2.8.2);
  upstream took any SEC1 encoding.
- **Added**: `kat.rs` and `kat/`, the known-answer tests (below); the `compile_error!` for a bare-target
  build without the portable-backend cfgs (`docs/third-party.md`); the `zeroize` features of the crates
  below (upstream has only X25519's).

## Secrets, and what is wiped

- rustls wipes what it holds (traffic secrets, AEAD keys, the transcript hash inputs) with its own `zeroize` use.
- The provider's keys: `x25519-dalek`'s `StaticSecret` and the ephemeral P-256 secret wipe on drop (as
  upstream; for X25519 the `zeroize` feature is on, as in upstream's default). We also turn on
  `zeroize` for `aes-gcm`, `chacha20poly1305` and `hmac`, which upstream does not: the cipher key
  schedules and the HMAC keys are then wiped when they are dropped, to the extent those crates do it.
  **Not claimed**: that no copy of a secret is left on the stack or in a register by the optimiser, or in
  `Clone`d HMAC contexts (`sign_concat` clones the keyed context; the clones are wiped only when the crate
  wipes them). Nothing here is tested for wiping (there is no way to test it that is not
  a test of the optimiser).

## Which operations on secrets are not constant time

Said plainly, because the test for it (`scripts/third-party.py build-check`) is that no vector code is in the
program, which is not the same thing:

- On a bare target `cpufeatures` finds no CPU features, so every primitive runs its portable
  (`soft`, `serial`) code, forced by cfgs. The portable AES (`aes_backend = "soft"`) is a fixsliced,
  table-free implementation, constant time by design; ChaCha20, Poly1305, GHASH (`polyval_backend = "soft"`)
  and SHA-2 have no secret-dependent branches or table lookups by design.
- **X25519 and ECDH on P-256** rely on the constant-time design of `curve25519-dalek` (`serial` backend) and
  `crypto-bigint` / `primeorder`. We have **not** inspected the machine code for secret-dependent
  branches or variable-time instructions (division, for instance on cores where it is data dependent),
  and no timing test was run. `crypto-bigint` had a variable-time defect (RUSTSEC-2026-0387) fixed
  in 0.7.12; the tree has the fixed version (`cargo deny` says so), and nobody has
  looked at the generated code to confirm.
- **RSA, ECDSA and every signature check** are on public data (a certificate's key and signature); they are
  variable time and may be. Our client holds no private signing key.
- **The comparison of the Finished MAC** and of AEAD tags is rustls's and the AEAD crates' (constant-time
  comparison).
- `u128` arithmetic on aarch64 and x86-64 and 64-bit multiplication are assumed constant time on the CPUs
  the images run on. That is an assumption about the CPUs.

## Known answers

`kat.rs` runs published vectors for each primitive (`known_answers::run_embedded()` for the selection that
is in every image; `run(name, text)` for a whole file, as the host tests do): FIPS 180 examples for SHA-2;
Wycheproof (Apache-2.0, C2SP/wycheproof, `testvectors_v1`) for HMAC, HKDF, AES-GCM, ChaCha20-Poly1305, X25519,
ECDH P-256, ECDSA P-256/P-384, RSA PKCS#1 v1.5 and PSS, **with its invalid cases**, which must be refused (a
case that should be refused and is accepted fails the test); RFC 8448 §3 for the key exchange, the key
schedule and the opening of a real record. `scripts/make-vectors.py` makes the files from the published
sources; the headers of the files say where each came from and under what licence.

**What is skipped, and what has no published case.** Every file has fixed counts of cases accepted, refused and
skipped (`EMBEDDED` in `kat.rs` for the images, `COUNTS` in `tls-host/tests/tests/known_answers.rs` for the whole
files), so a case that moves from one to another is a failure. Skipped are only the cases the provider does not
offer: an AES-GCM nonce that is not 12 bytes (113 valid and 6 invalid cases of the full file) or a 192-bit key (64),
a ChaCha20-Poly1305 nonce that is not 12 bytes (9, all invalid), and the one PKCS#1 case in each RSA file that
Wycheproof marks "acceptable" (a NULL missing in the algorithm identifier). X25519 shares of low order, which
Wycheproof calls acceptable, are run: the secret each has is all zero, and the provider refuses it (RFC 8446
7.4.2), which counts as refused. P-256 shares that are not 65 bytes starting 0x04 (compressed points are among
Wycheproof's valid cases) are refused as RFC 8446 4.2.8.2 says, and counted as refused.

Signature algorithms with **no published case** in the Wycheproof revision used (`cb2308fa`): `ECDSA_P256_SHA384`
(it has secp256r1 with SHA-256, SHA-512 and SHA-3, and secp384r1 with SHA-256 and SHA-384, but no P-256 with
SHA-384). That algorithm is run only in handshakes, and only if a certificate chain uses it (the host tests'
chains do not: rcgen signs P-256 keys with SHA-256). `RSA_PKCS1_SHA512` and `RSA_PSS_SHA512` have cases
(`rsa_signature_2048_sha512_test`, `rsa_pss_4096_sha512_mgf1_64_test`) and are run; the PSS set is the only one with
SHA-512 and MGF1 of SHA-512 with a salt of the length of the hash, which is what `RSA_PSS_SHA512` verifies.
