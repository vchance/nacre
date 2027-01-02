#!/usr/bin/env python3
"""`std` for Nacre (docs/plan-rust-std.md, S0 and S1).

The library source is the `rust-src` component of the release that
rust-std/rust-toolchain.toml names. It is checked against a digest of the whole
tree, copied to target/rust-std/library, edited in the places below (each found
exactly once, or nothing is built) and given the files of rust-std/sys/. No
library source is in the repository.

  rust-std.py prepare          make the copy
  rust-std.py build [DIR ...]  make the copy and build the program in DIR
                               (rust-std/hello; further words go to cargo);
                               prints the program's path
  rust-std.py verify [--tests] builds every program of rust-std/ (the test programs only with --tests); each outside
                               crate compiled is the archive crates.io has, by
                               the lock files
  rust-std.py deny             cargo-deny, by rust-std/deny.toml: the advisories
                               of the library's lock and, for every program, its
                               advisories, licences, bans and sources
  rust-std.py notices DIR OUT  build the program in DIR and write the licence texts of every outside crate it compiled, and of the
                               standard library, to the file OUT; a crate with no licence file ends it
  rust-std.py digest           the digest of rust-src's library/ (to raise the pin)
  rust-std.py self-test        the checks of this script on made-up builds

A program is a folder directly in rust-std/ with a Cargo.toml and a Cargo.lock.
Before anything of it is compiled, what cargo would compile is held to lists:
from crates.io, std's own crates (rust-std/crates.txt) for std and, for the
program, those of its own crates.txt and no others; from folders, the program's,
the prepared library's and those of PATH_CRATES. A program folder has no cargo
configuration, toolchain file or deny.toml of its own, and the cargo
configuration from above rust-std/ changes nothing of what is built or how.
"""

import contextlib
import fcntl
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.parse
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HOME = os.path.join(ROOT, "rust-std")
OUT = os.path.join(ROOT, "target", "rust-std")
COPY = os.path.join(OUT, "library")
# The file's name is the target's, as build scripts read it: `target-lexicon`, which Cranelift and Wasmtime use,
# refuses an unknown system (`x86_64-unknown-nacre`) and takes an unknown vendor. `target_os` is "nacre" either way.
TARGET = os.path.join(HOME, "x86_64-nacre-none.json")
# The digest of the pinned release's library/, and the outside crates its
# build compiles: name, version, licence (their checksums are in the library's
# Cargo.lock, which the digest covers). A program's own are in its crates.txt,
# and their checksums in its Cargo.lock.
DIGEST = os.path.join(HOME, "library.sha256")
CRATES = os.path.join(HOME, "crates.txt")
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
# The one set of rules `deny` goes by.
DENY = os.path.join(HOME, "deny.toml")
# The crates of this repository a program may depend on by path: name, folder.
PATH_CRATES = {"abi": "abi"}
# A program whose crates from crates.io are each at the version of another lock file, so that the two build one source:
# `translate` and the compiler tool on Linux, whose output it must give byte for byte.
PINNED_WITH = {"translate": "wasm-tools/Cargo.lock"}
# The crates of such a program that the other has not, each by name, version and checksum: none may be part of what it
# makes. `talc` is the heap of `translate` (its src/heap.rs).
OWN = {"translate": {("talc", "4.4.3", "a3ae828aa394de34c7de08f522d1b86bd1c182c668d27da69caadda00590f26d")}}
# What deny.toml here may say that the repository's does not, or leave out: (table, key). `targets` is left out so that
# no crate is left out for the system it is for.
DENY_DIFFERS = [("graph", "targets")]
# What the repository's own .cargo/config.toml sets for its kernel, and `scripts/third-party.py` would not let by: a
# flag of a target nothing here is built for.
ROOT_MAY_SET = ["target.aarch64-unknown-none-softfloat.rustflags"]

NACRE = 'target_os = "nacre"'
# The test targets of rust-std/std-tests that are one module of another crate's tests: name, (crate, what precedes the module).
TESTS_OUT = os.path.join(OUT, "std-tests")
WRAPPED = {"alloc_io": ("alloctests", "extern crate alloc;\n"), "core_io": ("coretests", "")}


def arm(module, use="pub use"):
    return f'    {NACRE} => {{\n        mod nacre;\n        {use} nacre::*;\n    }}\n'


def fallback(use="pub use"):
    return f'    _ => {{\n        mod unsupported;\n        {use} unsupported::*;'


