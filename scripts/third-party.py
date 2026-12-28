#!/usr/bin/env python3
"""Outside code in the tree (docs/third-party.md, docs/design-tls.md 11).

    scripts/third-party.py vendor [--cache DIR]          write third_party/crates/ from the lock file
    scripts/third-party.py verify [--cache DIR] [--list-pruned]
                                                         prove it: every file is the crates.io file
    scripts/third-party.py notices [--check]             THIRD-PARTY-NOTICES from the vendored licences
    scripts/third-party.py --self-test

What is vendored is what `third_party/closure/Cargo.lock` names, and of that only
what the closure's dependency graph holds on any platform (`cargo tree --target all`). Each crate
is the `.crate` archive from crates.io whose SHA-256 is the lock file's `checksum`.
Its files are written **unmodified**, except that the directories and files PRUNE
says (tests, benches, examples, fuzz targets, CI files, the crate's own lock file)
are left out, and that a `.cargo-checksum.json` is added, which cargo's directory
source reads (its `files` has what is kept; its `package` is the archive's hash).

`verify` downloads each archive again (or reads it from --cache), checks its hash
against the lock file, and compares file by file: every kept file must equal the
archive's, nothing may be there that the archive lacks, and every file the archive
has and the tree lacks must be one PRUNE allows. It prints what was pruned, by
class, and with --list-pruned every file.
"""
import argparse
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TP = ROOT / "third_party"
CRATES = TP / "crates"
CLOSURE = TP / "closure"
CONFIG = TP / "config.toml"
LOCK = CLOSURE / "Cargo.lock"
MANIFEST = TP / "MANIFEST.txt"
NOTICES = ROOT / "THIRD-PARTY-NOTICES"
URL = "https://static.crates.io/crates/{n}/{n}-{v}.crate"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"

