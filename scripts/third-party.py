#!/usr/bin/env python3
"""Outside code in the tree (docs/third-party.md, docs/design-tls.md 11).

    scripts/third-party.py vendor [--cache DIR]       write third_party/crates/ from the lock file
    scripts/third-party.py verify [--cache DIR] [--list-pruned]
                                                      prove it: every file is the crates.io file
    scripts/third-party.py notices [--check]          THIRD-PARTY-NOTICES from the vendored licences
    scripts/third-party.py build-check [--scan ELF]   build the closure's program, look at its code
    scripts/third-party.py --self-test

What is vendored is what `third_party/closure/Cargo.lock` names. Of that, the crates
that a build of the closure for TARGETS needs are **full**: the `.crate` archive from
crates.io whose SHA-256 is the lock file's `checksum`, written **unmodified** except
that the files PRUNE says (tests, benches, examples, fuzz targets, CI files, the
crate's own lock file) are left out, and that a `.cargo-checksum.json` is added, which
cargo's directory source reads (its `files` has what is kept; its `package` is the
archive's hash). The others are **stubs**: cargo must find a crate to resolve the lock
file offline, but no build compiles it, so it has its own `Cargo.toml`, its licence
files, and a `src/lib.rs` that is `compile_error!`.

`verify` downloads each archive again (or reads it from --cache), checks its hash
against the lock file, and compares file by file: every kept file must equal the
archive's, nothing may be there that the archive lacks, and every file the archive
has and the tree lacks must be one PRUNE allows. It prints what was left out, by
class, and with --list-pruned every file. It also refuses anything else in
third_party/ (a loose file, a link, an executable bit, a build script or a patch in
the closure) and compares MANIFEST.txt with what it found.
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
import tomllib
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TP = ROOT / "third_party"
CRATES = TP / "crates"
CLOSURE = TP / "closure"
LOCK = CLOSURE / "Cargo.lock"
CONFIG = CLOSURE / ".cargo" / "config.toml"
MANIFEST = TP / "MANIFEST.txt"
NOTICES = ROOT / "THIRD-PARTY-NOTICES"
URL = "https://static.crates.io/crates/{n}/{n}-{v}.crate"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"

# The three bare targets of the `tls` program, and the CI's Linux, which runs the
# host tests of what T1 adds. A crate that no build of the closure for any of them
# needs (`libc`, only for Apple's) is a stub.
BARE = ["x86_64-unknown-none", "aarch64-unknown-none", "aarch64-unknown-none-softfloat"]
TARGETS = BARE + ["x86_64-unknown-linux-gnu"]

# Everything that may be in third_party/ besides crates/ and what the script writes
# into it. Anything else is refused.
EXPECTED = {
    "MANIFEST.txt", "ROOTS_DATE",
    "closure/Cargo.toml", "closure/Cargo.lock", "closure/rust-toolchain.toml",
    "closure/.cargo/config.toml", "closure/src/main.rs",
}

# A stub is a crate cargo has to find and no build compiles (see above).
STUB_FILES = ("LICENSE", "COPYING", "UNLICENSE", "COPYRIGHT")
STUB_LIB = ('compile_error!("A stub, not the crate: scripts/third-party.py wrote it so that cargo can resolve '
            'the lock file offline, and no build of third_party/closure needs the crate (docs/third-party.md). '
            'A build that reaches this needs the crate vendored in full.");\n')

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


def tree_hash(files):
    """One hash of {path: bytes}: of the sorted lines `path sha256`."""
    return sha256("".join(f"{k} {sha256(v)}\n" for k, v in sorted(files.items())).encode())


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


def clean_env():
    env = dict(os.environ)
    for k in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET", "CARGO_TARGET_DIR"):
        env.pop(k, None)
    return env


def needed(from_tree):
    """The (name, version) a build of the closure needs on some TARGET.

    from_tree: resolve with the vendored tree (the closure's own `.cargo/config.toml`, no
    network). Otherwise resolve against crates.io from a copy of the closure's manifest and
    lock file in a folder of its own, which is how the tree is first made."""
    seen = set()
    tmp = None
    try:
        if from_tree:
            cwd = CLOSURE
        else:
            tmp = Path(tempfile.mkdtemp(prefix="closure-"))
            for f in ("Cargo.toml", "Cargo.lock"):
                shutil.copy(CLOSURE / f, tmp / f)
            shutil.copytree(CLOSURE / "src", tmp / "src")
            cwd = tmp
        for target in TARGETS:
            cmd = ["cargo", "tree", "--locked", "--target", target, "-e", "normal,build", "--prefix", "none",
                   "--format", "{p}"]
            out = subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True, env=clean_env()).stdout
            for line in out.splitlines():
                m = re.match(r"(\S+) v(\S+)", line)
                if m and m.group(1) != "nacre-third-party-closure":
                    seen.add((m.group(1), m.group(2)))
    finally:
        if tmp:
            shutil.rmtree(tmp, ignore_errors=True)
    return seen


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
    built = needed(False)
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
        lines.append(f"{name} {version} {lock[(name, version)]} {kind} {len(kept)} {len(files)} {tree_hash(kept)}")
        print(f"{name}-{version}: {kind}, {len(kept)} of {len(files)} files")
    MANIFEST.write_text("# name version SHA-256-of-the-.crate full|stub files-kept files-in-the-archive SHA-256-of-the-kept-files\n"
                        "# (the last: of the sorted lines `path sha256` of the kept files, without .cargo-checksum.json)\n"
                        + "\n".join(lines) + "\n")
    print(f"{len(lock)} crates written to third_party/crates/ ({len(built)} full)")


def layout_problems():
    """Everything in third_party/ that is not the crates and not what is expected."""
    problems = []
    for path in sorted(TP.rglob("*")):
        rel = path.relative_to(TP).as_posix()
        if rel.startswith("crates/"):
            if path.is_symlink():
                problems.append(f"{rel}: a link")
            elif path.is_file() and path.stat().st_mode & 0o111:
                problems.append(f"{rel}: has an executable bit")
            continue
        if path.is_symlink():
            problems.append(f"{rel}: a link")
        elif path.is_dir():
            if rel not in ("crates", "closure", "closure/src", "closure/.cargo"):
                problems.append(f"{rel}/: a folder that is not expected")
        elif rel not in EXPECTED:
            problems.append(f"{rel}: a file that is not expected (EXPECTED in scripts/third-party.py)")
        elif path.stat().st_mode & 0o111:
            problems.append(f"{rel}: has an executable bit")
    for rel in sorted(EXPECTED):
        if not (TP / rel).is_file():
            problems.append(f"{rel}: expected and not there")
    for path in TP.glob("crates/*"):
        if not path.is_dir():
            problems.append(f"crates/{path.name}: not a crate folder")
    toml = tomllib.loads((CLOSURE / "Cargo.toml").read_text())
    for key in ("build-dependencies", "dev-dependencies", "patch", "replace", "target"):
        if key in toml:
            problems.append(f"closure/Cargo.toml has [{key}]")
    if "build" in toml.get("package", {}):
        problems.append("closure/Cargo.toml names a build script")
    if (CLOSURE / "build.rs").exists():
        problems.append("closure/build.rs")
    for name, spec in toml.get("dependencies", {}).items():
        version = spec if isinstance(spec, str) else spec.get("version", "")
        if not isinstance(spec, str) and ({"path", "git", "registry"} & set(spec)):
            problems.append(f"closure/Cargo.toml: {name} is not from crates.io")
        if not version.startswith("="):
            problems.append(f"closure/Cargo.toml: {name} = {version!r} is not pinned with =")
    return problems


def verify(cache, list_pruned):
    lock = read_lock()
    dirs = sorted(p for p in CRATES.iterdir() if p.is_dir())
    problems = layout_problems()
    on_disk, stubs = set(), set()
    classes = {}
    kept_total = pruned_total = 0
    found = {}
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
            if path.is_file() and not path.is_symlink():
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
        is_stub = ours.get("src/lib.rs") == STUB_LIB.encode()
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
                print(f"left out {d.name}/{rel}")
        kept_total += len(ours)
        pruned_total += len(set(archive) - set(ours))
        found[(name, version)] = ("stub" if is_stub else "full", len(ours), len(archive), tree_hash(ours))
    for k in sorted(set(lock) - on_disk):
        problems.append(f"{k[0]} {k[1]}: in the lock file and not in the tree")
    try:
        want = needed(True)
    except subprocess.CalledProcessError as e:
        problems.append("cargo tree from the vendored tree failed: " + (e.stderr or "")[-300:])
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
    # MANIFEST.txt: the same, line by line.
    listed = {}
    for line in MANIFEST.read_text().splitlines():
        if line and not line.startswith("#"):
            f = line.split()
            if len(f) != 7:
                problems.append(f"MANIFEST.txt: a line of {len(f)} fields: {line[:60]}")
                continue
            listed[(f[0], f[1])] = (f[2], f[3], int(f[4]), int(f[5]), f[6])
    for k in sorted(set(listed) | set(found)):
        if k not in listed:
            problems.append(f"MANIFEST.txt: {k[0]} {k[1]} is not listed")
        elif k not in found:
            problems.append(f"MANIFEST.txt: {k[0]} {k[1]} is listed and not in the tree")
        else:
            crate_sum, kind, kept, total, tree = listed[k]
            kind2, kept2, total2, tree2 = found[k]
            if (crate_sum, kind, kept, total, tree) != (lock.get(k), kind2, kept2 - 0, total2, tree2):
                problems.append(f"MANIFEST.txt: {k[0]} {k[1]} says {listed[k]}, the tree and the lock file say "
                                f"{(lock.get(k), kind2, kept2, total2, tree2)}")
    missing_notice = uncarried_notices()
    for m in missing_notice:
        problems.append(f"THIRD-PARTY-NOTICES lacks a copyright notice: {m}")
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    print("verified: every kept file equals the one in the crates.io archive whose SHA-256 is the lock file's")
    print("(the one added file of a stub, src/lib.rs, is the text in STUB_LIB); MANIFEST.txt and the layout agree")


LICENSE_NAMES = re.compile(r"^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT|ACKNOWLEDG)", re.I)
SOURCE_SUFFIXES = {".rs", ".s", ".S", ".c", ".h", ".sh"}
COMMENT = re.compile(r"^\s*(//[/!]?|/\*+|\*+/?|#)\s?")
COPYRIGHT_LINE = re.compile(r"(?i)(copyright|\(c\)|©)")
YEAR = re.compile(r"\b(19|20)\d\d\b")


def norm(text):
    return " ".join(text.split())


def holder(line):
    """The first words of whom a comment line says the copyright is, without years and
    the usual words: enough to ask whether the licence files name them too."""
    s = COMMENT.sub("", line, count=1)
    s = re.sub(r"(?i)\b(portions|originally|copyright|all rights reserved)\b|\(c\)|©", " ", s)
    s = YEAR.sub(" ", s)
    s = re.sub(r"[^a-z0-9 ]", " ", s.lower())
    return " ".join(s.split()[:4])


def is_stub_dir(d):
    lib = d / "src" / "lib.rs"
    return lib.exists() and lib.read_bytes() == STUB_LIB.encode()


def licence_files(d):
    return {f.name: f.read_text(errors="replace").strip("\n")
            for f in sorted(d.iterdir()) if f.is_file() and LICENSE_NAMES.match(f.name)}


def source_notices():
    """For each full crate, the copyright holders its source files name that its own licence
    files do not: {crate: {holder: (files, first block of comment lines)}}."""
    out = {}
    for d in sorted(p for p in CRATES.iterdir() if p.is_dir()):
        if is_stub_dir(d):
            continue
        lic = norm(" ".join(licence_files(d).values()).lower())
        lic = re.sub(r"[^a-z0-9 ]", " ", lic)
        lic = " ".join(lic.split())
        found = {}
        for f in sorted(d.rglob("*")):
            if not f.is_file() or f.suffix not in SOURCE_SUFFIXES or (f.parent == d and LICENSE_NAMES.match(f.name)):
                continue
            lines = f.read_text(errors="replace").splitlines()
            for i, line in enumerate(lines):
                if not (COMMENT.match(line) and COPYRIGHT_LINE.search(line) and YEAR.search(line)):
                    continue
                h = holder(line)
                if not h or h in lic:
                    continue
                lo = i
                while lo > 0 and i - lo < 12 and COMMENT.match(lines[lo - 1]) and lines[lo - 1].strip():
                    lo -= 1
                hi = i
                while hi + 1 < len(lines) and hi - i < 12 and COMMENT.match(lines[hi + 1]) and lines[hi + 1].strip():
                    hi += 1
                block = [COMMENT.sub("", l, count=1).rstrip() for l in lines[lo:hi + 1]]
                rel = str(f.relative_to(d))
                if h not in found:
                    found[h] = ([rel], block)
                elif rel not in found[h][0]:
                    found[h][0].append(rel)
        if found:
            out[d.name] = found
    return out


def uncarried_notices():
    """Copyright holders named in a vendored source that THIRD-PARTY-NOTICES does not carry."""
    if not NOTICES.exists():
        return ["(no THIRD-PARTY-NOTICES)"]
    text = re.sub(r"[^a-z0-9 ]", " ", NOTICES.read_text().lower())
    text = " ".join(text.split())
    return [f"{crate}: {h!r} ({files[0]})" for crate, found in source_notices().items()
            for h, (files, _) in found.items() if h not in text]


def notices_text():
    """The notices file: for each crate its licence expression and its licence files; a text
    that two crates share word for word is printed once. Then the notices that stand only
    in source files."""
    entries = []
    for d in sorted(p for p in CRATES.iterdir() if p.is_dir()):
        if is_stub_dir(d):
            continue  # a stub is not in any program
        toml = (d / "Cargo.toml").read_text()
        lic = re.search(r'^license = "([^"]+)"', toml, re.M)
        lic_file = re.search(r'^license-file = "([^"]+)"', toml, re.M)
        entries.append((d.name, lic.group(1) if lic else "(license-file " + (lic_file.group(1) if lic_file else "?") + ")",
                        licence_files(d)))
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
    out += ["", "=" * 78, "Texts given once, and the crates that hold the same text", "=" * 78]
    for h, names in seen.items():
        if len(names) > 1:
            out.append(f"{names[0]} / (same text): " + ", ".join(names[1:]))
    out += ["", "=" * 78,
            "Notices that stand only in source files",
            "(a copyright holder a source file names and the crate's licence files do not)",
            "=" * 78]
    for crate, found in source_notices().items():
        for h, (files, block) in found.items():
            out += ["", f"{crate}: " + ", ".join(files)] + ["    " + l for l in block]
    return "\n".join(out) + "\n"


def notices(check):
    text = notices_text()
    if check:
        if not NOTICES.exists() or NOTICES.read_text() != text:
            sys.exit("THIRD-PARTY-NOTICES is not what `scripts/third-party.py notices` makes from the tree")
        missing = uncarried_notices()
        if missing:
            sys.exit("copyright notices in sources that the file does not carry: " + "; ".join(missing))
        print("THIRD-PARTY-NOTICES is current")
    else:
        NOTICES.write_text(text)
        print(f"{NOTICES.name}: {len(text)} bytes")


# ---- build-check -----------------------------------------------------------------

VECTOR = re.compile(r"\b[xyz]mm\d{1,2}\b")
FORBIDDEN_MNEMONICS = {"cpuid", "xgetbv"}


def find_objdump():
    for name in ("llvm-objdump", "objdump"):
        found = shutil.which(name)
        if found:
            return found
    brew = Path("/opt/homebrew/opt/llvm/bin/llvm-objdump")
    return str(brew) if brew.exists() else None


def scan_x86(elf):
    """The instructions in an x86-64 ELF that use a vector register or ask the CPU what it is:
    [(address, text)]. Fails if the disassembler gave nothing to look at."""
    tool = find_objdump()
    if not tool:
        sys.exit("no objdump or llvm-objdump to look at the machine code with")
    out = subprocess.run([tool, "-d", "--no-show-raw-insn", str(elf)], check=True, capture_output=True, text=True).stdout
    count = 0
    hits = []
    for line in out.splitlines():
        m = re.match(r"\s*([0-9a-f]+):\s+(\S.*)$", line)
        if not m:
            continue
        count += 1
        ins = m.group(2)
        if VECTOR.search(ins) or ins.split()[0] in FORBIDDEN_MNEMONICS:
            hits.append((m.group(1), ins.strip()))
    if count < 1000:
        sys.exit(f"{elf}: only {count} instructions disassembled; the check proves nothing")
    print(f"  {elf.name}: {count} instructions, {len(hits)} with a vector register, cpuid or xgetbv")
    return hits


def config_problems():
    """The three target tables of the closure's config must be the same list, and carry the
    portable-backend cfgs."""
    cfg = tomllib.loads(CONFIG.read_text())
    tables = {t: cfg["target"][t]["rustflags"] for t in BARE}
    problems = []
    first = tables[BARE[0]]
    for t, flags in tables.items():
        if flags != first:
            problems.append(f"{CONFIG.name}: rustflags of {t} differ from those of {BARE[0]}")
    want = ["poly1305_backend", "aes_backend", "polyval_backend", "chacha20_backend", "sha2_backend",
            "curve25519_dalek_backend"]
    for w in want:
        if not any(f.startswith(f"--cfg={w}=") for f in first):
            problems.append(f"{CONFIG.name}: no --cfg={w}=")
    return problems


def local_checksum_problems():
    """What cargo's directory source checks when it compiles a crate, checked here for all of
    them and every time: a build whose target folder is warm does not look at the sources."""
    problems = []
    for d in sorted(p for p in CRATES.iterdir() if p.is_dir()):
        try:
            cs = json.loads((d / ".cargo-checksum.json").read_text())
        except (OSError, ValueError):
            problems.append(f"{d.name}: no readable .cargo-checksum.json")
            continue
        on_disk = {str(f.relative_to(d)): sha256(f.read_bytes()) for f in d.rglob("*")
                   if f.is_file() and f.name != ".cargo-checksum.json"}
        if on_disk != cs.get("files"):
            problems.append(f"{d.name}: the files are not what .cargo-checksum.json lists")
    return problems


def build_check(scan):
    if scan:
        hits = scan_x86(Path(scan))
        for h in hits[:20]:
            print("  ", *h)
        sys.exit(1 if hits else 0)
    problems = config_problems() + local_checksum_problems()
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target" / "third-party")
    # Without LTO the precompiled `core` is linked as it is, and it is not position independent, so
    # a PIE link of it fails on aarch64 whatever the crates do; those two builds are about what
    # the crates compile to, and take the portable-backend cfgs of the config and nothing else.
    cfgs = [f for f in tomllib.loads(CONFIG.read_text())["target"][BARE[0]]["rustflags"] if f.startswith("--cfg=")]
    only_cfgs = {"CARGO_ENCODED_RUSTFLAGS": "\x1f".join(cfgs)}
    variants = [("release (the repository's profile: lto, panic=abort, overflow checks)", ["--release"], {}),
                ("release without LTO, cfgs only", ["--release"], dict(only_cfgs, CARGO_PROFILE_RELEASE_LTO="false")),
                ("debug, cfgs only", [], only_cfgs)]
    for target in BARE:
        for title, flags, extra in variants:
            env = clean_env()
            env.update(extra)
            env["CARGO_TARGET_DIR"] = str(target_dir)
            print(f"{target}, {title}")
            r = subprocess.run(["cargo", "build", "--locked", "--target", target] + flags, cwd=CLOSURE, env=env,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            if r.returncode != 0:
                print(r.stdout[-3000:])
                problems.append(f"{target}, {title}: the build failed")
                continue
            if re.search(r"Downloading|Downloaded|Updating (crates\.io|git)", r.stdout):
                problems.append(f"{target}, {title}: the build fetched something")
            elf = target_dir / target / ("release" if "--release" in flags else "debug") / "closure"
            if not elf.is_file():
                problems.append(f"{target}, {title}: no program at {elf}")
            elif target == "x86_64-unknown-none":
                for addr, ins in scan_x86(elf)[:10]:
                    problems.append(f"{target}, {title}: {addr}: {ins}")
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    print("build-check: the program links for the three bare targets, three ways each, from the tree alone,")
    print("and the x86-64 code has no vector register, no cpuid, no xgetbv")


def self_test():
    assert pruned("tests/a.rs") and pruned("benches/x/y") and pruned("Cargo.lock")
    assert not pruned("src/tests.rs") and not pruned("src/tests/a.rs") and not pruned("tests")
    assert not pruned("README.md") and not pruned("LICENSE-MIT") and not pruned("build.rs")
    assert not pruned("src/Cargo.lock")
    assert holder("//! Copyright (c) 2016 Thomas Pornin <pornin@bolet.org>") == "thomas pornin pornin bolet"
    assert holder("// Copyright 2015-2021 Brian Smith.") == "brian smith"
    assert holder(" * Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.") == "by sun microsystems inc"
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
    assert VECTOR.search("vmovdqu ymm0, ymmword ptr [rax]") and not VECTOR.search("mov rax, qword ptr [rbx]")
    print("self-test ok")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", nargs="?", choices=["vendor", "verify", "notices", "build-check"])
    ap.add_argument("--cache", type=Path, default=None, help="a folder of .crate files, filled as they are fetched")
    ap.add_argument("--list-pruned", action="store_true")
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--scan", help="build-check: only look at this x86-64 ELF for vector registers and cpuid")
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
    elif a.command == "build-check":
        build_check(a.scan)
    else:
        ap.print_help()
        sys.exit(2)


if __name__ == "__main__":
    main()