# (file below library/std, what is there exactly once, what replaces it)
EDITS = [
    ("build.rs", '|| target_os == "vexos"\n', '|| target_os == "vexos"\n        || target_os == "nacre"\n'),
    # Filled in below: its selector re-exports with `self::`.
    None,
    ("src/sys/alloc/mod.rs", '        use zkvm as imp;\n    }\n',
     f'        use zkvm as imp;\n    }}\n    {NACRE} => {{\n        mod nacre;\n        use nacre as imp;\n    }}\n'),
    ("src/sys/stdio/mod.rs", fallback(), arm("stdio") + fallback()),
    ("src/sys/args/mod.rs", fallback(), arm("args") + fallback()),
    # `Instant` is ours, `SystemTime` is not there.
    ("src/sys/time/mod.rs", '    target_os = "windows" => {\n        mod windows;\n',
     f'    {NACRE} => {{\n        mod nacre;\n        #[expect(unused)]\n        mod unsupported;\n\n        mod imp {{\n'
     '            pub use super::nacre::Instant;\n            pub use super::unsupported::{SystemTime, UNIX_EPOCH};\n'
     '        }\n    }\n    target_os = "windows" => {\n        mod windows;\n'),
    ("src/sys/args/mod.rs", '    target_os = "xous",\n))]\nmod common;', f'    target_os = "xous",\n    {NACRE},\n))]\nmod common;'),
    # libtest starts a thread for each test unless the platform has none: Nacre has none (S3), so the tests of
    # rust-std/std-tests run one after another on the main thread.
    # `-Zunstable-options` (`--force-run-in-process`, which keeps the tests in the program: there are no processes) is taken
    # on a nightly, or with `RUSTC_BOOTSTRAP` in the environment, which Nacre's programs have none of.
    ("../test/src/cli.rs", "cfg!(enable_unstable_features);", 'cfg!(enable_unstable_features) || cfg!(target_os = "nacre");'),
    ("../test/src/lib.rs", '&& !cfg!(target_os = "uefi");', '&& !cfg!(target_os = "uefi")\n                && !cfg!(target_os = "nacre");'),
    ("src/sys/exit.rs", '        target_os = "xous" => crate::os::xous::ffi::exit(code as u32),\n',
     f'        target_os = "xous" => crate::os::xous::ffi::exit(code as u32),\n        {NACRE} => crate::sys::pal::sys::exit(code),\n'),
    # The generator the shell lends (`rust-std/sys/random.rs`): `fill_bytes` from it, `HashMap`'s keys from it or, without it, from addresses.
    ("src/sys/random/mod.rs", '    any(\n        all(target_family = "wasm", target_os = "unknown"),\n        target_os = "xous",',
     f'    {NACRE} => {{\n        mod nacre;\n        pub use nacre::{{fill_bytes, hashmap_random_keys}};\n    }}\n    any(\n        all(target_family = "wasm", target_os = "unknown"),\n        target_os = "xous",'),
    ("src/sys/random/mod.rs", '\n    target_os = "l4re",\n)))]', f'\n    target_os = "l4re",\n    {NACRE},\n)))]'),
    # `errno` is C's (`posix-logic/src/errno.rs`), so that `std::fs` says what C says.
    ("src/sys/io/error/mod.rs", '    any(target_os = "vexos", target_family = "wasm"',
     f'    {NACRE} => {{\n        mod nacre;\n        pub use nacre::*;\n    }}\n    any(target_os = "vexos", target_family = "wasm"'),
    # Files (S2); the working folder is `/` and there is no other.
    ("src/sys/fs/mod.rs", '    target_os = "vexos" => {\n        mod vexos;\n        use vexos as imp;\n    }\n',
     f'    {NACRE} => {{\n        mod nacre;\n        use nacre as imp;\n    }}\n    target_os = "vexos" => {{\n        mod vexos;\n        use vexos as imp;\n    }}\n'),
    ("src/sys/paths/mod.rs", '    target_os = "uefi" => {\n        mod uefi;\n        use uefi as imp;\n    }\n',
     f'    {NACRE} => {{\n        mod nacre;\n        #[expect(dead_code)]\n        mod unsupported;\n        mod imp {{\n            pub use super::nacre::{{chdir, getcwd, temp_dir}};\n            pub use super::unsupported::{{\n                JoinPathsError, SplitPaths, SplitPathsRef, current_exe, home_dir, join_paths, split_paths,\n                split_paths_ref,\n            }};\n        }}\n    }}\n    target_os = "uefi" => {{\n        mod uefi;\n        use uefi as imp;\n    }}\n'),
    # One thread, so thread locals are statics.
    ("src/sys/thread_local/mod.rs", '        target_os = "vexos",\n    ) => {\n        mod no_threads;',
     f'        target_os = "vexos",\n        {NACRE},\n    ) => {{\n        mod no_threads;'),
    ("src/sys/thread_local/mod.rs", '            target_os = "vexos",\n        ) => {\n            pub(crate) fn enable() {',
     f'            target_os = "vexos",\n            {NACRE},\n        ) => {{\n            pub(crate) fn enable() {{'),
    # `std::os::nacre`.
    ("src/os/mod.rs", '#[cfg(target_os = "motor")]\npub mod motor;\n',
     f'#[cfg(target_os = "motor")]\npub mod motor;\n#[cfg({NACRE})]\npub mod nacre;\n'),
    ("src/sys/env_consts.rs", '#[cfg(target_os = "zkvm")]\npub mod os {',
     f'#[cfg({NACRE})]\npub mod os {{\n' + "".join(
         f'    pub const {name}: &str = "{value}";\n' for name, value in (
             ("FAMILY", ""), ("OS", "nacre"), ("DLL_PREFIX", "lib"), ("DLL_SUFFIX", ".so"), ("DLL_EXTENSION", "so"),
             ("EXE_SUFFIX", ""), ("EXE_EXTENSION", "")))
     + '}\n\n#[cfg(target_os = "zkvm")]\npub mod os {'),
    # One thread, though the target has atomics: `std`'s single-threaded
    # pieces refuse that unless excused, as VEXos is. Threads are S3.
    *((f"src/sys/{name}/no_threads.rs", 'not(target_os = "vexos"),', f'not(any(target_os = "vexos", {NACRE})),')
      for name in ("sync/condvar", "sync/mutex", "sync/once", "sync/rwlock", "thread_local")),
]
_PAL = "    _ => {\n        mod unsupported;\n        pub use self::unsupported::*;"
EDITS[1] = ("src/sys/pal/mod.rs", _PAL,
            f"    {NACRE} => {{\n        mod nacre;\n        pub use self::nacre::*;\n    }}\n" + _PAL)

