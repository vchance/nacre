#!/usr/bin/env python3
"""Checks on the TLS client that no test of it can make (docs/design-tls.md 8, 9).

    python3 -I scripts/check-tls.py [--program PACKAGE] [--manifest-dir DIR] [--source FILE] [--target TRIPLE] [--crate NAME]

The program that is checked is a parameter (the default is the real one): PACKAGE of the workspace
in DIR (default `nacre-tls-program` in `tls/`), SOURCE its file the probe of check 2 is added to (default
`tls/program/src/main.rs`), built for TRIPLE, and naming the library as CRATE.

1. There is no way to verify less: no word that names one (`dangerous`, `NoVerify`, ...) in
   `tls/` or `tls-host/`, no environment variable read in `tls/`.
2. The test roots reach test builds only: the feature `test-roots` and `test-provider` are declared in
   `tls/nacre-tls/Cargo.toml`, used by `cfg` in `tls/nacre-tls/src/`, and turned on by
   `tls-host/tests/Cargo.toml`; nowhere else; `cargo tree -e features` of the `tls` program
   (`nacre-tls-program`: its own feature `test-image`, which `kernel/build.rs` turns on for the test kernel only, is the one way in and is off by default) does not have it; and a call to each function
   named `with_test_*` does not compile in the program's build: the check appends the calls to the program's
   source in a temporary copy of the workspace (the repository is not changed), runs one `cargo check` there, and wants an error E0599 (no function or associated item named it) for each
   and no other error (so a function that is there without its `cfg` is found, which a look at the features is not).
   The public functions of `impl Config` that have no cfg are also compared with a fixed list (CONFIG_PUBLIC): a new
   constructor, whatever its name, fails the check until it is looked at.
3. The known-answer files that go into an image are cases of the full files, line for line.
4. `tls-host/Cargo.lock` and `fuzz/Cargo.lock` have, for every crate of `tls/Cargo.lock`, the same version and
   checksum (the host tests and the fuzz targets test the code that is shipped, not a neighbour of it).
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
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


# The public functions of `impl Config` that every build has. A new one is a new way to make a Config: it must be looked at
# (and added here) before it can be shipped; one that is only for tests has a cfg and a name `with_test_*`.
CONFIG_PUBLIC = {"new", "trust_anchors", "check_clock", "for_key_establishment"}


def config_public_functions():
    """The names of the `pub fn`s of the `impl Config` blocks of tls/nacre-tls/src that have no cfg, and those that have one."""
    ungated, gated = set(), set()
    for p in sorted((TLS / "nacre-tls" / "src").glob("*.rs")):
        lines = p.read_text().splitlines()
        inside = False
        for i, line in enumerate(lines):
            if re.match(r"impl(<[^>]*>)?\s+Config\s*(<[^>]*>)?\s*\{", line):
                inside = True
            elif inside and line.startswith("}"):
                inside = False
            elif inside:
                m = re.match(r"    pub(?:\s+const)?(?:\s+unsafe)?\s+fn\s+(\w+)", line)
                if m:
                    j, cfg = i - 1, False
                    while j >= 0 and re.match(r"\s*(#\[|///|//)|\s+[\w\"(),.=:]*\)?\]?\s*$", lines[j]) and lines[j].strip():
                        cfg = cfg or "cfg(" in lines[j]
                        j -= 1
                    (gated if cfg else ungated).add(m.group(1))
    return ungated, gated


def probe(program, manifest_dir, source, target, crate, problems):
    """The public constructors of Config are the known ones; a call to each `with_test_*` must not compile in the program's build.

    The probe is added to a copy of the workspace in a temporary folder, so that nothing of the repository is changed
    (a run that is killed leaves nothing behind)."""
    ungated, gated = config_public_functions()
    if ungated != CONFIG_PUBLIC:
        problems.append(f"the public functions of `impl Config` without a cfg are {sorted(ungated)}, not {sorted(CONFIG_PUBLIC)}: "
                        "a new way to make a Config (or one that lost its cfg) must be looked at, then listed in CONFIG_PUBLIC of scripts/check-tls.py")
    names = sorted({m for p in (TLS / "nacre-tls" / "src").glob("*.rs") for m in re.findall(r"pub fn (with_test_\w+)", p.read_text())})
    if not names:
        problems.append("no function named with_test_* found in tls/nacre-tls/src: the probe has nothing to call (renamed?)")
        return
    check = ["cargo", "check", "--locked", "-p", program, "--target", target, "--message-format", "short",
             "--color", "never"]  # GitHub sets CARGO_TERM_COLOR=always, and colour codes would hide the errors looked for
    with tempfile.TemporaryDirectory(prefix="check-tls-") as tmp:
        tmp = Path(tmp)
        # What the workspace reads from outside itself (`../third_party`) is linked, the rest is copied.
        rel = manifest_dir.relative_to(ROOT)
        (tmp / "third_party").symlink_to(ROOT / "third_party")
        # The program also uses crates of the main workspace by path (`../user`, `../net`, ...): linked, the same way.
        for other in ROOT.iterdir():
            if other.is_dir() and not other.name.startswith(".") and other.name not in ("tls", "target", "third_party", "fuzz", "tls-host"):
                (tmp / other.name).symlink_to(other)
        copy = tmp / rel
        shutil.copytree(manifest_dir, copy, ignore=shutil.ignore_patterns("target"), symlinks=True)
        env = dict(os.environ, CARGO_TARGET_DIR=str(tmp / "target"))
        base = subprocess.run(check, cwd=copy, capture_output=True, text=True, env=env)
        if base.returncode != 0:
            problems.append(f"cargo check of {program} failed before the probe: " + (base.stdout + base.stderr).strip()[-400:])
            return
        src = copy / source.relative_to(manifest_dir)
        calls = "\n".join(f"#[allow(dead_code)]\nfn __probe_{n}() {{ let _ = {crate}::Config::{n}((), (), ()); }}" for n in names)
        src.write_bytes(src.read_bytes() + b"\n" + calls.encode() + b"\n")
        r = subprocess.run(check, cwd=copy, capture_output=True, text=True, env=env)
    out = r.stdout + r.stderr
    errors = [l for l in out.splitlines() if re.search(r"\berror(\[E\d+\])?:", l) and "could not compile" not in l and "aborting" not in l]
    if r.returncode == 0:
        problems.append(f"a call to {', '.join(names)} compiles in the build of {program}: a test function is in the program")
    for n in names:
        if not any("E0599" in l and f"named `{n}`" in l for l in errors):
            problems.append(f"the call to {n} did not fail because the function is missing from the build of {program}: {errors[:3]}")
    others = [l for l in errors if "E0599" not in l]
    if others:
        problems.append("the probe failed for another reason than a missing function: " + "; ".join(others[:3]))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--program", default="nacre-tls-program")
    ap.add_argument("--manifest-dir", default="tls")
    ap.add_argument("--source", default="tls/program/src/main.rs")
    ap.add_argument("--target", default="x86_64-unknown-none")
    ap.add_argument("--crate", default="nacre_tls")
    args = ap.parse_args()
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
    # `tls/program/Cargo.toml` names `test-roots` once, under its feature `test-image`; the program's source is looked at below.
    allowed = {"tls/nacre-tls/Cargo.toml", "tls-host/tests/Cargo.toml", "fuzz/Cargo.toml", "scripts/check-tls.py", "tls/program/Cargo.toml", "tls/time/Cargo.toml"}
    names = ("test-roots", "test-provider")
    for base in (TLS, HOST, ROOT / "fuzz", ROOT / "kernel", ROOT / "user", ROOT / ".github", ROOT / "scripts",
                 # What the `tls` program is made of besides `tls/`:
                 ROOT / "rt", ROOT / "net", ROOT / "tlswire", ROOT / "sha256", ROOT / "ring", ROOT / "abi", ROOT / "loader", ROOT / "timerule"):
        for p in files(base) if base.exists() else []:
            rel = p.relative_to(ROOT).as_posix()
            if any(n in p.read_text(errors="replace") for n in names):
                ok = (rel in allowed or (rel.startswith("tls/nacre-tls/src/") and p.suffix == ".rs") or p.suffix == ".md"
                      or (rel.startswith("fuzz/fuzz_targets/") and p.suffix == ".rs") or rel == "fuzz/tls_support.rs")
                if not ok:
                    problems.append(f"{rel}: names a test feature (allowed: {sorted(allowed)}, and cfgs in tls/nacre-tls/src/)")
    for p in (TLS / "nacre-tls" / "src").glob("*.rs"):
        for i, line in enumerate(p.read_text().splitlines(), 1):
            if any(n in line for n in names) and not re.search(r'cfg\(feature = "test-(roots|provider)"\)|^\s*(//|///|//!)', line):
                problems.append(f"{p.relative_to(ROOT)}:{i}: a test feature outside a cfg or a comment")
    for m in (TLS / "nacre-tls-provider" / "Cargo.toml", TLS / "Cargo.toml"):
        if any(n in m.read_text() for n in names):
            problems.append(f"{m.relative_to(ROOT)}: turns on or names a test feature")
    # The program: `test-roots` is named in its manifest under `test-image` and nowhere else, and its source uses the test authority
    # only in items with `cfg(feature = "test-image")`.
    manifest = (TLS / "program" / "Cargo.toml").read_text()
    for line in manifest.splitlines():
        if "test-roots" in line and not re.match(r'\s*test-image\s*=\s*\["nacre-tls/test-roots"\]\s*$', line):
            problems.append(f"tls/program/Cargo.toml: `{line.strip()}`: the test roots are named outside the feature `test-image`")
    if re.search(r"^\s*default\s*=.*test-image", manifest, re.M):
        problems.append("tls/program/Cargo.toml: `test-image` is a default feature")
    source = (TLS / "program" / "src" / "main.rs").read_text().splitlines()
    for i, line in enumerate(source):
        if re.search(r"with_test_|TEST_ROOT|test-root\.der", line) and not line.lstrip().startswith("//"):
            gated = any('cfg(feature = "test-image")' in l or 'cfg(not(feature = "test-image"))' in l for l in source[max(0, i - 6):i + 1])
            if not gated:
                problems.append(f"tls/program/src/main.rs:{i + 1}: a use of the test authority outside a cfg of `test-image`")
    manifest_dir = ROOT / args.manifest_dir
    tree = subprocess.run(["cargo", "tree", "--locked", "-p", args.program, "-e", "features", "--target", "all"], cwd=manifest_dir,
                          capture_output=True, text=True)
    if tree.returncode != 0:
        problems.append("cargo tree of the tls program failed: " + tree.stderr.strip()[-300:])
    elif any(n in tree.stdout for n in names):
        problems.append("the tls program is built with a test feature")
    probe(args.program, manifest_dir, ROOT / args.source, args.target, args.crate, problems)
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
    # (The tree also holds what `wasm/` builds, which MANIFEST.txt does not tell apart: ask what a build of tls/ needs.)
    import importlib.util
    spec = importlib.util.spec_from_file_location("third_party_script", ROOT / "scripts" / "third-party.py")
    script = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(script)
    full = script.needed(True, "tls")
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
    print("check-tls: no way to check less; the test features only where allowed and not in the program (and a call to each test function does not compile there); "
          "image vectors are cases of the full files; the host lock has the shipped crates")


if __name__ == "__main__":
    main()
