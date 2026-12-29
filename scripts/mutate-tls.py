#!/usr/bin/env python3
"""Mutation check of the TLS client's refusals (docs/design-tls.md 9): for each mutant, take one check
out of the code (or break it), run the host tests, and require that some test fails. A mutant that
survives is a refusal that nothing tests.

    python3 -I scripts/mutate-tls.py [--only NAME] [--list]  (a test that does not end is a kill, after 15 minutes)

The script builds the test server itself (`cargo build -p nacre-tls-test-server` in tls-host: without it every test fails and
every mutant would look killed), and runs the tests once with nothing changed, which must pass, before the first mutant (with
`--only` too). The files are restored whatever happens (and the script refuses to start if they are not as git has them).
"""
import argparse
import os
import re
import signal
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TLS = "tls/nacre-tls/src/"
PROV = "tls/nacre-tls-provider/src/"

# (name, file, old text, new text[, how many times `old` occurs]). `old` must occur exactly that often (once if
# not said), and all of them are replaced.
MUTANTS = [
    ("name-check-lost", TLS + "refusal.rs", "C::NotValidForName | C::NotValidForNameContext { .. } => Refusal::WrongName,",
     "C::NotValidForName | C::NotValidForNameContext { .. } => Refusal::BadCertificate,"),
    ("expiry-not-reported", TLS + "refusal.rs", "C::Expired | C::ExpiredContext { .. } => Refusal::Expired(now()),",
     "C::Expired | C::ExpiredContext { .. } => Refusal::BadCertificate,"),
    ("not-yet-valid-not-reported", TLS + "refusal.rs", "C::NotValidYet | C::NotValidYetContext { .. } => Refusal::NotYetValid(now()),",
     "C::NotValidYet | C::NotValidYetContext { .. } => Refusal::BadCertificate,"),
    ("unknown-issuer-not-reported", TLS + "refusal.rs", "C::UnknownIssuer => Refusal::UnknownIssuer,", "C::UnknownIssuer => Refusal::BadCertificate,"),
    ("wrong-usage-not-reported", TLS + "refusal.rs", "C::InvalidPurpose | C::InvalidPurposeContext { .. } => Refusal::WrongUsage,",
     "C::InvalidPurpose | C::InvalidPurposeContext { .. } => Refusal::BadCertificate,"),
    ("bad-signature-not-reported", TLS + "refusal.rs", "C::BadSignature => Refusal::BadSignature,", "C::BadSignature => Refusal::BadCertificate,"),
    ("chain-faults-not-reported", TLS + "refusal.rs", "C::Other(_) => Refusal::BadChain,", "C::Other(_) => Refusal::BadCertificate,"),
    ("downgrade-not-reported", TLS + "refusal.rs", "E::PeerIncompatible(_) => Refusal::NoTls13,", "E::PeerIncompatible(_) => Refusal::Protocol(String::new()),"),
    ("downgrade-alert-not-reported", TLS + "refusal.rs", "E::AlertReceived(AlertDescription::ProtocolVersion | AlertDescription::HandshakeFailure) => {\n                Refusal::NoTls13\n            }",
     "E::AlertReceived(AlertDescription::ProtocolVersion | AlertDescription::HandshakeFailure) => {\n                Refusal::Protocol(String::new())\n            }"),
    ("no-random-not-reported", TLS + "refusal.rs", "E::FailedToGetRandomBytes => Refusal::NoRandom,", "E::FailedToGetRandomBytes => Refusal::Io,"),
    ("oversized-record-not-reported", TLS + "refusal.rs", "E::PeerSentOversizedRecord | E::InvalidMessage(rustls::InvalidMessage::MessageTooLarge) => Refusal::TooLarge(Size::Record),",
     "E::PeerSentOversizedRecord => Refusal::TooLarge(Size::Record),"),
    ("clock-floor-lost", TLS + "clock.rs", "Some(now) if now < floor => Err(", "Some(now) if now < 0 => Err("),
    ("no-clock-accepted", TLS + "clock.rs", "None => Err(crate::Refusal::NoClock),", "None => Ok(1_900_000_000),"),
    ("clock-floor-lost-in-time-provider", TLS + "clock.rs", "        if now < self.floor {\n            return None;\n        }\n", ""),
    ("clock-off-by-a-day", TLS + "clock.rs", "core::time::Duration::from_secs(now)", "core::time::Duration::from_secs(now + 86_400 * 700)"),
    ("floor-is-only-2024", TLS + "clock.rs", "if ROOTS_PUBLISHED > EARLIEST { ROOTS_PUBLISHED } else { EARLIEST }", "EARLIEST"),
    ("truncation-taken-for-the-end", TLS + "driver.rs", "Ok(0) => return Err(if self.sent { Refusal::Truncated } else { Refusal::Closed }),",
     "Ok(0) => return if self.sent { Ok(Outcome { bytes: self.content }) } else { Err(Refusal::Closed) },"),
    ("content-limit-lost", TLS + "driver.rs", "if self.content > limits.content_bytes {", "if false && self.content > limits.content_bytes {"),
    ("handshake-size-limit-lost", TLS + "driver.rs", "if received > limits.handshake_bytes {", "if false && received > limits.handshake_bytes {"),
    ("total-time-limit-lost", TLS + "driver.rs", "if elapsed >= limits.total_ms {", "if false && elapsed >= limits.total_ms {"),
    ("handshake-time-limit-lost", TLS + "driver.rs", "if !self.established && elapsed >= limits.handshake_ms {", "if false && !self.established && elapsed >= limits.handshake_ms {"),
    ("silence-limit-lost", TLS + "driver.rs", "let mut wait = limits.silence_ms;", "let mut wait = limits.total_ms;"),
    ("request-size-limit-lost", TLS + "driver.rs", "if request.len() > limits.request_bytes {", "if false && request.len() > limits.request_bytes {"),
    ("clock-not-checked-before-sending", TLS + "driver.rs", "    config.check_clock()?;\n", ""),
    ("host-name-not-checked", TLS + "driver.rs", "let name = ServerName::try_from(host).map_err(|_| Refusal::Usage(\"not a host name\"))?.to_owned();",
     "let name = ServerName::try_from(host).unwrap_or(ServerName::try_from(\"good.test\").unwrap()).to_owned();"),
    ("shipped-roots-empty", TLS + "config.rs", "let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };", "let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS[..10].to_vec() };"),
    ("alpn-lost", TLS + "config.rs", "config.alpn_protocols = Vec::from([b\"http/1.1\".to_vec()]);", ""),
    # Without `std` rustls has no session store, so resumption is off whatever this line says: an equivalent
    # mutant in this build (it is kept so that a build with a store is noticed).
    ("resumption-on", TLS + "config.rs", "config.resumption = Resumption::disabled();", ""),
    ("weak-randomness-accepted", PROV + "lib.rs", "if (self.0)(dst) { Ok(()) } else { Err(NoEntropy) }", "{ let _ = (self.0)(dst); Ok(()) }"),
    ("ecdsa-accepts-anything", PROV + "verify/ecdsa.rs", "verifying_key.verify_prehash(digest, &signature).map_err(|_| InvalidSignature)", "{ let _ = verifying_key.verify_prehash(digest, &signature); Ok(()) }"),
    # The four faults a review put in by hand, which every test passed while only AES-128-GCM with X25519 was negotiated:
    ("chacha20-wrong-nonce", PROV + "aead/chacha20.rs", "cipher::Nonce::new(&self.1, seq)", "cipher::Nonce::new(&self.1, 0)", 2),
    ("aes256-built-on-aes128", PROV + "aead/gcm.rs", "gcm_tls13!(Tls13Aes256Gcm, Tls13CipherAes256Gcm, aes_gcm::Aes256Gcm, Aes256Gcm);",
     "gcm_tls13!(Tls13Aes256Gcm, Tls13CipherAes256Gcm, aes_gcm::Aes128Gcm, Aes256Gcm);"),
    ("p256-exchange-always-fails", PROV + "kx.rs", "let their_pub = p256_peer(peer)?;", "let their_pub = p256_peer(&[])?;"),
    ("hkdf-of-sha384-suite-uses-sha256", PROV + "lib.rs", "HkdfUsingHmac(hmac::SHA384)", "HkdfUsingHmac(hmac::SHA256)"),
    ("aes-gcm-record-limit-lost", PROV + "lib.rs", "const AES_GCM_LIMIT: u64 = 1 << 24;", "const AES_GCM_LIMIT: u64 = u64::MAX;"),
    ("p256-share-any-encoding", PROV + "kx.rs", "if peer.len() != 65 || peer.first() != Some(&4) {", "if false {"),
    ("known-answer-count-changed", PROV + "kat.rs", "cases: 16, accepted: 5, refused: 11", "cases: 16, accepted: 6, refused: 10"),
    # The end before the request, the size of a handshake message, the goodbye:
    ("close-before-the-request-is-success", TLS + "driver.rs", "return if self.sent { Ok(Step::Done(Outcome { bytes: self.content })) } else { Err(Refusal::Closed) };",
     "return Ok(Step::Done(Outcome { bytes: self.content }));"),
    ("data-before-the-request-is-taken", TLS + "driver.rs", "if !self.sent && !record.payload.is_empty() {", "if false && !self.sent && !record.payload.is_empty() {"),
    ("input-buffer-of-two-records", TLS + "limits.rs", "pub const INCOMING_BYTES: usize = 6 * (5 + 16_384 + 256);", "pub const INCOMING_BYTES: usize = 2 * (5 + 16_384 + 256);"),
    ("oversized-message-not-reported", TLS + "refusal.rs", "E::InvalidMessage(rustls::InvalidMessage::HandshakePayloadTooLarge) => Refusal::TooLarge(Size::Message),",
     "E::InvalidMessage(rustls::InvalidMessage::HandshakePayloadTooLarge) => Refusal::BadEncoding,"),
    ("no-goodbye", TLS + "driver.rs", "        d.farewell(&mut conn, &mut buf, io);\n", ""),
    ("goodbye-after-any-driver-refusal", TLS + "driver.rs", "        if !failed && !(self.established && self.used == 0 && !conn.wants_write()) {\n            return;\n        }\n",
     ""),
    ("goodbye-before-established", TLS + "driver.rs", "!(self.established && self.used == 0 && !conn.wants_write())", "!(self.used == 0 && !conn.wants_write())"),
    ("alert-after-queued-finished-lost", TLS + "driver.rs", "sent && !(failed && !conn.wants_write())", "sent && !failed"),
    ("alert-loop-never-stops", TLS + "driver.rs", "sent && !(failed && !conn.wants_write())", "sent"),
    ("no-close-notify", TLS + "driver.rs", "Ok(ConnectionState::WriteTraffic(mut st)) if !closed && !failed => {", "Ok(ConnectionState::WriteTraffic(mut st)) if false => {"),
    ("no-alert-after-a-refusal", TLS + "driver.rs", "                Ok(ConnectionState::EncodeTlsData(mut st)) => match st.encode(self.outgoing.get_mut(self.used..).unwrap_or_default()) {",
     "                Ok(ConnectionState::EncodeTlsData(mut st)) if false => match st.encode(self.outgoing.get_mut(self.used..).unwrap_or_default()) {"),
    ("progress-guard-lost", TLS + "driver.rs", "if idle > 8 {", "if false && idle > 8 {"),
    ("rsa-upper-check-lost", PROV + "verify/rsa.rs", "if !(MIN_BITS..=MAX_BITS).contains(&bits) {", "if bits < MIN_BITS {"),
    ("rsa-size-check-lost", PROV + "verify/rsa.rs", "if !(MIN_BITS..=MAX_BITS).contains(&bits) {", "if false && !(MIN_BITS..=MAX_BITS).contains(&bits) {"),
    ("x25519-zero-secret-accepted", PROV + "kx.rs", "if secret.as_bytes().iter().all(|b| *b == 0) {", "if false && secret.as_bytes().iter().all(|b| *b == 0) {"),
    # The limits on what rustls is given before it checks anything (the review of T3, S1): the decrypter's filter and the first record.
    ("clear-check-removed", TLS + "driver.rs", "    fn feed(&mut self, bytes: &[u8]) -> (usize, Option<Refusal>) {\n", "    fn feed(&mut self, bytes: &[u8]) -> (usize, Option<Refusal>) {\n        if true {\n            return (bytes.len(), None);\n        }\n"),
    ("clear-first-record-only", TLS + "driver.rs", "    fn next_record(&mut self) {\n        self.head_have = 0;", "    fn next_record(&mut self) {\n        self.head_have = 5;\n        self.kind = 0;\n        self.left = usize::MAX;"),
    ("clear-type-unchecked", TLS + "driver.rs", "if b != 2 {", "if false {"),
    ("clear-size-unlimited", TLS + "driver.rs", "if self.hs_len + 4 > SERVER_HELLO_MOST {", "if false {"),
    ("clear-count-unlimited", TLS + "driver.rs", "if self.messages > CLEAR_MESSAGES_MOST {", "if false {"),
    ("clear-record-not-cut", TLS + "driver.rs", "let held = self.clear.in_record;", "let held = 0;"),
    ("clear-large-record-exempt", TLS + "driver.rs", "return (at, Some(Refusal::TooLarge(Size::Record)));", "self.kind = 0;"),
    ("certificate-empty-message-allowed", PROV + "aead/chain.rs", "if self.left == 0 {\n                        return Err(Violation::Empty);", "if false {\n                        return Err(Violation::Empty);"),
    ("record-messages-unlimited", PROV + "aead/chain.rs", "if messages > RECORD_MESSAGES_MOST {", "if false {"),
    ("certificate-count-unlimited", PROV + "aead/chain.rs", "if self.certificates > MOST {", "if false {"),
    ("certificate-extensions-count-unlimited", PROV + "aead/chain.rs", "if self.ext_count > EXTENSIONS_MOST {", "if false {"),
    ("certificate-extensions-bytes-unlimited", PROV + "aead/chain.rs", "if n > EXTENSIONS_BYTES_MOST {", "if false {"),
    ("request-size-unlimited", PROV + "aead/chain.rs", "13 => REQUEST_MOST,", "13 => CERTIFICATE_MOST,"),
    ("encrypted-extensions-size-unlimited", PROV + "aead/chain.rs", "8 => ENCRYPTED_MOST,", "8 => CERTIFICATE_MOST,"),
    ("verify-size-unlimited", PROV + "aead/chain.rs", "15 => VERIFY_MOST,", "15 => CERTIFICATE_MOST,"),
    ("finished-size-unlimited", PROV + "aead/chain.rs", "20 => FINISHED_MOST,", "20 => CERTIFICATE_MOST,"),
    ("ticket-size-unlimited", PROV + "aead/chain.rs", "4 => TICKET_MOST,", "4 => CERTIFICATE_MOST,"),
    ("key-update-size-unlimited", PROV + "aead/chain.rs", "24 => KEY_UPDATE_MOST,", "24 => CERTIFICATE_MOST,"),
    ("other-size-unlimited", PROV + "aead/chain.rs", "_ => OTHER_MOST,", "_ => CERTIFICATE_MOST,"),
    ("too-big-not-mapped", TLS + "refusal.rs", "E::General(what) if what == nacre_tls_provider::aead::chain::TOO_BIG => Refusal::TooLarge(Size::Message),", ""),
]