# (from the repository, to below library/std/src/sys)
FILES = [
    ("rust-std/sys/pal.rs", "pal/nacre/mod.rs"),
    ("rust-std/sys/sys.rs", "pal/nacre/sys.rs"),
    ("abi/src/lib.rs", "pal/nacre/abi.rs"),
    ("start/src/lib.rs", "pal/nacre/start.rs"),
    ("start/src/wasm.rs", "pal/nacre/start/wasm.rs"),
    ("start/src/translation_most.rs", "pal/nacre/start/translation_most.rs"),
    ("rt/src/blocks.rs", "pal/nacre/blocks.rs"),
    ("rust-std/sys/alloc.rs", "alloc/nacre.rs"),
    ("rust-std/sys/stdio.rs", "stdio/nacre.rs"),
    ("rust-std/sys/args.rs", "args/nacre.rs"),
    ("rust-std/sys/time.rs", "time/nacre.rs"),
    ("rust-std/sys/os.rs", "../os/nacre.rs"),
    # Files (S2): `std::fs` and what it stands on. `posix.rs` is the module that holds the copies of PORTED.
    ("rust-std/sys/fs.rs", "fs/nacre.rs"),
    ("rust-std/sys/io_error.rs", "io/error/nacre.rs"),
    ("rust-std/sys/paths.rs", "paths/nacre.rs"),
    ("rust-std/sys/random.rs", "random/nacre.rs"),
    ("rust-std/sys/rt.rs", "pal/nacre/rt.rs"),
    ("rust-std/sys/session.rs", "pal/nacre/session.rs"),
    ("rust-std/sys/posix.rs", "pal/nacre/posix/mod.rs"),
]
# (from the repository, to below library/std/src/sys/pal/nacre, how its paths are made over). The C library's own
# source, taken whole so that `std::fs` and C answer alike; `scripts/rust-std.py` only turns each crate's paths into
# module paths (`port`). `posix` is the folder of the copies of `posix-logic`, the file service's protocol and the
# stick reader's client.
PORTED = [
    ("posix-logic/src/errno.rs", "posix/errno.rs", "posix"),
    ("posix-logic/src/files.rs", "posix/files.rs", "posix"),
    ("posix-logic/src/notes.rs", "posix/notes.rs", "posix"),
    ("posix-logic/src/path.rs", "posix/path.rs", "posix"),
    ("files/src/proto.rs", "posix/proto.rs", "posix"),
    ("stick/src/lib.rs", "posix/stick/mod.rs", "stick"),
    ("stick/src/client.rs", "posix/stick/client.rs", "posix"),
    ("rt/src/slots.rs", "slots.rs", "rt"),
    ("rt/src/guarded.rs", "guarded.rs", "rt"),
]
# Two constants of this file are taken into `std` too.
PLACE = "loader/src/place.rs"
# Every file of the repository that goes into `std` or into a program from outside rust-std/, or that a check here reads
# (scripts/ci-changed.py).
COPIED = [name for name, _ in FILES] + [name for name, _, _ in PORTED] + [PLACE, "abi/Cargo.toml", "wasm/engine/src/config.rs", "wasm/engine/src/kind.rs", *PINNED_WITH.values()]


# What may pass to rustup and cargo, as the build of `tls` (kernel/build.rs, TLS_ENV): nothing else of the caller's can
# choose another compiler or other flags than the pinned ones.
PASS = ("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "TMPDIR")


def environment():
    env = {name: os.environ[name] for name in PASS if name in os.environ}
    # The toolchain is installed by `rust_src`, and nothing else installs one.
    env["RUSTUP_AUTO_INSTALL"] = "0"
    # Over `build.rustc-wrapper` of any configuration: nothing stands between cargo and the compiler.
    env["RUSTC_WRAPPER"] = ""
    # No crate compiles C: a build script that tried would fail (as for wasm/, docs/third-party.md). The C and C++
    # compilers a build script finds by these.
    env["CC"] = env["CXX"] = "/bin/false"
    return env


def beside(name):
    """scripts/`name`.py as a module."""
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), os.path.join(ROOT, "scripts", name + ".py"))
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(module)
    return module


def check_config(folder=HOME, root=ROOT):
    """Every cargo configuration that would apply to a build below `folder`:
    those of the folders above it and of CARGO_HOME. Each may change nothing of
    what is built or how, by the rule for tls/ and wasm/
    (`harmless_config` of scripts/third-party.py). The repository's own, `root`'s,
    is judged too, and may set ROOT_MAY_SET."""
    import tomllib

    harmless_config = beside("third-party").harmless_config
    own = [os.path.join(root, ".cargo", "config.toml")]
    # A worktree is below its main checkout, whose configuration applies too.
    if "/.claude/worktrees/" in root:
        own.append(os.path.join(root.split("/.claude/worktrees/")[0], ".cargo", "config.toml"))
    above = [os.path.realpath(folder)]
    while os.path.dirname(above[-1]) != above[-1]:
        above.append(os.path.dirname(above[-1]))
    folders = [os.path.join(at, ".cargo") for at in above]
    home = os.environ.get("CARGO_HOME") or os.path.join(os.path.expanduser("~"), ".cargo")
    # cargo would take a relative one from the folder it runs in, which is not the folder looked at here.
    if not os.path.isabs(home):
        raise SystemExit(f"CARGO_HOME is {home!r}: it must be an absolute path")
    folders.append(home)
    for at in folders:
        for name in ("config.toml", "config"):
            path = os.path.join(at, name)
            if not os.path.isfile(path):
                continue
            try:
                found = harmless_config(tomllib.loads(read(path)))
            except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as why:
                raise SystemExit(f"{path}: cannot be read with certainty: {why}") from None
            if os.path.realpath(path) in map(os.path.realpath, own):
                found = [key for key in found if key not in ROOT_MAY_SET]
            if found:
                raise SystemExit(f"{path} sets {', '.join(found)}, which may change what a program of rust-std/ is made with")


@contextlib.contextmanager
def locked():
    """One at a time: the copy of the library is deleted and made again."""
    os.makedirs(OUT, exist_ok=True)
    with open(os.path.join(OUT, "lock"), "w") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        yield


def rust_src():
    """rust-src's library/ of the pinned release, installed if it is not."""
    env = environment()
    subprocess.run(["rustup", "toolchain", "install"], cwd=HOME, env=env, check=True, stdout=sys.stderr)
    sysroot = subprocess.run(["rustc", "--print", "sysroot"], cwd=HOME, env=env, check=True,
                             capture_output=True, text=True).stdout.strip()
    library = os.path.join(sysroot, "lib", "rustlib", "src", "rust", "library")
    if not os.path.isfile(os.path.join(library, "Cargo.lock")):
        raise SystemExit(f"no rust-src at {library}")
    return library


def digest(tree):
    """One SHA-256 over every file of `tree`: its path and its SHA-256."""
    lines = []
    for folder, folders, files in os.walk(tree):
        for name in files + [f for f in folders if os.path.islink(os.path.join(folder, f))]:
            path = os.path.join(folder, name)
            if os.path.islink(path):
                raise SystemExit(f"rust-src has a link, which is not expected: {path}")
            with open(path, "rb") as f:
                lines.append(f"{hashlib.sha256(f.read()).hexdigest()}  {os.path.relpath(path, tree)}\n")
    lines.sort(key=lambda line: line.split("  ", 1)[1])
    return hashlib.sha256("".join(lines).encode()).hexdigest()


