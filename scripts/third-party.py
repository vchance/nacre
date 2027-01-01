#!/usr/bin/env python3
"""Outside code in the tree (docs/third-party.md, docs/design-tls.md 11).

    scripts/third-party.py vendor [--cache DIR]       write third_party/crates/ from the lock file
    scripts/third-party.py verify [--cache DIR] [--list-pruned]
                                                      prove it: every file is the crates.io file
    scripts/third-party.py notices [--check]          THIRD-PARTY-NOTICES from the vendored licences
    scripts/third-party.py build-check [--scan ELF]   build the `tls` program of tls/ (package nacre-tls-program), look at its code
    scripts/third-party.py --self-test

What is vendored is what the lock files of `tls/` and `wasm/` name (WORKSPACES). Of that, the crates
that a build of either workspace for its targets needs are **full**: the `.crate` archive from
crates.io whose SHA-256 is the lock file's `checksum`, written **unmodified** except
that the files PRUNE says (tests, benches, examples, fuzz targets, CI files, the
crate's own lock file) are left out, and that a `.cargo-checksum.json` is added, which
cargo's directory source reads (its `files` has what is kept; its `package` is the
archive's hash). The others are **stubs**: cargo must find a crate to resolve the lock
file offline, but no build compiles it, so it has its own `Cargo.toml`, its licence
files, and a `src/lib.rs` that is `compile_error!`. MANIFEST.txt says, for each full crate, which workspace needs it
(`tls`, `wasm` or `tls+wasm`; a stub has `-`), and `verify` compares that with what cargo says for each workspace.

`verify` downloads each archive again (or reads it from --cache), checks its hash
against the lock file, and compares file by file: every kept file must equal the
archive's, nothing may be there that the archive lacks, and every file the archive
has and the tree lacks must be one PRUNE allows. It prints what was left out, by
class, and with --list-pruned every file. It also refuses anything else in
third_party/ (a loose file, a link, an executable bit, a build script or a patch in
the `tls` workspace) and compares MANIFEST.txt with what it found.
"""
import argparse
import contextlib
import hashlib
import http.client
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TP = ROOT / "third_party"
CRATES = TP / "crates"
TLS = ROOT / "tls"
LOCK = TLS / "Cargo.lock"
# The second workspace of outside code: the WebAssembly runner (docs/design-wasm-programs.md). It shares third_party/crates/ with
# `tls`; a crate both need is vendored once, in full if either needs it.
WASM = ROOT / "wasm"
WASM_LOCK = WASM / "Cargo.lock"
WASM_TOOLCHAIN = WASM / "rust-toolchain.toml"
# (name, folder, lock file, the targets its crates are built for)
CONFIG = TLS / ".cargo" / "config.toml"
TOOLCHAIN = TLS / "rust-toolchain.toml"
HOST_TOOLCHAIN = ROOT / "tls-host" / "rust-toolchain.toml"
PROGRAM = "tls"
MANIFEST = TP / "MANIFEST.txt"
NOTICES = ROOT / "THIRD-PARTY-NOTICES"
URL = "https://static.crates.io/crates/{n}/{n}-{v}.crate"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"

# The three bare targets of the `tls` program, and the CI's Linux, which runs the
# host tests of what T1 adds. A crate that no build of either workspace for its targets
# needs is a stub.
BARE = ["x86_64-unknown-none", "aarch64-unknown-none", "aarch64-unknown-none-softfloat"]
TARGETS = BARE + ["x86_64-unknown-linux-gnu"]
WASM_TARGETS = ["x86_64-unknown-none", "aarch64-unknown-none"]
WORKSPACES = (("tls", TLS, LOCK, TARGETS), ("wasm", WASM, WASM_LOCK, WASM_TARGETS))

# Everything that may be in third_party/ besides crates/ and what the script writes
# into it. Anything else is refused.
EXPECTED = {"MANIFEST.txt", "ROOTS_DATE"}

# A stub is a crate cargo has to find and no build compiles (see above).
STUB_FILES = ("LICENSE", "COPYING", "UNLICENSE", "COPYRIGHT")
STUB_LIB = ('compile_error!("A stub, not the crate: scripts/third-party.py wrote it so that cargo can resolve '
            'the lock file offline, and no build of tls/ or wasm/ needs the crate (docs/third-party.md). '
            'A build that reaches this needs the crate vendored in full.");\n')

# The same, for a stub whose Cargo.toml names a build script: without it cargo says only that a file is
# missing, and the promise that a build which reaches a stub says what it is would not hold.
STUB_BUILD = STUB_LIB
STUB_NAMES_BUILD = re.compile(r'^build\s*=\s*"build\.rs"', re.M)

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
    """{(name, version): checksum} of the registry packages in the lock files of the workspaces (WORKSPACES)."""
    out = {}
    for _, _, lock, _ in WORKSPACES:
        for block in lock.read_text().split("[[package]]")[1:]:
            name = re.search(r'^name = "([^"]+)"', block, re.M).group(1)
            version = re.search(r'^version = "([^"]+)"', block, re.M).group(1)
            source = re.search(r'^source = "([^"]+)"', block, re.M)
            checksum = re.search(r'^checksum = "([0-9a-f]{64})"', block, re.M)
            if source and source.group(1) == REGISTRY and checksum:
                if out.get((name, version), checksum.group(1)) != checksum.group(1):
                    sys.exit(f"{name} {version}: the lock files name two different archives")
                out[(name, version)] = checksum.group(1)
            elif source:
                sys.exit(f"{name} {version}: a source that is not crates.io or has no checksum: {source.group(1)}")
    return out


TOOLCHAIN_OVERRIDE = None  # --toolchain NAME: a local build with another rustup toolchain of the same compiler