# What is built: the three bare targets of the `tls` program, and the two
# machines that run the host tests (a Mac and the CI's Linux).
TARGETS = ["x86_64-unknown-none", "aarch64-unknown-none", "aarch64-unknown-none-softfloat",
           "aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]

# Cargo needs every package the lock file names to be in the source, to resolve
# offline, even one that no build of ours compiles (an optional dependency, a
# crate for Windows, a backend for 32-bit machines). Those are STUBS: the crate's
# own `Cargo.toml` and licence files, unmodified, and one added file, `src/lib.rs`,
# which says what it is. A build that really needed one would not compile. They
# are listed by `verify`.
STUB_FILES = ("LICENSE", "COPYING", "UNLICENSE")
STUB_LIB = ("//! Not the crate. A stub made by scripts/third-party.py so that cargo can resolve the\n"
            "//! lock file offline: no build of the closure needs this crate (docs/third-party.md).\n")

# What is left out of a crate, and nothing else. Names at the top of the crate.
PRUNE_DIRS = {"tests", "benches", "examples", "fuzz", ".github"}
PRUNE_FILES = {"Cargo.lock", ".gitignore", ".gitattributes", ".travis.yml", "Cargo.toml.orig"}


def pruned(rel):
    """Why `rel` (a path inside the crate) may be left out, or None."""
    parts = rel.split("/")
    if parts[0] in PRUNE_DIRS and len(parts) > 1:
        return "directory " + parts[0] + "/"
    if len(parts) == 1 and parts[0] in PRUNE_FILES:
        return "file " + parts[0]
    return None


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def read_lock():
    """{(name, version): checksum} of the registry packages in the lock file."""
    text = LOCK.read_text()
    out = {}
    for block in text.split("[[package]]")[1:]:
        name = re.search(r'^name = "([^"]+)"', block, re.M).group(1)
        version = re.search(r'^version = "([^"]+)"', block, re.M).group(1)
        source = re.search(r'^source = "([^"]+)"', block, re.M)
        checksum = re.search(r'^checksum = "([0-9a-f]{64})"', block, re.M)
        if source and source.group(1) == REGISTRY and checksum:
            out[(name, version)] = checksum.group(1)
        elif source:
            sys.exit(f"{name} {version}: a source that is not crates.io or has no checksum: {source.group(1)}")
    return out


def needed(config=None):
    """The (name, version) a build of the closure needs on some TARGET."""
    seen = set()
    for target in TARGETS:
        cmd = ["cargo"]
        if config:
            cmd += ["--config", str(config.relative_to(ROOT))]
        cmd += ["tree", "--manifest-path", str(CLOSURE.relative_to(ROOT) / "Cargo.toml"), "--locked", "--target", target,
                "-e", "normal,build", "--prefix", "none", "--format", "{p}"]
        out = subprocess.run(cmd, cwd=ROOT, check=True, capture_output=True, text=True, env=clean_env()).stdout
        for line in out.splitlines():
            m = re.match(r"(\S+) v(\S+)", line)
            if m and m.group(1) != "nacre-third-party-closure":
                seen.add((m.group(1), m.group(2)))
    return seen


def clean_env():
    env = dict(os.environ)
    for k in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET", "CARGO_TARGET_DIR"):
        env.pop(k, None)
    return env


def fetch(name, version, checksum, cache):
    """The bytes of the archive, checked against the lock file's hash."""
    cached = cache / f"{name}-{version}.crate" if cache else None
    if cached and cached.exists():
        data = cached.read_bytes()
    else:
        req = urllib.request.Request(URL.format(n=name, v=version), headers={"User-Agent": "nacre-third-party-check"})
        data = urllib.request.urlopen(req, timeout=60).read()
        if cached:
            cached.parent.mkdir(parents=True, exist_ok=True)
            cached.write_bytes(data)
    if sha256(data) != checksum:
        sys.exit(f"{name} {version}: the archive's SHA-256 is {sha256(data)}, the lock file says {checksum}")
    return data


def members(data, name, version):
    """{relative path: bytes} of the regular files of an archive; refuses anything else."""
    prefix = f"{name}-{version}/"
    out = {}
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
        for m in tar:
            if m.isdir():
                continue
            if not m.isreg():
                sys.exit(f"{name} {version}: {m.name} is not a regular file")
            if not m.name.startswith(prefix) or ".." in m.name.split("/"):
                sys.exit(f"{name} {version}: {m.name} is outside the crate")
            out[m.name[len(prefix):]] = tar.extractfile(m).read()
    return out


def stub_keeps(rel):
    return rel == "Cargo.toml" or ("/" not in rel and rel.upper().startswith(STUB_FILES))


def write_crate(dest, kept, package):
    for rel, b in kept.items():
        path = dest / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b)
    checksum = {"files": {rel: sha256(b) for rel, b in sorted(kept.items())}, "package": package}
    (dest / ".cargo-checksum.json").write_text(json.dumps(checksum, separators=(",", ":")) + "\n")


def vendor(cache):
    lock = read_lock()
    built = needed()
    missing = sorted(built - set(lock))
    if missing:
        sys.exit(f"needed but not in the lock file: {missing}")
    if CRATES.exists():
        shutil.rmtree(CRATES)
    CRATES.mkdir(parents=True)
    lines = []
    for name, version in sorted(lock):
        data = fetch(name, version, lock[(name, version)], cache)
        files = members(data, name, version)
        dest = CRATES / f"{name}-{version}"
        if (name, version) in built:
            kept = {rel: b for rel, b in files.items() if not pruned(rel)}
            kind = "full"
        else:
            kept = {rel: b for rel, b in files.items() if stub_keeps(rel)}
            kept["src/lib.rs"] = STUB_LIB.encode()
            kind = "stub"
        write_crate(dest, kept, lock[(name, version)])
        lines.append(f"{name} {version} {lock[(name, version)]} {kind} kept {len(kept)} of {len(files)}")
        print(f"{name}-{version}: {kind}, {len(kept)} of {len(files)} files")
    MANIFEST.write_text("# name version SHA-256 of the .crate (the lock file's) full|stub files kept of files in the archive\n"
                        + "\n".join(lines) + "\n")
    print(f"{len(lock)} crates written to third_party/crates/ ({len(built)} full)")