def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def port(text, kind):
    """A crate's source as a module of `std`: its inner attributes have no place in one, and the paths of the crates it
    names are those of the modules the copies are (`PORTED`). 'alloc' is `std`'s own `crate::`, so it goes last."""
    text = re.sub(r"(?m)^#!\[[^\n]*\]\n", "", text)
    text = re.sub(r"(?m)^extern crate alloc;\n", "", text)
    if kind == "rt":
        text = re.sub(r"\bcrate::(Error|has_recovery|recover)\b", r"super::rt::\1", text)
        text = re.sub(r"\babi::", "super::abi::", text)
    else:
        text = re.sub(r"\bnacre_files::proto\b", "super::proto", text)
        text = re.sub(r"\bnacre_stick::", "super::stick::", text)
        text = re.sub(r"\bcrate::", "self::" if kind == "stick" else "super::", text)
    return re.sub(r"\balloc::", "crate::", text)


def prepare():
    source = rust_src()
    shutil.rmtree(COPY, ignore_errors=True)
    shutil.copytree(source, COPY, symlinks=True)
    # The copy is what is compiled, so it is what is held to the pin.
    want, have = read(DIGEST).split()[0], digest(COPY)
    if want != have:
        raise SystemExit(f"rust-src's library is not the pinned one: digest {have}, pinned {want}")
    std = os.path.join(COPY, "std")
    for name, old, new in EDITS:
        path = os.path.join(std, name)
        text = read(path)
        if text.count(old) != 1:
            raise SystemExit(f"std/{name}: expected once, found {text.count(old)} times: {old!r}")
        write(path, text.replace(old, new))
    sys_dir = os.path.join(std, "src", "sys")
    for name, to in FILES:
        # A crate's own `no_std` has no place in a module of `std`.
        write(os.path.join(sys_dir, to), re.sub(r"(?m)^#!\[no_std\]\n", "", read(os.path.join(ROOT, name))))
    for name, to, kind in PORTED:
        write(os.path.join(sys_dir, "pal", "nacre", to), port(read(os.path.join(ROOT, name)), kind))
    place = read(os.path.join(ROOT, PLACE))
    consts = [re.search(rf"(?m)^(?:pub )?const {name}: [^\n]*;$", place) for name in ("BLOCK", "MAGIC")]
    if not all(consts):
        raise SystemExit(f"{PLACE}: BLOCK or MAGIC is not where it was")
    write(os.path.join(sys_dir, "pal", "nacre", "consts.rs"),
          f"//! From `{PLACE}`.\n" + "".join(f"pub {c[0].removeprefix('pub ')}\n" for c in consts))
    # The test targets that are made of a library's test folder (rust-std/std-tests): what the folder's own `lib.rs` says of
    # features, and its `io` module, taken from the copy as it is.
    shutil.rmtree(TESTS_OUT, ignore_errors=True)
    for name, (crate, extra) in WRAPPED.items():
        features = re.findall(r"(?m)^#!\[feature\([^\n]*\)\]$", read(os.path.join(COPY, crate, "tests", "lib.rs")))
        if not features:
            raise SystemExit(f"{crate}/tests/lib.rs: no feature lines")
        write(os.path.join(TESTS_OUT, name + ".rs"),
              f"//! `{crate}/tests/io` of the pinned library, as it is (made by scripts/rust-std.py).\n"
              "#![allow(internal_features, unused)]\n" + "\n".join(features) + "\n" + extra
              + f'#[path = "{os.path.join(COPY, crate, "tests", "io", "mod.rs")}"]\nmod io;\n')


def programs(home=HOME):
    """The program folders of `home`. Refused, before anything runs: what would
    change how cargo, rustup or cargo-deny behave there, and a program that is
    not a folder directly in `home`, which `verify` and `deny` would miss, or
    whose manifest names a workspace elsewhere."""
    import tomllib

    found = []
    for at, folders, files in os.walk(home):
        names = set(folders) | set(files)
        inside = os.path.relpath(at, home)
        for name in sorted(names):
            if os.path.islink(os.path.join(at, name)):
                raise SystemExit(f"{os.path.join(at, name)}: no links in rust-std/")
        # Beside the programs, the pin (rust-toolchain.toml) and the rules (deny.toml) are ours.
        refused = {".cargo", "rust-toolchain"} | (set() if inside == "." else {"rust-toolchain.toml", "deny.toml"})
        for name in sorted(names & refused):
            raise SystemExit(f"{os.path.join(at, name)}: rust-std/ takes no such file or folder")
        if "Cargo.toml" in files:
            if inside == "." or os.sep in inside:
                raise SystemExit(f"{at}: a program is a folder directly in rust-std/")
            manifest = os.path.join(at, "Cargo.toml")
            try:
                package = tomllib.loads(read(manifest)).get("package", {})
            except tomllib.TOMLDecodeError as why:
                raise SystemExit(f"{manifest} cannot be read: {why}") from None
            if "workspace" in package:
                # Its lock file, patches and profiles would be that workspace's.
                raise SystemExit(f"{manifest}: package.workspace is not taken")
            found.append(at)
    return sorted(found)


def lock_packages(lock):
    """The packages of a lock file."""
    import tomllib  # Python 3.11: not asked of who only reads this script's lists.

    if not os.path.isfile(lock):
        raise SystemExit(f"{lock}: there is no lock file, and a program is built from one")
    try:
        return tomllib.loads(read(lock)).get("package", [])
    except tomllib.TOMLDecodeError as error:
        raise SystemExit(f"{lock}: the lock file cannot be read: {error}") from None


def check_lock(program):
    lock = os.path.join(program, "Cargo.lock")
    other = sorted({p["source"] for p in lock_packages(lock) if "source" in p} - {CRATES_IO})
    if other:
        raise SystemExit(f"{lock} has another source than crates.io: {other}")


def path_of(package):
    """The folder of a package id that is a path, or None."""
    if not package.startswith("path+file://"):
        return None
    return urllib.parse.unquote(urllib.parse.urlsplit(package.removeprefix("path+")).path)


