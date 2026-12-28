#!/usr/bin/env python3
"""Mutation check of the TLS client's refusals (docs/design-tls.md 9): for each mutant, take one check
out of the code (or break it), run the host tests, and require that some test fails. A mutant that
survives is a refusal that nothing tests.

    python3 -I scripts/mutate-tls.py [--only NAME] [--list]  (a test that does not end is a kill, after 15 minutes)

Needs the test server built (`cd tls-host && cargo build -p nacre-tls-test-server`). The files are
restored whatever happens (and the script refuses to start if they are not as git has them).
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

# (name, file, old text, new text). `old` must occur exactly once.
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
    ("truncation-taken-for-the-end", TLS + "driver.rs", "Ok(0) => return Err(if sent { Refusal::Truncated } else { Refusal::Closed }),",
     "Ok(0) => return if sent { Ok(Outcome { bytes: content }) } else { Err(Refusal::Closed) },"),
    ("content-limit-lost", TLS + "driver.rs", "if content > limits.content_bytes {", "if false && content > limits.content_bytes {"),
    ("handshake-size-limit-lost", TLS + "driver.rs", "if received > limits.handshake_bytes {", "if false && received > limits.handshake_bytes {"),
    ("total-time-limit-lost", TLS + "driver.rs", "if elapsed >= limits.total_ms {", "if false && elapsed >= limits.total_ms {"),
    ("handshake-time-limit-lost", TLS + "driver.rs", "if !established && elapsed >= limits.handshake_ms {", "if false && !established && elapsed >= limits.handshake_ms {"),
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
    ("rsa-size-check-lost", PROV + "verify/rsa.rs", "if !(MIN_BITS..=MAX_BITS).contains(&bits) {", "if false && !(MIN_BITS..=MAX_BITS).contains(&bits) {"),
    ("x25519-zero-secret-accepted", PROV + "kx.rs", "if secret.as_bytes().iter().all(|b| *b == 0) {", "if false && secret.as_bytes().iter().all(|b| *b == 0) {"),
]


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
    survivors = []
    for name, rel, old, new in MUTANTS:
        if a.only and a.only != name:
            continue
        path = ROOT / rel
        text = path.read_text()
        if text.count(old) != 1:
            sys.exit(f"{name}: the text to change occurs {text.count(old)} times in {rel}")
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
    print(f"{len(survivors)} survived" + (": " + ", ".join(survivors) if survivors else ""))
    sys.exit(1 if survivors else 0)


if __name__ == "__main__":
    main()