def verify(cache, list_pruned):
    lock = read_lock()
    dirs = sorted(p for p in CRATES.iterdir() if p.is_dir())
    problems = []
    on_disk, stubs = set(), set()
    classes = {}
    kept_total = pruned_total = 0
    for d in dirs:
        m = re.fullmatch(r"(.+)-(\d+\.\d+\.\d+.*)", d.name)
        if not m or (m.group(1), m.group(2)) not in lock:
            problems.append(f"{d.name}: not a package of the lock file")
            continue
        name, version = m.groups()
        on_disk.add((name, version))
        data = fetch(name, version, lock[(name, version)], cache)
        archive = members(data, name, version)
        ours = {}
        for path in sorted(d.rglob("*")):
            if path.is_symlink():
                problems.append(f"{d.name}: {path.relative_to(d)} is a link")
            elif path.is_file():
                ours[str(path.relative_to(d))] = path.read_bytes()
        cs = ours.pop(".cargo-checksum.json", None)
        if cs is None:
            problems.append(f"{d.name}: no .cargo-checksum.json")
            continue
        cs = json.loads(cs)
        if cs.get("package") != lock[(name, version)]:
            problems.append(f"{d.name}: .cargo-checksum.json names another package hash")
        if set(cs.get("files", {})) != set(ours) or any(cs["files"][k] != sha256(v) for k, v in ours.items()):
            problems.append(f"{d.name}: .cargo-checksum.json does not describe the files")
        is_stub = "src/lib.rs" in ours and ours["src/lib.rs"] == STUB_LIB.encode()
        if is_stub:
            stubs.add((name, version))
        for rel, b in ours.items():
            if is_stub and rel == "src/lib.rs":
                continue
            if rel not in archive:
                problems.append(f"{d.name}: {rel} is not in the archive")
            elif archive[rel] != b:
                problems.append(f"{d.name}: {rel} differs from the archive")
        for rel in sorted(set(archive) - set(ours)):
            if is_stub:
                why = None if stub_keeps(rel) else "not kept of a stub"
                why = why or None
                if stub_keeps(rel):
                    problems.append(f"{d.name}: {rel} left out of a stub")
                    continue
                why = "stubs: all but Cargo.toml and licence files"
            else:
                why = pruned(rel)
                if not why:
                    problems.append(f"{d.name}: {rel} was left out and PRUNE does not allow it")
                    continue
            classes.setdefault(why, [0, 0])
            classes[why][0] += 1
            classes[why][1] += len(archive[rel])
            if list_pruned:
                print(f"pruned {d.name}/{rel}")
        kept_total += len(ours)
        pruned_total += len(set(archive) - set(ours))
    for k in sorted(set(lock) - on_disk):
        problems.append(f"{k[0]} {k[1]}: in the lock file and not in the tree")
    try:
        want = needed(CONFIG)
    except subprocess.CalledProcessError as e:
        problems.append("cargo tree failed: " + (e.stderr or "")[-300:])
        want = on_disk - stubs
    for k in sorted(want - (on_disk - stubs)):
        problems.append(f"{k[0]} {k[1]}: needed by a build and not vendored in full")
    for k in sorted((on_disk - stubs) - want):
        problems.append(f"{k[0]} {k[1]}: vendored in full and no build needs it")
    print(f"{len(on_disk)} crates: {len(on_disk) - len(stubs)} full, {len(stubs)} stubs; {kept_total} files kept, "
          f"{pruned_total} left out")
    for why, (n, size) in sorted(classes.items()):
        print(f"  left out {n:5d} files, {size:10d} bytes: {why}")
    print("stubs: " + ", ".join(f"{n}-{v}" for n, v in sorted(stubs)))
    if MANIFEST.exists():
        expect = [l.split() for l in MANIFEST.read_text().splitlines() if not l.startswith("#")]
        if sorted((l[0], l[1], l[3]) for l in expect) != sorted((n, v, "stub" if (n, v) in stubs else "full") for n, v in on_disk):
            problems.append("MANIFEST.txt does not list the vendored crates and their kinds")
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    print("verified: every kept file equals the one in the crates.io archive whose SHA-256 is the lock file's")
    print("(the one added file of a stub, src/lib.rs, is the text in STUB_LIB)")


LICENSE_NAMES = re.compile(r"^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE)", re.I)