def check_units(program, units):
    """Before anything is compiled: the `units` cargo would compile. Those of
    `std` and the program's own are held to their own lists, so a crate of
    `std`'s that the program uses itself is in the program's list too."""
    of = {True: {}, False: {}}
    for unit in units:
        of[bool(unit.get("is_std"))][unit["pkg_id"]] = path_of(unit["pkg_id"])
    own = os.path.join(program, "crates.txt")
    # What only a program's tests bring in of std's: `test` wants `getopts`.
    beside_std = os.path.join(program, "std-crates.txt")
    for is_std, path in ((True, CRATES), (False, own)):
        have = {f"{name} {version}" for name, version in outside(program, of[is_std])}
        want = {" ".join(line.split()[:2]) for line in listed(path)} if os.path.exists(path) else set()
        if is_std:
            want |= {" ".join(line.split()[:2]) for line in listed(beside_std)} if os.path.exists(beside_std) else set()
        if have != want:
            raise SystemExit(f"{program}: what would be compiled from crates.io is not what {path} lists; nothing was:\n"
                             + "".join(f"  not listed: {crate}\n" for crate in sorted(have - want))
                             + "".join(f"  listed, not used: {crate}\n" for crate in sorted(want - have)))


def build(program, more=()):
    """Builds `program` for the target; its path, and the packages compiled."""
    if os.path.realpath(program) not in map(os.path.realpath, programs()):
        raise SystemExit(f"{program} is no program of rust-std/")
    check_config()
    # Before cargo fetches anything: nothing but crates.io is a source.
    check_lock(program)
    prepare()
    env = environment()
    # The flags of the other programs that are files (scripts/test-matrix.py,
    # POSIX_PIE), and their link script.
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join((
        "-Crelocation-model=pic", "-Clink-arg=-pie", "-Clink-arg=--no-dynamic-linker",
        "-Clink-arg=--apply-dynamic-relocs", "-Clink-arg=-T" + os.path.join(ROOT, "user", "user.ld")))
    # A stable release asked for the two things a custom `std` needs.
    env["RUSTC_BOOTSTRAP"] = "1"
    env["__CARGO_TESTS_ONLY_SRC_ROOT"] = COPY
    target_dir = os.path.join(OUT, "build", os.path.basename(program))
    # A program with test targets is built as its tests: std's own, built with libtest (`-Zpanic-abort-tests` keeps
    # the abort strategy; the tests run in the program, see rust-std/std-tests).
    import tomllib
    manifest = tomllib.loads(read(os.path.join(program, "Cargo.toml")))
    tests = [t["name"] for t in manifest.get("test", [])]
    if tests:
        command = ["cargo", "test", "--no-run", "--release", "--locked", "--target", TARGET, "-Zjson-target-spec",
                   "-Zbuild-std=std,test,panic_abort", "-Zbuild-std-features=compiler-builtins-mem", "-Zpanic-abort-tests",
                   "--target-dir", target_dir, *[a for t in tests for a in ("--test", t)], *more]
    else:
        command = ["cargo", "build", "--release", "--locked", "--target", TARGET, "-Zjson-target-spec",
                   "-Zbuild-std=std,panic_abort", "-Zbuild-std-features=compiler-builtins-mem",
                   "--target-dir", target_dir, *more]
    # A program that is only the place to build a crate of crates.io from (rust-std/jsonxf): that package's binaries are built,
    # as its archive has them.
    of_crate = manifest.get("package", {}).get("metadata", {}).get("nacre", {}).get("package")
    if of_crate:
        command += ["-p", of_crate]
    # What would be compiled, asked first: no build script or macro has run.
    graph = subprocess.run([*command, "--unit-graph", "-Zunstable-options"], cwd=program, env=env,
                           stdout=subprocess.PIPE, text=True)
    if graph.returncode:
        raise SystemExit(f"cargo could not say what it would compile for {program}")
    check_units(program, json.loads(graph.stdout)["units"])
    command.append("--message-format=json-render-diagnostics")
    done = subprocess.run(command, cwd=program, env=env, stdout=subprocess.PIPE, text=True)
    if done.returncode:
        raise SystemExit(f"cargo build of {program} failed")
    packages, made, every = {}, None, []
    for line in done.stdout.splitlines():
        said = json.loads(line)
        if said.get("reason") != "compiler-artifact":
            continue
        packages[said["package_id"]] = os.path.dirname(said["manifest_path"])
        made = said.get("executable") or made
        every += [said["executable"]] if said.get("executable") else []
    check_crates(program, packages)
    # A program of tests has one for each test target: all are said, a line each.
    return ("\n".join(every) if tests else made), packages


def outside(program, packages):
    """{(name, version): folder} of the packages ({id: folder}) that are from
    crates.io. The rest must be the program, the prepared library's or a crate
    of PATH_CRATES."""
    found = {}
    for package, folder in packages.items():
        if package.startswith(CRATES_IO + "#"):
            name, version = package.rsplit("#", 1)[1].rsplit("@", 1)
            found[name, version] = folder
            continue
        url, _, fragment = package.partition("#")
        name = fragment.split("@")[0] if "@" in fragment else os.path.basename(url)
        real = os.path.realpath(folder) if package.startswith("path+") else ""
        if not (real.startswith(os.path.realpath(COPY) + os.sep) or real == os.path.realpath(program)
                or (name in PATH_CRATES and real == os.path.realpath(os.path.join(ROOT, PATH_CRATES[name])))):
            raise SystemExit(f"{program} would compile what is neither from crates.io nor a folder it may: {package}")
    return found


def licence(folder):
    said = re.search(r'(?m)^license = "([^"]*)"', read(os.path.join(folder, "Cargo.toml")))
    return said[1] if said else "none said"


def listed(path):
    return {line for line in read(path).splitlines() if line and not line.startswith("#")}


def check_crates(program, packages):
    """What was compiled, with the licence each crate states, is std's list and
    the program's own."""
    own = os.path.join(program, "crates.txt")
    more = os.path.join(program, "std-crates.txt")
    want = listed(CRATES) | (listed(own) if os.path.exists(own) else set()) | (listed(more) if os.path.exists(more) else set())
    have = {f"{name} {version} {licence(folder)}" for (name, version), folder in outside(program, packages).items()}
    if have != want:
        raise SystemExit(f"the outside crates of {program} are not those of rust-std/crates.txt and its own crates.txt:\n"
                         + "".join(f"  compiled, not listed: {line}\n" for line in sorted(have - want))
                         + "".join(f"  listed, not compiled: {line}\n" for line in sorted(want - have)))


def checksums(lock):
    return {(p["name"], p["version"]): p["checksum"] for p in lock_packages(lock) if "checksum" in p}