# What finds the tools; nothing else of the caller's environment reaches a build of tls/ (a `CARGO_TARGET_*_RUSTFLAGS`, a
# `CARGO_PROFILE_*`, a `RUSTC_WRAPPER`, ... would change the code, and a list of what to take away is never complete).
KEEP_ENV = ("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "TMPDIR")


def clean_env():
    """The environment of a build of tls/: the names of KEEP_ENV and nothing from outside decides the flags, the target or
    the compiler, and rustup does not fetch one in the middle of a build. RUSTUP_TOOLCHAIN is not kept, so that
    tls/rust-toolchain.toml, which cargo finds from the folder it runs in, picks the compiler; `check_compiler` then looks at what it picked."""
    env = {k: v for k, v in os.environ.items() if k in KEEP_ENV}
    env["RUSTUP_AUTO_INSTALL"] = "0"
    if TOOLCHAIN_OVERRIDE:
        env["RUSTUP_TOOLCHAIN"] = TOOLCHAIN_OVERRIDE
    return env


HARMLESS_TABLES = {"alias", "term", "net", "http", "cargo-new", "future-incompat-report", "registry", "registries"}


def harmless_config(config):
    """What in a parsed cargo configuration may change what a build of tls/ is made from or with: everything but the tables
    HARMLESS_TABLES, `[build] jobs, target-dir, rustc-wrapper` (the build gives its own folder and an empty wrapper), `[registry]`, `[registries]`, the runner of a target, the dev, test and bench profiles. Dotted keys and inline tables are
    the same thing here as the tables they spell. (kernel/build.rs has the same rule for its build, read line by line; there
    `rustflags` of a target is let through, since its build sets the flags over every file.)"""
    found = []
    for key, value in config.items():
        if key in HARMLESS_TABLES:
            continue
        if key == "build":
            found += [f"build.{k}" for k in value if k not in ("jobs", "target-dir", "rustc-wrapper")]
        elif key == "target":
            for name, tab in value.items():
                if name.startswith("cfg") or not isinstance(tab, dict):
                    found.append(f"target.{name}")
                found += [f"target.{name}.{k}" for k in (tab if isinstance(tab, dict) else {}) if k != "runner"]
        elif key == "profile":
            found += [f"profile.{k}" for k in value if k not in ("dev", "test", "bench")]
        else:
            found.append(key)
    return found


def outside_config_problems(folder=None):
    """The cargo configuration files that apply in tls/ or wasm/ (`folder`) (those of the folders above it and of CARGO_HOME) must be harmless
    (`harmless_config`), whether or not the folder has a `.git`, and a file that cannot be read is refused. Not judged: the
    repository's own for tls/ (`config_problems` does), and the root config of this checkout and of its main checkout when this one
    is a worktree of it (`.claude/worktrees/<name>` below it), found by path."""
    folder = folder or TLS
    trusted = {(folder / ".cargo" / "config.toml").resolve(), (ROOT / ".cargo" / "config.toml").resolve()}
    here = str(ROOT.resolve())
    if "/.claude/worktrees/" in here:
        trusted.add(Path(here.split("/.claude/worktrees/")[0], ".cargo", "config.toml"))
    problems = []
    folders = [p / ".cargo" for p in [folder.resolve(), *folder.resolve().parents]]
    folders.append(Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo"))
    for folder in folders:
        for name in ("config.toml", "config"):
            path = folder / name
            if not path.is_file() or path.resolve() in trusted:
                continue
            try:
                found = harmless_config(tomllib.loads(path.read_text()))
            except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as why:
                problems.append(f"{path}: cannot be read with certainty: {why}")
                continue
            if found:
                problems.append(f"{path} sets {', '.join(found)}, which may change what a build of {folder.name}/ is made with")
    return problems


def pinned_compiler():
    return tomllib.loads(TOOLCHAIN.read_text())["toolchain"]["channel"]


def check_compiler(env):
    """The compiler a build of tls/ gets is the one tls/rust-toolchain.toml names: `rustc -V` from
    the folder of the build, in the environment of the build, says that version. The same for tls-host/,
    whose file must name the same version (the tests run the code as the shipped compiler builds it)."""
    want = pinned_compiler()
    host_want = tomllib.loads((HOST_TOOLCHAIN).read_text())["toolchain"]["channel"]
    if host_want != want:
        sys.exit(f"tls-host/rust-toolchain.toml says {host_want}; tls/rust-toolchain.toml says {want}: they must be the same")
    for folder, name in ((TLS, "tls/"), (TLS.parent / "tls-host", "tls-host/")):
        r = subprocess.run(["rustc", "-V"], cwd=folder, env=env, capture_output=True, text=True)
        got = r.stdout.strip()
        if r.returncode != 0 or not got.startswith(f"rustc {want} ("):
            sys.exit(f"the compiler of a build of {name} is {got or r.stderr.strip()!r}; tls/rust-toolchain.toml says {want}")
    return got


def needed_by(from_tree):
    """{workspace label: {(name, version)}} a build of that workspace needs on some of its targets.

    from_tree: resolve with the vendored tree (the workspace's .cargo/config.toml, no network). Otherwise
    resolve against crates.io from a copy of the workspace (without its config and its
    lock file's sources) in a folder of its own, which is how the tree is first made."""
    result = {}
    for label, folder, _, targets in WORKSPACES:
        seen = result[label] = set()
        tmp = None
        try:
            if from_tree:
                cwd = folder
            else:
                tmp = Path(tempfile.mkdtemp(prefix=label + "-"))
                shutil.copytree(folder, tmp / label, ignore=shutil.ignore_patterns(".cargo", "target", "vectors", "kat"))
                cwd = tmp / label
                # What a workspace names by path (`../rt`, `../user`) is the repository's own, linked in.
                for other in ROOT.iterdir():
                    if other.is_dir() and not other.name.startswith(".") and other.name not in (label, "target", "third_party"):
                        (tmp / other.name).symlink_to(other)
            for target in targets:
                cmd = ["cargo", "tree", "--workspace", "--locked", "--target", target, "-e", "normal,build",
                       "--prefix", "none", "--format", "{p}"]
                done = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, env=clean_env())
                if done.returncode != 0:
                    sys.exit(f"cargo tree in {label}/ for {target} failed:\n{done.stderr[-1500:]}")
                for line in done.stdout.splitlines():
                    m = re.match(r"(\S+) v(\S+)", line)
                    if m and "(/" not in line:  # a package of the workspace has its path in the line
                        seen.add((m.group(1), m.group(2)))
            if not seen:
                sys.exit(f"cargo tree in {label}/ listed no crate at all: refusing an empty answer")
        finally:
            if tmp:
                shutil.rmtree(tmp, ignore_errors=True)
    return result


def needed(from_tree, only=None):
    """The union of `needed_by`, or the set of one workspace (`only`)."""
    by = needed_by(from_tree)
    return by[only] if only else set().union(*by.values())


def download(req, tries=4, wait=5):
    """The bytes of an address. A connection that breaks off, and a server's own error, are tried again; an answer such as 404 is final."""
    for left in range(tries - 1, -1, -1):
        try:
            return urllib.request.urlopen(req, timeout=60).read()
        except urllib.error.HTTPError as e:
            if left == 0 or (e.code < 500 and e.code != 429):
                raise
            why = e
        except (OSError, http.client.HTTPException) as e:
            if left == 0:
                raise
            why = e
        print(f"{req.full_url}: {why}; trying again in {wait} s", file=sys.stderr)
        time.sleep(wait)
        wait *= 2


def fetch(name, version, checksum, cache):
    """The bytes of the archive, checked against the lock file's hash."""
    cached = cache / f"{name}-{version}.crate" if cache else None
    if cached and cached.exists():
        data = cached.read_bytes()
    else:
        req = urllib.request.Request(URL.format(n=name, v=version), headers={"User-Agent": "nacre-third-party-check"})
        data = download(req)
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


def workspaces_of(by, key):
    return "+".join(sorted(l for l in by if key in by[l])) or "-"


def vendor(cache):
    lock = read_lock()
    by = needed_by(False)
    built = set().union(*by.values())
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
            if STUB_NAMES_BUILD.search(kept["Cargo.toml"].decode()):
                kept["build.rs"] = STUB_BUILD.encode()
            kind = "stub"
        write_crate(dest, kept, lock[(name, version)])
        lines.append(f"{name} {version} {lock[(name, version)]} {kind} {len(kept)} {len(files)} {tree_hash(kept)} {workspaces_of(by, (name, version))}")
        print(f"{name}-{version}: {kind}, {len(kept)} of {len(files)} files")
    MANIFEST.write_text("# name version SHA-256-of-the-.crate full|stub files-kept files-in-the-archive SHA-256-of-the-kept-files workspaces\n"
                        "# (workspaces: which of tls and wasm builds the crate, `tls+wasm` for both; `-` for a stub)\n"
                        "# (the last: of the sorted lines `path sha256` of the kept files, without .cargo-checksum.json)\n"
                        + "\n".join(lines) + "\n")
    print(f"{len(lock)} crates written to third_party/crates/ ({len(built)} full)")


# What runs when a crate is built, and what in the tree is code and not text. A crate that is full and has a build script, or is a
# proc-macro, or a file that is machine code or WebAssembly, must be in these lists: at an update a new one is seen and read
# before it is let in (docs/third-party.md, "What runs at build time"). Names and versions as the folders have them.
BUILD_SCRIPTS = ['anyhow-1.0.105', 'cpufeatures-0.3.2', 'curve25519-dalek-5.1.1', 'encoding_rs-0.8.44', 'generic-array-0.14.7', 'libc-0.2.192', 'libm-0.2.16', 'num-traits-0.2.19', 'object-0.39.1', 'proc-macro2-1.0.113', 'quote-1.0.47', 'rustls-0.23.49', 'rustversion-1.0.23', 'serde-1.0.230', 'serde_core-1.0.230', 'serde_json-1.0.158', 'target-lexicon-0.13.6', 'thiserror-2.0.28', 'wasmtime-48.0.12', 'wasmtime-internal-component-macro-48.0.12', 'wasmtime-internal-core-48.0.12', 'wasmtime-internal-fiber-48.0.12', 'wasmtime-internal-unwinder-48.0.12', 'zmij-1.0.23']
PROC_MACROS = ['async-trait-0.1.95', 'curve25519-dalek-derive-0.1.1', 'multiversion_no_op-1.0.0', 'pulley-macros-48.0.12', 'rustversion-1.0.23', 'serde_derive-1.0.230', 'thiserror-impl-2.0.28', 'wasmtime-internal-component-macro-48.0.12', 'wasmtime-internal-versioned-export-macros-48.0.12']
# Files of a crate that are code and not text. The one is a WebAssembly module of 1,728 bytes, a test fixture of
# `wit-component` (a crate the build of `wasm/` runs as a helper of a proc-macro; nothing links it or loads the file).
CODE_FILES = {"wit-component-0.254.2/libdl.so": "WebAssembly module, test fixture"}
CODE_MAGIC = (b"\x7fELF", b"\0asm", b"\xca\xfe\xba\xbe", b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf")


def facts_problems():
    """BUILD_SCRIPTS, PROC_MACROS and CODE_FILES against the full crates of the tree."""
    builds, procs, code = set(), set(), set()
    for d in sorted(p for p in CRATES.iterdir() if p.is_dir()):
        if is_stub_dir(d):
            continue
        toml = tomllib.loads((d / "Cargo.toml").read_text())
        if (d / "build.rs").exists() or isinstance(toml.get("package", {}).get("build"), str):
            builds.add(d.name)
        lib = toml.get("lib", {})
        if lib.get("proc-macro") or lib.get("proc_macro"):
            procs.add(d.name)
        for f in d.rglob("*"):
            if f.is_file() and not f.is_symlink() and f.name != ".cargo-checksum.json":
                head = f.read_bytes()[:4096]
                if head.startswith(CODE_MAGIC) or (head.startswith(b"MZ") and b"PE\0\0" in head):
                    code.add(f"{d.name}/{f.relative_to(d).as_posix()}")
    problems = []
    for what, found, fixed in (("a build script", builds, set(BUILD_SCRIPTS)), ("a proc-macro", procs, set(PROC_MACROS)),
                               ("machine code or WebAssembly", code, set(CODE_FILES))):
        for k in sorted(found - fixed):
            problems.append(f"{k}: has {what} and is not in the list of scripts/third-party.py (read it, then add it)")
        for k in sorted(fixed - found):
            problems.append(f"{k}: is in the list of {what} and the tree has none")
    return problems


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
            if rel != "crates":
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
    problems += workspace_problems()
    return problems


MEMBER_TABLES = {"package", "lib", "bin", "dependencies", "features", "lints"}
MEMBER_TARGET_KEYS = {"name", "path", "test", "bench", "doctest", "required-features"}


def workspace_problems():
    """The problems of every workspace of outside code."""
    problems = one_workspace_problems("tls", TLS, tls=True) + path_crate_problems()
    problems += one_workspace_problems("wasm", WASM, tls=False) + wasm_own_problems()
    try:
        want = tomllib.loads(WASM_TOOLCHAIN.read_text())["toolchain"]["channel"]
        if want != pinned_compiler():
            problems.append(f"wasm/rust-toolchain.toml says {want}, tls/rust-toolchain.toml says {pinned_compiler()}: one compiler for all outside code")
    except (OSError, KeyError, ValueError):
        problems.append("wasm/rust-toolchain.toml is missing or has no channel")
    return problems


def one_workspace_problems(label, folder, tls):
    """What a workspace of outside code (tls/, wasm/) may be: nothing but crates.io crates pinned with `=`, in one place
    (the root's [workspace.dependencies]), no build script, no patch, no dev-dependencies (the host
    tests are a workspace of their own, tls-host/), no feature that names another source."""
    problems = []
    if tls:
        try:
            host = tomllib.loads(HOST_TOOLCHAIN.read_text())["toolchain"]["channel"]
            if host != pinned_compiler():
                problems.append(f"tls-host/rust-toolchain.toml says {host}, tls/rust-toolchain.toml says {pinned_compiler()}: the same compiler for both")
        except (OSError, KeyError, ValueError):
            problems.append("tls-host/rust-toolchain.toml is missing or has no channel")
    root = tomllib.loads((folder / "Cargo.toml").read_text())
    for key in ("patch", "replace", "dependencies", "build-dependencies", "dev-dependencies", "target"):
        if key in root:
            problems.append(f"{label}/Cargo.toml has [{key}]")
    for name, spec in root.get("workspace", {}).get("dependencies", {}).items():
        spec = {"version": spec} if isinstance(spec, str) else spec
        if "path" in spec:
            if not (folder / spec["path"] / "Cargo.toml").is_file():
                problems.append(f"{label}/Cargo.toml: {name}: no package at {spec['path']}")
            continue
        if {"git", "registry"} & set(spec):
            problems.append(f"{label}/Cargo.toml: {name} is not from crates.io")
        if not spec.get("version", "").startswith("="):
            problems.append(f"{label}/Cargo.toml: {name} = {spec.get('version')!r} is not pinned with =")
    members = root.get("workspace", {}).get("members", [])
    if not members:
        problems.append(f"{label}/Cargo.toml: no members")
    for m in members:
        d = folder / m
        mt = tomllib.loads((d / "Cargo.toml").read_text())
        for key in ("build-dependencies", "dev-dependencies", "patch", "replace", "target"):
            if key in mt:
                problems.append(f"{label}/{m}/Cargo.toml has [{key}]")
        # Lists of what may be there, not of what may not: `crate-type = ["proc-macro"]`, `proc_macro`, a `harness` or a path out of the
        # crate are all keys or values that are not in them.
        for key in set(mt) - MEMBER_TABLES:
            problems.append(f"{label}/{m}/Cargo.toml has [{key}]")
        for key in set(mt.get("package", {})) - OWN_PACKAGE_KEYS - {"workspace"}:
            problems.append(f"{label}/{m}/Cargo.toml: package.{key}")
        if mt.get("package", {}).get("workspace", "..") != "..":
            problems.append(f"{label}/{m}/Cargo.toml: package.workspace is not `..`")
        for kind, entries in (("lib", [mt.get("lib", {})]), ("bin", mt.get("bin", []))):
            for entry in entries:
                for key in set(entry) - MEMBER_TARGET_KEYS:
                    problems.append(f"{label}/{m}/Cargo.toml: [{kind}] {key}")
                path = entry.get("path", "")
                if path.startswith("/") or ".." in path.split("/"):
                    problems.append(f"{label}/{m}/Cargo.toml: [{kind}] path {path} leaves the crate")
        if "build" in mt.get("package", {}) or (d / "build.rs").exists():
            problems.append(f"{label}/{m}: a build script")
        for name, spec in mt.get("dependencies", {}).items():
            if not (isinstance(spec, dict) and spec.get("workspace") is True):
                problems.append(f"{label}/{m}/Cargo.toml: {name} is not `workspace = true` (versions are pinned in {label}/Cargo.toml)")
            elif {"path", "git", "registry", "version"} & set(spec):
                problems.append(f"{label}/{m}/Cargo.toml: {name} says more than `workspace = true`")
    return problems


def wasm_own_problems():
    """The crates of ours that the `wasm` runner is made with (WASM_OWN_CRATES), by the rules of `tls`'s."""
    return path_crate_problems("wasm", WASM, WASM_LOCK, WASM_OWN_CRATES)


# The crates of the repository that the `tls` program is made with, at their folders, and no others: a fixed list, so that a
# dependency that leads out of the repository, or to another crate of ours (a driver, `font`, the other `ring`), is a change of this
# list and is seen in review.
OWN_CRATES = {"nacre-rt": "rt", "nacre-net": "net", "nacre-tlswire": "tlswire", "nacre-ring": "ring", "nacre-sha256": "sha256",
              "abi": "abi", "loader": "loader", "nacre-timerule": "timerule"}
# What the `wasm` runner is made with: `nacre-rt` and what it uses, and `nacre-start` (the bytes of a start block); not the TLS wire crate.
WASM_OWN_CRATES = {**{k: v for k, v in OWN_CRATES.items() if k not in ("nacre-tlswire", "nacre-timerule")}, "nacre-start": "start"}
OWN_PACKAGE_KEYS = {"name", "version", "edition", "description", "license", "publish", "rust-version", "authors", "repository"}
OWN_TABLES = {"package", "lib", "dependencies", "dev-dependencies", "features", "lints"}
OWN_LIB_KEYS = {"name", "test", "bench", "doctest"}


def path_crate_problems(label="tls", folder=None, lock_path=None, crates=None):
    """The eight crates of ours that `tls` is made with (OWN_CRATES; `path` dependencies of `tls/Cargo.toml`, and theirs): each at its
    folder, with `[lib]` of at most a name and test and bench switches (no `path`, no `proc-macro`), no build script, no patch, no
    build-dependency, no `[target]` table, no other table, `publish = false`, a license, and path dependencies only to the others."""
    folder = folder or TLS
    lock_path = lock_path or LOCK
    crates = crates or OWN_CRATES
    problems = []
    lock = tomllib.loads(lock_path.read_text())
    own = {p["name"] for p in lock["package"] if "source" not in p}
    members = set()
    for member in tomllib.loads((folder / "Cargo.toml").read_text()).get("workspace", {}).get("members", []):
        members.add(tomllib.loads((folder / member / "Cargo.toml").read_text())["package"]["name"])
    if own - members != set(crates):
        problems.append(f"{label}/Cargo.lock has crates of ours {sorted(own - members)}, and the list is {sorted(crates)}")
    wanted = {name: (ROOT / home).resolve() for name, home in crates.items()}
    spec = tomllib.loads((folder / "Cargo.toml").read_text()).get("workspace", {}).get("dependencies", {})
    for name, where in wanted.items():
        # (Those that `tls/` names itself; the others are reached by the path dependencies of these.)
        found = spec.get(name)
        if found is not None and (not isinstance(found, dict) or "path" not in found or (folder / found["path"]).resolve() != where):
            problems.append(f"{label}/Cargo.toml: {name} is not the path {where.relative_to(ROOT.resolve())}")
    for name, spec_of in spec.items():
        if isinstance(spec_of, dict) and "path" in spec_of and name not in crates:
            if not (folder / spec_of["path"]).resolve().is_relative_to(folder.resolve()):
                problems.append(f"{label}/Cargo.toml: {name}: a path that is neither in {label}/ nor one of {sorted(crates)}")
    for name, d in wanted.items():
        rel = d.relative_to(ROOT.resolve())
        try:
            m = tomllib.loads((d / "Cargo.toml").read_text())
        except OSError:
            problems.append(f"{rel}: no Cargo.toml")
            continue
        package = m.get("package", {})
        if package.get("name") != name:
            problems.append(f"{rel}/Cargo.toml: the package is {package.get('name')!r}, not {name}")
        for key in set(m) - OWN_TABLES:
            problems.append(f"{rel}/Cargo.toml has [{key}]")
        for key in set(package) - OWN_PACKAGE_KEYS:
            problems.append(f"{rel}/Cargo.toml: package.{key} (a build script, a workspace or another way to change what is built)")
        for key in set(m.get("lib", {})) - OWN_LIB_KEYS:
            problems.append(f"{rel}/Cargo.toml: [lib] {key}")
        if (d / "build.rs").exists():
            problems.append(f"{rel}: a build script")
        if package.get("publish") is not False:
            problems.append(f"{rel}/Cargo.toml: no `publish = false` (cargo-deny's rule for a crate that names another by path)")
        if not package.get("license"):
            problems.append(f"{rel}/Cargo.toml: no license")
        if not (d / "src" / "lib.rs").is_file():
            problems.append(f"{rel}: no src/lib.rs")
        for dep, how in m.get("dependencies", {}).items():
            target = (d / how["path"]).resolve() if isinstance(how, dict) and "path" in how else None
            pkg = how.get("package", dep) if isinstance(how, dict) else dep
            if target is None or wanted.get(pkg) != target:
                problems.append(f"{rel}/Cargo.toml: {dep} is not a path to one of {sorted(crates)}")
        for feature, items in m.get("features", {}).items():
            for item in items:
                if "/" in item and item.split("/")[0].removeprefix("dep:").rstrip("?") not in m.get("dependencies", {}):
                    problems.append(f"{rel}/Cargo.toml: feature {feature} names {item}")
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
            if is_stub and rel == "build.rs" and b == STUB_BUILD.encode():
                if not STUB_NAMES_BUILD.search(ours["Cargo.toml"].decode()):
                    problems.append(f"{d.name}: a stub build.rs that Cargo.toml does not name")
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
    by = needed_by(True)
    want = set().union(*by.values())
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
            if len(f) != 8:
                problems.append(f"MANIFEST.txt: a line of {len(f)} fields: {line[:60]}")
                continue
            listed[(f[0], f[1])] = (f[2], f[3], int(f[4]), int(f[5]), f[6])
            if f[7] != workspaces_of(by, (f[0], f[1])) or (f[3] == "stub") != (f[7] == "-"):
                problems.append(f"MANIFEST.txt: {f[0]} {f[1]} says it is built by {f[7]}; cargo says {workspaces_of(by, (f[0], f[1]))}")
    for k in sorted(set(listed) | set(found)):
        if k not in listed:
            problems.append(f"MANIFEST.txt: {k[0]} {k[1]} is not listed")
        elif k not in found:
            problems.append(f"MANIFEST.txt: {k[0]} {k[1]} is listed and not in the tree")
        else:
            crate_sum, kind, kept, total, tree = listed[k]
            kind2, kept2, total2, tree2 = found[k]
            if (crate_sum, kind, kept, total, tree) != (lock.get(k), kind2, kept2, total2, tree2):
                problems.append(f"MANIFEST.txt: {k[0]} {k[1]} says {listed[k]}, the tree and the lock file say "
                                f"{(lock.get(k), kind2, kept2, total2, tree2)}")
    problems += facts_problems()
    missing_notice = uncarried_notices()
    for m in missing_notice:
        problems.append(f"THIRD-PARTY-NOTICES lacks a copyright notice: {m}")
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    print("verified: every kept file equals the one in the crates.io archive whose SHA-256 is the lock file's")
    print("(the added files of a stub, src/lib.rs and a build.rs its Cargo.toml names, are the text in STUB_LIB); MANIFEST.txt and the layout agree")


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
           "Nacre's own code is Apache-2.0 (LICENSE). The `tls` program and the WebAssembly runner (`wasm/`) are built with",
           "the crates below, which",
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
# AArch64: a floating-point or vector register (v0-v31, q, d, s, and the half and byte views),
# and the instructions of the crypto extensions and the SHA-3 / SM family.
A64_FP_REG = re.compile(r"\b[vqdshb]\d{1,2}\b")
A64_CRYPTO = re.compile(r"^(aes[a-z]*|pmull2?|sha[0-9a-z]*|sm3[a-z0-9]*|sm4[a-z]*|eor3|rax1|xar|bcax)$")
EM_X86_64, EM_AARCH64 = 62, 183


def elf_machine(elf):
    head = Path(elf).read_bytes()[:20]
    if head[:4] != b"\x7fELF" or len(head) < 20:
        sys.exit(f"{elf}: not an ELF file")
    return int.from_bytes(head[18:20], "little")


def find_objdump():
    for name in ("llvm-objdump", "objdump"):
        found = shutil.which(name)
        if found:
            return found
    brew = Path("/opt/homebrew/opt/llvm/bin/llvm-objdump")
    return str(brew) if brew.exists() else None


def scan(elf, softfloat=False):
    """The instructions in an ELF that must not be there, by its machine type: [(address, text)].

    x86-64: a vector register, cpuid, xgetbv. AArch64: with softfloat=True (the target has no
    floating point) any v, q, d, s, h or b register at all; without it, any instruction of the AES,
    PMULL, SHA or SM extensions (the hard-float target has the registers, and the portable code may
    use them for moves; what must not appear is an instruction that only a CPU with the extension
    can run). Fails if the disassembler gave nothing to look at, or the machine is neither."""
    machine = elf_machine(elf)
    if machine not in (EM_X86_64, EM_AARCH64):
        sys.exit(f"{elf}: machine {machine} is neither x86-64 nor AArch64")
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
        ins = m.group(2).strip()
        mnemonic = ins.split()[0]
        if machine == EM_X86_64:
            if VECTOR.search(ins) or mnemonic in FORBIDDEN_MNEMONICS:
                hits.append((m.group(1), ins))
        elif softfloat:
            if A64_FP_REG.search(re.sub(r"<[^>]*>", "", ins.split(None, 1)[1] if " " in ins else "")):
                hits.append((m.group(1), ins))
        elif A64_CRYPTO.match(mnemonic):
            hits.append((m.group(1), ins))
    if count < 1000:
        sys.exit(f"{elf}: only {count} instructions disassembled; the check proves nothing")
    what = {(EM_X86_64, False): "a vector register, cpuid or xgetbv",
            (EM_AARCH64, False): "an AES, PMULL, SHA or SM instruction",
            (EM_AARCH64, True): "a floating-point or vector register"}[(machine, softfloat if machine == EM_AARCH64 else False)]
    print(f"  {Path(elf).name}: {count} instructions, {len(hits)} with {what}")
    return hits


# The portable-backend cfgs (docs/third-party.md): exactly these, in this order, in each of
# the three target tables, and each is a name and a value that the crate it is for reads.
PORTABLE = [
    ("poly1305_backend", "soft", "poly1305"), ("aes_backend", "soft", "aes"), ("polyval_backend", "soft", "polyval"),
    ("chacha20_backend", "soft", "chacha20"), ("sha2_backend", "soft", "sha2"),
    ("curve25519_dalek_backend", "serial", "curve25519-dalek"),
]
PIE = ["-Crelocation-model=pic", "-Clink-arg=-pie", "-Clink-arg=--no-dynamic-linker", "-Clink-arg=--apply-dynamic-relocs"]


def crate_dir(name):
    """The folder of the crate of that name that `tls` is built with: the one version of it, or, when `wasm` needs another version
    of the same crate (sha2 0.10 and 0.11), the one tls/Cargo.lock names."""
    found = [d for d in CRATES.iterdir() if re.fullmatch(re.escape(name) + r"-\d+\.\d+\.\d+.*", d.name)]
    if len(found) > 1:
        tls_versions = {f"{n}-{v}" for (n, v) in tls_lock_versions()}
        found = [d for d in found if d.name in tls_versions]
    return found[0] if len(found) == 1 else None


def tls_lock_versions():
    """{(name, version)} of the registry packages of tls/Cargo.lock."""
    out = set()
    for block in LOCK.read_text().split("[[package]]")[1:]:
        if re.search(r'^source = ', block, re.M):
            out.add((re.search(r'^name = "([^"]+)"', block, re.M).group(1), re.search(r'^version = "([^"]+)"', block, re.M).group(1)))
    return out


def config_problems():
    """The three target tables of tls/.cargo/config.toml must each be exactly PIE and the portable
    cfgs; the name and the value of each cfg must occur in the source of the crate it is for (a
    typo would otherwise do nothing, and nothing would notice); and the crates of ours that
    refuse a build without them must say the same list."""
    cfg = tomllib.loads(CONFIG.read_text())
    want = PIE + [f'--cfg={n}="{v}"' for n, v, _ in PORTABLE]
    problems = []
    for t in BARE:
        got = cfg.get("target", {}).get(t, {}).get("rustflags")
        if got != want:
            problems.append(f"{CONFIG.relative_to(ROOT)}: rustflags of {t} are {got}, not {want}")
    for n, v, crate in PORTABLE:
        d = crate_dir(crate)
        if d is None:
            problems.append(f"{crate}: not in the tree, so {n} cannot be checked")
            continue
        src = "\n".join(p.read_text(errors="replace") for p in d.rglob("*.rs"))
        if n not in src or f'"{v}"' not in src:
            problems.append(f"{n} = {v!r}: not found in the source of {d.name}")
    # The compile_error of our own crates.
    guard = " ".join(f'{n} = "{v}"' for n, v, _ in PORTABLE)
    for rel in ("nacre-tls-provider/src/lib.rs", "nacre-tls/src/lib.rs", "program/src/main.rs"):
        text = re.sub(r"\s+", " ", re.sub(r",\s*", " ", (TLS / rel).read_text()))
        if guard not in text or "compile_error!" not in text:
            problems.append(f"tls/{rel}: no compile_error! for a build without {guard}")
    return problems


def wasm_config_problems():
    """wasm/.cargo/config.toml is exactly this (comments aside): the source of the vendored tree, no network, the flags of a program
    for the two bare targets. Nothing else may be set there."""
    want = {"source": {"crates-io": {"replace-with": "nacre-third-party"}, "nacre-third-party": {"directory": "../third_party/crates"}},
            "net": {"offline": True},
            "target": {t: {"rustflags": PIE} for t in WASM_TARGETS}}
    got = tomllib.loads((WASM / ".cargo" / "config.toml").read_text())
    return [] if got == want else [f"wasm/.cargo/config.toml is {got}, not {want}"]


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


# What the program must contain, as pieces of the symbol names of its (v0-mangled) code, which
# do not change with the optimiser's choices of names for the same functions: one or more for
# each primitive and each library the `tls` program is made of. A count of symbols would not say
# that a primitive had gone; this does.
#
# What it proves, and what it does not: that the *program* has the code of each primitive and library, and
# that a build which loses one (a cfg, a feature, a dependency that is cut) is noticed. It does not prove that
# the client *uses* a primitive: the known-answer runner (`nacre_tls_provider::kat`, which the program calls)
# pulls in every primitive by itself, so a client that stopped calling one would still pass this. That the
# client uses each is shown by the host tests (tls-host): every suite and group is negotiated, and ECDSA P-256 and
# P-384 and RSA certificate chains and CertificateVerify are on paths of handshakes (with an RSA end certificate the
# CertificateVerify is RSA-PSS, as TLS 1.3 asks). PSS signatures *on certificates* are not in those chains.
EXPECTED_SYMBOLS = {
    "RSA-PSS verification": ["3rsa3pss16decode_signature", "emsa_pss_verify_pre"],
    "RSA PKCS#1 verification": ["nacre_tls_provider6verify3rsa"],
    "P-256 ECDH": ["elliptic_curve4ecdh14diffie_hellman"],
    "ECDSA P-256 and P-384 verification": ["5ecdsa17ECDSA_P256_SHA256", "5ecdsa17ECDSA_P384_SHA384"],
    "X25519": ["x25519_dalek"],
    "AES-GCM": ["Aes256Gcm"],
    "ChaCha20-Poly1305": ["chacha20poly1305"],
    "SHA-2 and HMAC": ["nacre_tls_provider4hmac3Key"],
    "HKDF (rustls)": ["HkdfExpanderUsingHmac16expand_unchecked"],
    "rustls": ["rustls6client", "rustls6crypto5tls13"],
    "webpki (path building, name check)": ["6webpki3der14nested_limited"],
    "our driver and our refusals": ["6driver3get", "5Drive3map"],
    "the known-answer runner": ["nacre_tls_provider3kat"],
}
# Text that is in the program because the real authorities are (webpki-roots): subjects of a few
# of them, as DER holds them.
EXPECTED_ROOTS = [b"ISRG Root X1", b"DigiCert Global Root G2", b"GlobalSign", b"Amazon Root CA 1"]


def program_problems(elf, label):
    """The program has every symbol of EXPECTED_SYMBOLS and carries the roots."""
    tool = shutil.which("llvm-nm") or shutil.which("nm")
    out = subprocess.run([tool, str(elf)], capture_output=True, text=True).stdout
    problems = []
    for what, pieces in EXPECTED_SYMBOLS.items():
        for piece in pieces:
            if piece not in out:
                problems.append(f"{label}: no symbol with {piece!r} ({what}); the program no longer calls it")
    blob = Path(elf).read_bytes()
    for name in EXPECTED_ROOTS:
        if name not in blob:
            problems.append(f"{label}: the roots are not in the program ({name.decode()})")
    return problems


def same_as_shipped(target, target_dir):
    """Builds the program as plain cargo does in tls/ and as kernel/build.rs does (flags, release profile and compiler as variables, an
    empty RUSTC_WRAPPER, a linker script), both with `cargo rustc` and the linker script, and compares the two files."""
    script = ROOT / "user" / "user.ld"
    flags = tomllib.loads(CONFIG.read_text())["target"][target]["rustflags"]
    profile = tomllib.loads((TLS / "Cargo.toml").read_text())["profile"]["release"]
    rustc = subprocess.run(["rustup", "which", "rustc"], cwd=TLS, env=clean_env(), capture_output=True, text=True).stdout.strip() or "rustc"
    shipped = {"CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags), "RUSTC": rustc, "RUSTC_WRAPPER": "",
               "CARGO_PROFILE_RELEASE_PANIC": str(profile["panic"]), "CARGO_PROFILE_RELEASE_LTO": str(profile["lto"]).lower(),
               "CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS": str(profile["overflow-checks"]).lower()}
    files = {}
    for name, extra in (("plain", {}), ("shipped", shipped)):
        env = clean_env()
        env.update(extra)
        env["CARGO_TARGET_DIR"] = str(target_dir / ("same-" + name))
        r = subprocess.run(["cargo", "rustc", "--locked", "--offline", "--release", "--target", target, "-p", "nacre-tls-program", "--bin", PROGRAM,
                            "--", f"-Clink-arg=-T{script}"], cwd=TLS, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        built = target_dir / ("same-" + name) / target / "release" / PROGRAM
        if r.returncode != 0 or not built.is_file():
            print(r.stdout[-2000:])
            return [f"{target}: the {name} build for the comparison failed"]
        files[name] = built.read_bytes()
    if files["plain"] != files["shipped"]:
        return [f"{target}: plain cargo and the build of kernel/build.rs give different files ({len(files['plain'])} and {len(files['shipped'])} bytes)"]
    print(f"{target}: plain cargo and the kernel's build give the same file ({len(files['plain'])} bytes)")
    return []


def build_check(scan_elf, softfloat, part=None):
    if scan_elf:
        hits = scan(Path(scan_elf), softfloat)
        for h in hits[:20]:
            print("  ", *h)
        sys.exit(1 if hits else 0)
    problems = (config_problems() + wasm_config_problems() + local_checksum_problems() + outside_config_problems()
                + outside_config_problems(WASM))
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    print("compiler:", check_compiler(clean_env()))
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target" / "third-party")
    # Without LTO the precompiled `core` is linked as it is, and it is not position independent, so
    # a PIE link of it fails on aarch64 whatever the crates do; those two builds are about what
    # the crates compile to, and take the portable-backend cfgs of the config and nothing else.
    cfgs = [f for f in tomllib.loads(CONFIG.read_text())["target"][BARE[0]]["rustflags"] if f.startswith("--cfg=")]
    only_cfgs = {"CARGO_ENCODED_RUSTFLAGS": "\x1f".join(cfgs)}
    variants = [("release (the repository's profile: lto, panic=abort, overflow checks)", ["--release"], {}),
                ("release without LTO, cfgs only", ["--release"], dict(only_cfgs, CARGO_PROFILE_RELEASE_LTO="false")),
                ("debug, cfgs only", [], only_cfgs)]
    # A part of the targets, for CI's jobs at once: every N'th from the I'th.
    bare = BARE
    if part:
        index, count = (int(n) for n in part.split("/"))
        bare = BARE[index - 1::count] if 1 <= index <= count else []
        if not bare:
            sys.exit(f"build-check: no target in part {part}")
    for target in bare:
        for title, flags, extra in variants:
            env = clean_env()
            env.update(extra)
            env["CARGO_TARGET_DIR"] = str(target_dir)
            label = f"{target}, {title}"
            print(label)
            r = subprocess.run(["cargo", "build", "--locked", "--target", target, "-p", "nacre-tls-program"] + flags, cwd=TLS,
                               env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            if r.returncode != 0:
                print(r.stdout[-3000:])
                problems.append(f"{label}: the build failed")
                continue
            if re.search(r"Downloading|Downloaded|Updating (crates\.io|git)", r.stdout):
                problems.append(f"{label}: the build fetched something")
            elf = target_dir / target / ("release" if "--release" in flags else "debug") / PROGRAM
            if not elf.is_file():
                problems.append(f"{label}: no program at {elf}")
                continue
            want = EM_X86_64 if target.startswith("x86_64") else EM_AARCH64
            if elf_machine(elf) != want:
                problems.append(f"{label}: the program is for another machine")
            for addr, ins in scan(elf, softfloat=target.endswith("softfloat"))[:10]:
                problems.append(f"{label}: {addr}: {ins}")
            problems += program_problems(elf, label)
        # The program that ships is built by kernel/build.rs, with these variables over the files and `cargo rustc` for the linker script
        # of the system's programs; the one that is scanned above is built by plain cargo. They must be the same file.
        problems += same_as_shipped(target, target_dir)
        # A build that loses the cfgs (a RUSTFLAGS in the environment replaces the config's) must not build.
        env = clean_env()
        env["RUSTFLAGS"] = "-Cpanic=abort"
        env["CARGO_TARGET_DIR"] = str(target_dir / "lost-cfgs")
        r = subprocess.run(["cargo", "build", "--locked", "--release", "--target", target, "-p", "nacre-tls-program"], cwd=TLS,
                           env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        if r.returncode == 0 or "portable-backend cfgs" not in r.stdout:
            problems.append(f"{target}: a build with a RUSTFLAGS that replaces the config's was not refused by our compile_error!")
        else:
            print(f"{target}: a build that lost the cfgs is refused")
    if problems:
        print("\n".join("PROBLEM: " + p for p in problems))
        sys.exit(1)
    print(f"build-check: the program links for {', '.join(bare)}, three ways each, from the tree alone;")
    print("x86-64 has no vector register, no cpuid, no xgetbv; AArch64 softfloat has no floating-point or vector")
    print("register, AArch64 with floating point has no AES, PMULL, SHA or SM instruction;")
    print("every primitive and library of EXPECTED_SYMBOLS is in the program, with the roots;")
    print("a build that loses a portable-backend cfg is refused")


def test_download():
    """Breaks and a server's own errors are tried again, up to the limit; a 404 is not."""
    real = urllib.request.urlopen, time.sleep
    req = urllib.request.Request("https://example.invalid/x")
    http_error = lambda code: urllib.error.HTTPError(req.full_url, code, "x", {}, None)
    broken = urllib.error.URLError("EOF occurred in violation of protocol")

    def run(answers):
        """What comes of these answers in turn, and how many were used."""
        used, waits = [], []

        def urlopen(_req, timeout):
            used.append(answers[len(used)])
            if isinstance(used[-1], Exception):
                raise used[-1]
            return io.BytesIO(used[-1])
        urllib.request.urlopen, time.sleep = urlopen, waits.append
        try:
            return download(req), len(used), waits
        except (OSError, http.client.HTTPException) as e:
            return e, len(used), waits
        finally:
            urllib.request.urlopen, time.sleep = real

    with contextlib.redirect_stderr(io.StringIO()):
        assert run([b"a"]) == (b"a", 1, [])
        assert run([broken, http_error(503), http.client.IncompleteRead(b""), b"a"]) == (b"a", 4, [5, 10, 20])
        assert run([broken] * 9)[:2] == (broken, 4)
        e, used, waits = run([http_error(404), b"a"])
        assert e.code == 404 and used == 1 and not waits


def self_test():
    # CI's parts of `build-check` are all of the targets.
    ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text()
    listed = re.findall(r"links (\d+)/(\d+)", re.search(r"^ *what: \[(.*)\]$", ci, re.MULTILINE)[1])
    assert listed == [(str(i), str(len(BARE))) for i in range(1, len(BARE) + 1)], f"ci.yml's parts of build-check: {listed}"
    test_download()
    for text in ('[alias]\nx = "y"', '[build]\njobs = 2', '[target.aarch64-unknown-none-softfloat]\nrunner = "r"', '[profile.dev]\ndebug = 0',
                 '[net]\noffline = true', '[build]\nrustc-wrapper = "x"\ntarget-dir = "y"', '[registries.a]\nindex = "u"', '[registry]\ndefault = "a"'):
        assert not harmless_config(tomllib.loads(text)), text
    for text in ('target.x86_64-unknown-none.rustflags = ["-Ctarget-cpu=haswell"]', '[target.x86_64-unknown-none]\nrustflags = []',
                 '[build]\nrustflags = ["-C"]', '[build]\nrustc = "x"', 'build = { rustc-workspace-wrapper = "x" }', '[build]\nrustc-workspace-wrapper = "x"', '[profile.release]\nopt-level = 0',
                 'profile.release.opt-level = 0', '[env]\nRUSTC_BOOTSTRAP = "1"', '[patch.crates-io]\nx = { path = "y" }',
                 'paths = ["x"]', 'include = ["x"]', '[source.crates-io]\nreplace-with = "x"', '[unstable]\nx = 1',
                 "[target.'cfg(unix)']\nrunner = \"x\"", '[target."x86_64-unknown-none"]\nlinker = "x"'):
        assert harmless_config(tomllib.loads(text)), text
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
    assert A64_FP_REG.search("fmov d0, x1") and A64_FP_REG.search("ldr q3, [x0]") and A64_FP_REG.search("add v1.4s, v2.4s, v3.4s")
    assert not A64_FP_REG.search("add x0, x1, #0x1d") and not A64_FP_REG.search("ldr x0, [sp, #16]")
    assert A64_CRYPTO.match("aese") and A64_CRYPTO.match("pmull2") and A64_CRYPTO.match("sha256h") and not A64_CRYPTO.match("add")
    print("self-test ok")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", nargs="?", choices=["vendor", "verify", "notices", "build-check"])
    ap.add_argument("--cache", type=Path, default=None, help="a folder of .crate files, filled as they are fetched")
    ap.add_argument("--list-pruned", action="store_true")
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--scan", help="build-check: only look at this ELF (x86-64 or AArch64, by its machine type)")
    ap.add_argument("--softfloat", action="store_true", help="with --scan, an AArch64 ELF for the softfloat target")
    ap.add_argument("--part", metavar="I/N", help="build-check: only the targets of part I of N")
    ap.add_argument("--toolchain", help="a rustup toolchain NAME for a local build, of the compiler tls/rust-toolchain.toml names "
                    "(the compiler is checked either way)")
    ap.add_argument("--self-test", action="store_true")
    a = ap.parse_args()
    global TOOLCHAIN_OVERRIDE
    TOOLCHAIN_OVERRIDE = a.toolchain
    if a.self_test:
        return self_test()
    if a.command == "vendor":
        vendor(a.cache)
    elif a.command == "verify":
        verify(a.cache, a.list_pruned)
    elif a.command == "notices":
        notices(a.check)
    elif a.command == "build-check":
        build_check(a.scan, a.softfloat, a.part)
    else:
        ap.print_help()
        sys.exit(2)


if __name__ == "__main__":
    main()