def notices_text():
    """The notices file: for each crate its licence expression and its licence files; a text
    that two crates share word for word is printed once."""
    entries = []
    for d in sorted(p for p in CRATES.iterdir() if p.is_dir()):
        lib = d / "src" / "lib.rs"
        if lib.exists() and lib.read_bytes() == STUB_LIB.encode():
            continue  # a stub is not in any program
        toml = (d / "Cargo.toml").read_text()
        lic = re.search(r'^license = "([^"]+)"', toml, re.M)
        lic_file = re.search(r'^license-file = "([^"]+)"', toml, re.M)
        texts = {}
        for f in sorted(d.iterdir()):
            if f.is_file() and LICENSE_NAMES.match(f.name):
                texts[f.name] = f.read_text(errors="replace").strip("\n")
        entries.append((d.name, lic.group(1) if lic else "(license-file " + (lic_file.group(1) if lic_file else "?") + ")", texts))
    seen = {}
    out = ["THIRD-PARTY NOTICES",
           "",
           "Nacre's own code is Apache-2.0 (LICENSE). The `tls` program is built with the crates below, which",
           "are in third_party/crates/ unmodified (docs/third-party.md). This file is made by",
           "`scripts/third-party.py notices` and checked against the tree in CI: do not edit it by hand.",
           "Where a crate offers a choice (`MIT OR Apache-2.0`), the licence files it ships are all given.",
           "",
           "Crates",
           "------"]
    for name, lic, texts in entries:
        out.append(f"{name}: {lic}")
    out += ["", "Licence texts", "-------------"]
    for name, lic, texts in entries:
        for fname, text in texts.items():
            h = sha256(text.encode())
            if h in seen:
                seen[h].append(name)
                continue
            seen[h] = [name]
            out += ["", "=" * 78, f"{name} / {fname}", "=" * 78, text]
    # Which other crates share each text, said at the end, so that the first copy is not a mystery.
    out += ["", "=" * 78, "Texts given once, and the crates that hold the same text", "=" * 78]
    for h, names in seen.items():
        if len(names) > 1:
            out.append(f"{names[0]} / (same text): " + ", ".join(names[1:]))
    return "\n".join(out) + "\n"


def notices(check):
    text = notices_text()
    if check:
        if not NOTICES.exists() or NOTICES.read_text() != text:
            sys.exit("THIRD-PARTY-NOTICES is not what `scripts/third-party.py notices` makes from the tree")
        print("THIRD-PARTY-NOTICES is current")
    else:
        NOTICES.write_text(text)
        print(f"{NOTICES.name}: {len(text)} bytes")


def self_test():
    assert pruned("tests/a.rs") and pruned("benches/x/y") and pruned("Cargo.lock")
    assert not pruned("src/tests.rs") and not pruned("src/tests/a.rs") and not pruned("tests")
    assert not pruned("README.md") and not pruned("LICENSE-MIT") and not pruned("build.rs")
    assert not pruned("src/Cargo.lock")
    tar_bytes = io.BytesIO()
    with tarfile.open(fileobj=tar_bytes, mode="w:gz") as tar:
        info = tarfile.TarInfo("x-1.0.0/src/lib.rs")
        info.size = 3
        tar.addfile(info, io.BytesIO(b"abc"))
        link = tarfile.TarInfo("x-1.0.0/l")
        link.type = tarfile.SYMTYPE
        link.linkname = "src/lib.rs"
        tar.addfile(link)
    try:
        members(tar_bytes.getvalue(), "x", "1.0.0")
        raise SystemExit("a link in an archive was taken")
    except SystemExit as e:
        assert "not a regular file" in str(e)
    print("self-test ok")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", nargs="?", choices=["vendor", "verify", "notices"])
    ap.add_argument("--cache", type=Path, default=None, help="a folder of .crate files, filled as they are fetched")
    ap.add_argument("--list-pruned", action="store_true")
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--self-test", action="store_true")
    a = ap.parse_args()
    if a.self_test:
        return self_test()
    if a.command == "vendor":
        vendor(a.cache)
    elif a.command == "verify":
        verify(a.cache, a.list_pruned)
    elif a.command == "notices":
        notices(a.check)
    else:
        ap.print_help()
        sys.exit(2)


if __name__ == "__main__":
    main()