def has_tests(program):
    import tomllib
    return bool(tomllib.loads(read(os.path.join(program, "Cargo.toml"))).get("test"))


def verify(tests=False):
    """Builds every program, downloads each outside crate and holds what was
    compiled to it. The programs that are std's own tests are built only `tests`: a pull request does not wait for them,
    the daily does."""
    compiled, pinned = {}, {}
    for program in programs():
        if has_tests(program) and not tests:
            continue
        _, packages = build(program)
        compiled.update(outside(program, packages))
        for lock in (os.path.join(COPY, "Cargo.lock"), os.path.join(program, "Cargo.lock")):
            for crate, sum_ in checksums(lock).items():
                if pinned.setdefault(crate, sum_) != sum_:
                    raise SystemExit(f"{crate[0]} {crate[1]}: two lock files give it two checksums ({lock})")
    wrong = []
    for (name, version), folder in sorted(compiled.items()):
        url = f"https://static.crates.io/crates/{name}/{name}-{version}.crate"
        request = urllib.request.Request(url, headers={"User-Agent": "crate-verify"})
        with urllib.request.urlopen(request, timeout=60) as answer:
            data = answer.read()
        have = hashlib.sha256(data).hexdigest()
        if have != pinned[name, version]:
            raise SystemExit(f"{name} {version}: crates.io's archive is {have}, the lock says {pinned[name, version]}")
        different, count, archived = [], 0, set()
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
            for member in archive:
                if not member.isfile():
                    continue
                relative = member.name.split("/", 1)[1]
                archived.add(os.path.normpath(relative))
                path = os.path.join(folder, relative)
                count += 1
                if not os.path.isfile(path):
                    different.append(f"{relative} is missing")
                    continue
                with open(path, "rb") as f:
                    if f.read() != archive.extractfile(member).read():
                        different.append(f"{relative} differs")
        # Nothing but the archive's files, and the mark cargo leaves when it has unpacked one.
        for at, folders, files in os.walk(folder):
            for file in files + [f for f in folders if os.path.islink(os.path.join(at, f))]:
                relative = os.path.relpath(os.path.join(at, file), folder)
                if relative not in archived and relative != ".cargo-ok":
                    different.append(f"{relative} is not in the archive")
        wrong += [f"{name} {version}: {d}" for d in different]
        print(f"{name} {version}: {licence(folder)}; archive {have}; {count} files, "
              f"{len(different)} unlike the archive's: {', '.join(different[:8])}")
        print(f"  compiled from {folder}")
    if wrong:
        raise SystemExit("what was compiled is not what crates.io has:\n" + "\n".join(wrong))


LICENCE_FILE = re.compile(r"^(LICENSE|LICENCE|COPYING|COPYRIGHT|UNLICENSE|NOTICE)([-_.].*)?$", re.I)


def source_of(folder):
    """(the git commit the crate's archive records in `.cargo_vcs_info.json`, the repository its manifest states or None), or None if the
    archive records no commit."""
    try:
        sha = json.loads(read(os.path.join(folder, ".cargo_vcs_info.json")))["git"]["sha1"]
    except (OSError, ValueError, KeyError, TypeError):
        return None
    said = re.search(r'(?m)^repository = "https://([^/"]+/[^/"]+/[^/"]+)', read(os.path.join(folder, "Cargo.toml")))
    return sha, (said[1].removesuffix(".git") if said else None)


def choose_lender(source, lenders, stated):
    """The lender (an item of `lenders`: (source, crate, version, folder, stated licence)) whose text a crate with no licence file of the given
    `source` takes: the same commit, the same repository where both state one (a crate that states none cannot contradict; a commit is of one
    repository), and the same licence stated in Cargo.toml (the text of another licence is not the text of this one).
    None if there is none, and then the build ends."""
    # A crate that states no licence has nothing to compare: no loan.
    if source is None or stated == "none said":
        return None
    for lender in lenders:
        if lender[0] is not None and lender[0][0] == source[0] and (lender[0][1] == source[1] or None in (lender[0][1], source[1])) and lender[4] == stated:
            return lender
    return None


LIBRARY_NOTICE = "COPYRIGHT-library.html"


def notices(program):
    """The licence texts that go with a program built from `program`: one block for each outside crate it compiled (the licence it
    states, and every file of its folder that is a licence or a notice), then the standard library's (MIT OR Apache-2.0). A crate with no
    such file takes the text of a crate of the same commit (and repository), says so, and the loan is printed; a crate with none anywhere
    is an error: nothing is handed out without its text."""
    _, packages = build(program)
    blocks, missing = [], []
    compiled = sorted(outside(program, packages).items())

    def files_of(folder):
        return sorted(f for f in os.listdir(folder) if LICENCE_FILE.match(f) and os.path.isfile(os.path.join(folder, f)))

    lenders = [(source_of(folder), name, version, folder, licence(folder)) for (name, version), folder in compiled if files_of(folder)]
    for (name, version), folder in compiled:
        files, source, note = files_of(folder), folder, ""
        if not files:
            lender = choose_lender(source_of(folder), lenders, licence(folder))
            if lender:
                source, files = lender[3], files_of(lender[3])
                note = f" (the archive holds no licence file; the text of {lender[1]} {lender[2]}, packaged from the same commit {lender[0][0]})"
                print(f"notices: {name} {version} takes the text of {lender[1]} {lender[2]} (commit {lender[0][0]}, repository {lender[0][1]})", flush=True)
        if not files:
            missing.append(f"{name} {version}")
            continue
        blocks.append(f"=== {name} {version}: {licence(folder)}{note}\n\n" + "\n".join(f"--- {f}\n{read(os.path.join(source, f)).strip()}\n" for f in files))
    library = rust_src()
    sysroot = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(library)))))
    found = {}
    for folder in (os.path.join(sysroot, "share", "doc", "rust"), os.path.dirname(library), library):
        if os.path.isdir(folder):
            for f in sorted(os.listdir(folder)):
                # COPYRIGHT.html is the compiler's and the documentation's (17 MB): the library's own is COPYRIGHT-library.html.
                if LICENCE_FILE.match(f) and f != "COPYRIGHT.html" and os.path.isfile(os.path.join(folder, f)):
                    found.setdefault(f, os.path.join(folder, f))
    if LIBRARY_NOTICE not in found:
        missing.append(f"the Rust standard library ({LIBRARY_NOTICE} is not in the toolchain)")
    if missing:
        raise SystemExit("no licence text for: " + "; ".join(missing))
    blocks.append("=== the Rust standard library (`core`, `alloc`, `std`, compiler_builtins): MIT OR Apache-2.0. It is in every program made with Rust "
                  "here: this one, the WebAssembly runner and the Rust parts of the others.\n\n"
                  + "\n".join(f"--- {f}\n{read(path).strip()}\n" for f, path in sorted(found.items())))
    return "Licence texts of the outside code in this program (made by scripts/rust-std.py notices).\n\n" + "\n".join(blocks)