# Mutants no test can kill, because the changed code does the same as the original; each says why. The script
# exits 0 when these and no others survive, and fails if one of them is killed (then it is no longer equivalent).
EXPECTED_SURVIVORS = {
    # Without `std` rustls has no session store, so resumption is off whatever this line says.
    "resumption-on": "no session store in a no_std rustls",
    # The `rsa` crate refuses a modulus above 8192 bits when it reads the key; the check here repeats it (CUT.md).
    "rsa-upper-check-lost": "the rsa crate has the same upper limit",
    # A safety net for a state a newer rustls might add; with this rustls no input reaches it, and the fuzz target
    # `tls_session` asserts that no connection ever ends in it.
    "progress-guard-lost": "unreachable with this rustls (fuzz: tls_session)",
}


def run(cmd, cwd, timeout=None):
    """Like subprocess.run, with the whole process group killed at the timeout (the tests start a
    server of their own)."""
    p = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True)
    try:
        out, _ = p.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)
        out, _ = p.communicate()
        return subprocess.CompletedProcess(cmd, 124, out + "\nTIMED OUT\n", "")
    return subprocess.CompletedProcess(cmd, p.returncode, out, "")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--only")
    ap.add_argument("--list", action="store_true")
    a = ap.parse_args()
    if a.list:
        for m in MUTANTS:
            print(m[0])
        return
    dirty = run(["git", "status", "--porcelain", "--", TLS, PROV], ROOT).stdout.strip()
    if dirty:
        sys.exit("the sources are not as git has them (commit or revert first):\n" + dirty)
    # Every text to change is where it was said to be, before the first (slow) run.
    for name, rel, old, _new, *count in MUTANTS:
        n = (ROOT / rel).read_text().count(old)
        if n != (count[0] if count else 1):
            sys.exit(f"{name}: the text to change occurs {n} times in {rel}, not {count[0] if count else 1}")
    build = run(["cargo", "build", "--locked", "-p", "nacre-tls-test-server"], ROOT / "tls-host", timeout=900)
    if build.returncode != 0:
        sys.exit("the test server did not build:\n" + build.stdout[-800:])
    base = run(["cargo", "test", "--locked", "-p", "nacre-tls-host-tests", "--no-fail-fast"], ROOT / "tls-host", timeout=900)
    if base.returncode != 0 or re.search(r"^test \S+ \.\.\. FAILED", base.stdout, re.M):
        sys.exit("the tests do not pass with nothing changed, so a failure would say nothing about a mutant:\n" + base.stdout[-1200:])
    print("the tests pass with nothing changed", flush=True)
    survivors = []
    for name, rel, old, new, *count in MUTANTS:
        if a.only and a.only != name:
            continue
        path = ROOT / rel
        text = path.read_text()
        times = count[0] if count else 1
        if text.count(old) != times:
            sys.exit(f"{name}: the text to change occurs {text.count(old)} times in {rel}, not {times}")
        path.write_text(text.replace(old, new))
        try:
            r = run(["cargo", "test", "--locked", "-p", "nacre-tls-host-tests", "--no-fail-fast"], ROOT / "tls-host", timeout=900)
        finally:
            path.write_text(text)
        out = r.stdout + r.stderr
        if "could not compile" in out:
            print(f"{name}: DID NOT COMPILE\n{out[-800:]}")
            survivors.append(name)
            continue
        failed = sorted(set(re.findall(r"^test (\S+) \.\.\. FAILED", out, re.M)))
        if "TIMED OUT" in out:
            print(f"killed   {name}: the tests did not end (timed out)", flush=True)
        elif r.returncode != 0 and failed:
            print(f"killed   {name}: {', '.join(failed[:3])}{' ...' if len(failed) > 3 else ''}", flush=True)
        else:
            print(f"SURVIVED {name}", flush=True)
            survivors.append(name)
    expected = [m for m in EXPECTED_SURVIVORS if not a.only or m == a.only]
    unexpected = [s for s in survivors if s not in EXPECTED_SURVIVORS]
    killed_equivalent = [e for e in expected if e not in survivors]
    print(f"{len(survivors)} survived: " + (", ".join(survivors) or "none"))
    if unexpected:
        print("NOT EXPECTED to survive: " + ", ".join(unexpected))
    if killed_equivalent:
        print("EXPECTED to survive and did not (it is no longer an equivalent mutant: take it off EXPECTED_SURVIVORS): " + ", ".join(killed_equivalent))
    sys.exit(1 if unexpected or killed_equivalent else 0)


if __name__ == "__main__":
    main()
