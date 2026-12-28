#!/usr/bin/env python3
"""Checks on the TLS client that no test of it can make (docs/design-tls.md 8, 9).

    python3 -I scripts/check-tls.py

1. There is no way to verify less: no word that names one (`dangerous`, `NoVerify`, ...) in
   `tls/` or `tls-host/`, no environment variable read in `tls/`.
2. The test roots reach test builds only: the feature `test-roots` and `test-provider` are declared in
   `tls/nacre-tls/Cargo.toml`, used by `cfg` in `tls/nacre-tls/src/`, and turned on by
   `tls-host/tests/Cargo.toml`; nowhere else; and `cargo tree -e features` of the `tls` program
   (`nacre-tls-link`, which becomes the program of T2) does not have it.
3. The known-answer files that go into an image are cases of the full files, line for line.
4. `tls-host/Cargo.lock` and `fuzz/Cargo.lock` have, for every crate of `tls/Cargo.lock`, the same version and
   checksum (the host tests and the fuzz targets test the code that is shipped, not a neighbour of it).
"""
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TLS = ROOT / "tls"
HOST = ROOT / "tls-host"

# Words that name a way to check less. A test that needs a wrong certificate makes one (the test
# server's PKI), it does not ask the client to accept it.
FORBIDDEN = [
    r"\bdangerous\b", r"\bdanger\b", r"NoVerif", r"NoCertificateVerification", r"with_custom_certificate_verifier",
    r"set_certificate_verifier", r"ALLOW_WEAK", r"\bskip_verif", r"\binsecure\b", r"accept_any", r"AcceptAny",
    r"verify_none", r"disable_verif", r"danger_", r"impl\s+[\w:<>' ]*ServerCertVerifier\s+for", r"ClientCertVerifier",
]
# Naming the trait of the verifier to call it (a test of the checks themselves does) is not a way to check
# less; the module it is in is called `danger`, so that one spelling is let through.
ALLOWED_TEXT = ["rustls::client::danger::ServerCertVerifier"]
# Reading the environment in the shipped crates would be a way to change what they do.
FORBIDDEN_SHIPPED = [r"std::env", r"\benv::var", r"option_env!", r"\benv!\("]

SKIP_DIRS = {"target", "vectors", "kat", ".cargo"}
TEXT = {".rs", ".toml", ".md", ".py", ".yml", ".txt"}


def files(base):
    for p in sorted(base.rglob("*")):
        if p.is_file() and not (set(p.relative_to(base).parts) & SKIP_DIRS) and p.suffix in TEXT:
            yield p


def lock_packages(path):
    out = {}
    for block in path.read_text().split("[[package]]")[1:]:
        name = re.search(r'^name = "([^"]+)"', block, re.M).group(1)
        version = re.search(r'^version = "([^"]+)"', block, re.M).group(1)
        checksum = re.search(r'^checksum = "([0-9a-f]{64})"', block, re.M)
        out[(name, version)] = checksum.group(1) if checksum else None
    return out


def main():
    problems = []
    # 1
    for base, extra in ((TLS, FORBIDDEN_SHIPPED), (HOST, []), (ROOT / "fuzz", [])):
        for p in files(base):
            if base.name == "fuzz" and not p.name.startswith("tls_"):
                continue  # the other targets are not the TLS client's
            text = p.read_text(errors="replace")
            for ok in ALLOWED_TEXT:
                text = text.replace(ok, " " * len(ok))
            for pat in FORBIDDEN + extra:
                for m in re.finditer(pat, text):
                    line = text.count("\n", 0, m.start()) + 1
                    problems.append(f"{p.relative_to(ROOT)}:{line}: `{m.group(0)}`: a way to check less, or to be changed from outside")
    # 2
    allowed = {"tls/nacre-tls/Cargo.toml", "tls-host/tests/Cargo.toml", "fuzz/Cargo.toml", "scripts/check-tls.py"}
    names = ("test-roots", "test-provider")
    for base in (TLS, HOST, ROOT / "fuzz", ROOT / "kernel", ROOT / "user", ROOT / ".github", ROOT / "scripts"):
        for p in files(base) if base.exists() else []:
            rel = p.relative_to(ROOT).as_posix()
            if any(n in p.read_text(errors="replace") for n in names):
                ok = (rel in allowed or (rel.startswith("tls/nacre-tls/src/") and p.suffix == ".rs") or p.suffix == ".md"
                      or (rel.startswith("fuzz/fuzz_targets/") and p.suffix == ".rs"))
                if not ok:
                    problems.append(f"{rel}: names a test feature (allowed: {sorted(allowed)}, and cfgs in tls/nacre-tls/src/)")
    for p in (TLS / "nacre-tls" / "src").glob("*.rs"):
        for i, line in enumerate(p.read_text().splitlines(), 1):
            if any(n in line for n in names) and not re.search(r'cfg\(feature = "test-(roots|provider)"\)|^\s*(//|///|//!)', line):
                problems.append(f"{p.relative_to(ROOT)}:{i}: a test feature outside a cfg or a comment")
    for m in (TLS / "nacre-tls-provider" / "Cargo.toml", TLS / "link" / "Cargo.toml", TLS / "Cargo.toml"):
        if any(n in m.read_text() for n in names):
            problems.append(f"{m.relative_to(ROOT)}: turns on or names a test feature")
    tree = subprocess.run(["cargo", "tree", "--locked", "-p", "nacre-tls-link", "-e", "features", "--target", "all"], cwd=TLS,
                          capture_output=True, text=True)
    if tree.returncode != 0:
        problems.append("cargo tree of the tls program failed: " + tree.stderr.strip()[-300:])
    elif any(n in tree.stdout for n in names):
        problems.append("the tls program is built with a test feature")
    # 3
    for emb in sorted((TLS / "nacre-tls-provider" / "kat").glob("*.kat")):
        full = TLS / "vectors" / emb.name
        if not full.exists():
            problems.append(f"{emb.name}: no full file in tls/vectors/")
            continue
        have = set(full.read_text().splitlines())
        cases = [l for l in emb.read_text().splitlines() if l and not l.startswith("#")]
        if not cases:
            problems.append(f"{emb.name}: no cases")
        for l in cases:
            if l not in have:
                problems.append(f"{emb.name}: a case that is not in tls/vectors/{emb.name}: {l[:60]}...")
                break
    # 4
    tls = lock_packages(TLS / "Cargo.lock")
    # Only what a build of tls/ compiles: the stubs are there for cargo to resolve, and are in no program.
    full = {tuple(l.split()[:2]) for l in (ROOT / "third_party" / "MANIFEST.txt").read_text().splitlines()
            if l and not l.startswith("#") and l.split()[3] == "full"}
    tls = {k: v for k, v in tls.items() if v is None or k in full}
    for other in (HOST, ROOT / "fuzz"):
        lock = lock_packages(other / "Cargo.lock")
        for (name, version), checksum in sorted(tls.items()):
            if checksum is None:
                continue  # a package of the workspace
            where = f"{other.relative_to(ROOT)}/Cargo.lock"
            if (name, version) not in lock:
                problems.append(f"{where} lacks {name} {version}, which tls/Cargo.lock has "
                                f"(`cargo update -p {name} --precise {version}` there)")
            elif lock[(name, version)] != checksum:
                problems.append(f"{name} {version}: another checksum in {where}")
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    print("check-tls: no way to check less; the test features only where allowed and not in the program; "
          "image vectors are cases of the full files; the host lock has the shipped crates")


if __name__ == "__main__":
    main()