def deny():
    found = programs()
    check_config()
    for program in found:
        check_lock(program)
    prepare()
    env = dict(environment(), RUSTC_BOOTSTRAP="1")
    checks = [(COPY, ["advisories"])] + [(p, ["bans", "licenses", "sources", "advisories"]) for p in found]
    for folder, what in checks:
        print(f"cargo-deny: {os.path.relpath(folder, ROOT)}: {' '.join(what)}", flush=True)
        subprocess.run(["cargo-deny", "--manifest-path", os.path.join(folder, "Cargo.toml"), "--config", DENY, "--locked",
                        "check", *what], cwd=ROOT, env=env, check=True)


def check_sources():
    """Every file of rust-std/sys is one of FILES, and the random source's arm is among the EDITS: a file that nothing takes in
    (as `random.rs` once was, when a merge dropped its two lines) would leave `std` on its fall-back without a word."""
    have = {f for f in os.listdir(os.path.join(HOME, "sys")) if f.endswith(".rs")}
    taken = {os.path.basename(name) for name, _ in FILES if name.startswith("rust-std/sys/")}
    if have != taken:
        raise SystemExit(f"rust-std/sys: not in FILES: {sorted(have - taken)}; in FILES, not there: {sorted(taken - have)}")
    arms = [e[2] for e in EDITS if e and e[0] == "src/sys/random/mod.rs"]
    if not any("mod nacre;" in arm and "fill_bytes, hashmap_random_keys" in arm for arm in arms):
        raise SystemExit("src/sys/random/mod.rs: no arm that takes random/nacre.rs in: std would have no generator")


def self_test():
    """What must be refused is."""
    check_sources()
    # Who may lend a licence text: the same commit, and the same repository where both state one; nobody else.
    lenders = [(("a1", "github.com/o/r"), "bforest", "1", "/x", "Apache-2.0"), (("b2", None), "plain", "2", "/y", "MIT")]
    assert choose_lender(("a1", "github.com/o/r"), lenders, "Apache-2.0") == lenders[0]
    assert choose_lender(("a1", None), lenders, "Apache-2.0") == lenders[0]
    assert choose_lender(("a1", "github.com/o/other"), lenders, "Apache-2.0") is None
    assert choose_lender(("zz", "github.com/o/r"), lenders, "Apache-2.0") is None
    assert choose_lender(("b2", "github.com/x/y"), lenders, "MIT") == lenders[1]
    # The same commit with another licence stated is no lender.
    assert choose_lender(("a1", "github.com/o/r"), lenders, "MIT") is None
    assert choose_lender(("a1", "github.com/o/r"), [(("a1", None), "x", "1", "/z", "none said")], "none said") is None
    assert choose_lender(None, lenders, "MIT") is None and choose_lender(("a1", None), [], "MIT") is None
    def refused(check, *args):
        try:
            check(*args)
        except SystemExit:
            return True
        return False

    def said(check, *args):
        try:
            check(*args)
        except SystemExit as why:
            return str(why)
        return ""

    def unit(package, std=False):
        return {"pkg_id": package, "is_std": True} if std else {"pkg_id": package}

    def crate(name_version):
        return f"{CRATES_IO}#{name_version.replace(' ', '@')}"

    with tempfile.TemporaryDirectory() as home:
        program = os.path.join(home, "prog")
        os.makedirs(os.path.join(program, "src"))

        def put(name, text=""):
            path = os.path.join(home, name)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            write(path, text)
            return path

        # The programs of a folder, and what no such folder takes.
        put("prog/Cargo.toml")
        put("rust-toolchain.toml")
        put("deny.toml")
        assert programs(home) == [program]
        for name in (".cargo/config.toml", "rust-toolchain", "prog/.cargo/config", "prog/.cargo/config.toml",
                     "prog/src/.cargo/config.toml", "prog/rust-toolchain", "prog/rust-toolchain.toml", "prog/deny.toml",
                     "prog/inner/Cargo.toml", "Cargo.toml"):
            path = put(name)
            assert refused(programs, home), name
            os.remove(path)
            with contextlib.suppress(OSError):
                os.removedirs(os.path.dirname(path))
        assert programs(home) == [program]
        os.symlink(program, os.path.join(home, "linked"))
        assert "no links" in said(programs, home)
        os.remove(os.path.join(home, "linked"))
        put("prog/Cargo.toml", '[package]\nname = "prog"\nworkspace = "../.."\n')
        assert "package.workspace" in said(programs, home)
        put("prog/Cargo.toml", "not a manifest [")
        assert refused(programs, home)
        put("prog/Cargo.toml")

        # A folder that is no program of rust-std/ is not built, whatever is in it.
        assert "is no program of rust-std/" in said(build, program)

        # Cargo configuration from above, and from the repository itself.
        with tempfile.TemporaryDirectory() as empty:
            before = os.environ.get("CARGO_HOME")
            os.environ["CARGO_HOME"] = empty
            try:
                check_config(program, home)
                put(".cargo/config.toml", '[target.aarch64-unknown-none-softfloat]\nrustflags = ["-Cx"]\nrunner = "r"\n'
                                          '[alias]\nx = "run"\n')
                check_config(program, home)
                # The same from a folder that is not the repository's.
                assert "rustflags" in said(check_config, program, os.path.join(home, "other"))
                for text in ('[build]\nrustflags = ["-Cx"]\n', '[target.x86_64-unknown-linux-gnu]\nlinker = "l"\n',
                             '[source.crates-io]\nreplace-with = "x"\n', '[env]\nX = "y"\n', "not a configuration ["):
                    put(".cargo/config.toml", text)
                    assert refused(check_config, program, home), text
                os.remove(os.path.join(home, ".cargo", "config.toml"))
                write(os.path.join(empty, "config"), '[build]\nrustc = "r"\n')
                assert "build.rustc" in said(check_config, program, home)
            finally:
                if before is None:
                    del os.environ["CARGO_HOME"]
                else:
                    os.environ["CARGO_HOME"] = before
        assert environment()["RUSTC_WRAPPER"] == ""

        # `build` and `deny` themselves, with a configuration in place that must stop them, and a relative CARGO_HOME.
        before = os.environ.get("CARGO_HOME")
        try:
            os.environ["CARGO_HOME"] = empty_home = os.path.join(home, "cargo-home")
            write(os.path.join(empty_home, "config.toml"), '[env]\nX = "y"\n')
            assert "may change" in said(build, os.path.join(HOME, "hello"))
            assert "may change" in said(deny)
            os.environ["CARGO_HOME"] = "relative"
            assert "absolute" in said(build, os.path.join(HOME, "hello"))
        finally:
            if before is None:
                os.environ.pop("CARGO_HOME", None)
            else:
                os.environ["CARGO_HOME"] = before

        # The pinned versions.
        for name, other in PINNED_WITH.items():
            of = [{(p["name"], p["version"], p.get("checksum")) for p in lock_packages(lock) if "source" in p}
                  for lock in (os.path.join(HOME, name, "Cargo.lock"), os.path.join(ROOT, other))]
            own = OWN.get(name, set())
            assert own <= of[0] - of[1], f"rust-std.py names crates of {name} as its own that are not: {sorted(own - (of[0] - of[1]))}"
            beyond = of[0] - of[1] - own
            assert not beyond, f"rust-std/{name}/Cargo.lock has versions or checksums {other} has not: {sorted(beyond)}"

        # What was compiled, with its licence.
        packages = {f"path+file://{program}#0.0.0": program}
        for line in sorted(listed(CRATES)):
            name, version, stated = line.split(" ", 2)
            folder = os.path.dirname(put(f"compiled/{name}/Cargo.toml", f'license = "{stated}"\n'))
            packages[crate(f"{name} {version}")] = folder
        check_crates(program, packages)
        put(f"compiled/{name}/Cargo.toml", 'license = "GPL-3.0"\n')
        assert "GPL-3.0" in said(check_crates, program, packages)
        shutil.rmtree(os.path.join(home, "compiled"))

        # The rules are the repository's, but for what DENY_DIFFERS names.
        import tomllib

        rules = [tomllib.loads(read(path)) for path in (os.path.join(ROOT, "deny.toml"), DENY)]
        for table, key in DENY_DIFFERS:
            for said_by in rules:
                said_by.get(table, {}).pop(key, None)
        assert rules[0] == rules[1], "rust-std/deny.toml and deny.toml differ beyond DENY_DIFFERS"

        # The lock file.
        assert refused(check_lock, program), "no lock file"
        for text in ('[[package]]\nname = "x"\nversion = "1"\nsource = "git+https://example.invalid/x"\n',
                     "[[package]]\nname = 'x'\nversion = '1'\nsource='registry+https://example.invalid/index'\n",
                     "not a lock file ["):
            put("prog/Cargo.lock", text)
            assert refused(check_lock, program), text
        put("prog/Cargo.lock", f'[[package]]\nname = "x"\nversion = "1"\nsource = "{CRATES_IO}"\nchecksum = "0"\n'
                               '[[package]]\nname = "prog"\nversion = "0.0.0"\n')
        check_lock(program)
        assert checksums(os.path.join(program, "Cargo.lock")) == {("x", "1"): "0"}

        # What would be compiled.
        ours = unit(f"path+file://{program}#0.0.0")
        std = [unit(crate(" ".join(line.split()[:2])), std=True) for line in sorted(listed(CRATES))]
        assert std and not refused(check_units, program, std + [ours])
        assert refused(check_units, program, std[1:] + [ours]), "a crate of std's list not compiled"
        assert refused(check_units, program, std + [ours, unit(crate("other 1.0.0"), std=True)])
        assert refused(check_units, program, std + [ours, unit(crate("other 1.0.0"))])
        # A crate of std's that the program uses itself.
        again = {"pkg_id": std[0]["pkg_id"]}
        assert refused(check_units, program, std + [ours, again])
        put("prog/crates.txt", std[0]["pkg_id"].split("#")[1].replace("@", " ") + " MIT\n")
        assert not refused(check_units, program, std + [ours, again])
        assert refused(check_units, program, std + [ours]), "listed and not used"
        os.remove(os.path.join(program, "crates.txt"))
        for package in ("git+https://example.invalid/x#1.0.0", "registry+https://example.invalid/index#x@1.0.0",
                        "path+file:///elsewhere/x#1.0.0", f"path+file://{ROOT}/abi#nacre-abi@0.1.0"):
            assert refused(check_units, program, std + [ours, unit(package)]), package
        assert not refused(outside, program, {f"path+file://{COPY}/std#0.0.0": os.path.join(COPY, "std")})
    print("rust-std: self-test passed")


def main():
    what = sys.argv[1] if len(sys.argv) > 1 else ""
    if what == "self-test":
        return self_test()
    if what not in ("digest", "prepare", "build", "verify", "deny", "notices"):
        raise SystemExit(__doc__)
    with locked():
        if what == "digest":
            print(digest(rust_src()))
        elif what == "prepare":
            prepare()
        elif what == "build":
            program = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else os.path.join(HOME, "hello")
            made, _ = build(program, sys.argv[3:])
            print(made)
        elif what == "deny":
            deny()
        elif what == "notices":
            if len(sys.argv) != 4:
                raise SystemExit(__doc__)
            text = notices(os.path.abspath(sys.argv[2]))
            with open(sys.argv[3], "w", encoding="utf-8") as f:
                f.write(text)
            print(f"{sys.argv[3]}: {len(text)} characters")
        else:
            if sys.argv[2:] not in ([], ["--tests"]):
                raise SystemExit(__doc__)
            verify(tests=sys.argv[2:] == ["--tests"])


if __name__ == "__main__":
    main()
